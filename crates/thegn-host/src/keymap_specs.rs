//! The native-host action registry: [`ActionSpec`] + the `ACTION_SPECS`
//! table that drives palette rows, compact hints, default chords, and the
//! discoverability tests. Extracted from `keymap.rs` (pinned by the file-size
//! ratchet); re-exported there so `crate::keymap::ACTION_SPECS` keeps working.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionSpec {
    /// Stable action id; matches [`crate::keymap::Action::key`] and command-palette dispatch.
    pub id: &'static str,
    /// Human label shown in the command palette and help surfaces.
    pub label: &'static str,
    /// Stable Fluent key for the localized command-palette label.
    pub message_key: &'static str,
    /// Short label for compact bottom-bar hints.
    pub hint: &'static str,
    /// Built-in normal-mode/default chords. Config layers may override these.
    pub default_chords: &'static [&'static str],
    /// Whether this action should be surfaced in the command palette.
    pub palette: bool,
    /// Extra, **non-visible** search terms folded into the command-palette fuzzy
    /// haystack alongside `label` (synonyms, alternate names, related verbs) so an
    /// action surfaces even when the user types a word that isn't in its label —
    /// e.g. "fullscreen" / "maximize" / "full window" all reach `zoom`. Never
    /// rendered; matched only. **Every action MUST supply at least one keyword**
    /// (enforced by `tests::every_action_has_search_keywords`) — new actions are
    /// required to fill this in.
    pub keywords: &'static [&'static str],
}

/// Native-host action registry: one table drives palette rows, compact hints,
/// and tests that every real host action is discoverable. Keep ids aligned with
/// [`crate::keymap::Action::key`] / [`crate::keymap::Action::from_key`]; legacy aliases stay in `from_key`.
pub const ACTION_SPECS: &[ActionSpec] = &[
    ActionSpec {
        id: "new-worktree",
        label: "New worktree",
        message_key: "action-new-worktree",
        hint: "worktree",
        default_chords: &["Alt w"],
        palette: true,
        keywords: &[
            "worktree",
            "thegn wt new",
            "branch",
            "new branch",
            "add worktree",
            "create worktree",
            "checkout",
            "wt new",
        ],
    },
    ActionSpec {
        id: "branch-from-issue",
        label: "New worktree from selected issue",
        message_key: "action-branch-from-issue",
        hint: "worktree from issue",
        default_chords: &[],
        palette: true,
        keywords: &[
            "branch from issue",
            "worktree from issue",
            "wt new --from-issue",
            "from issue",
            "issue branch",
            "issue worktree",
        ],
    },
    ActionSpec {
        id: "search-replace-open",
        label: "Search & Replace — workspace-wide find and replace",
        message_key: "action-search-replace-open",
        hint: "replace",
        default_chords: &["Ctrl Shift h"],
        palette: true,
        keywords: &[
            "search",
            "thegn search",
            "replace",
            "find",
            "substitute",
            "workspace",
            "regex",
            "rewrite",
            "ast-grep",
        ],
    },
    ActionSpec {
        id: "connect-root",
        label: "Connect to root — jump to this pane's worktree",
        message_key: "action-connect-root",
        hint: "root",
        default_chords: &[],
        palette: true,
        keywords: &[
            "connect", "root", "jump", "home", "base", "worktree", "return",
        ],
    },
    ActionSpec {
        id: "clone-open",
        label: "Clone and open — paste a git URL",
        message_key: "action-clone-open",
        hint: "clone",
        default_chords: &[],
        palette: true,
        keywords: &[
            "clone",
            "open",
            "git",
            "url",
            "checkout",
            "download",
            "repository",
        ],
    },
    ActionSpec {
        id: "new-environment",
        label: "New environment… (cloud / ssh / local)",
        message_key: "action-new-environment",
        hint: "env",
        default_chords: &[],
        palette: true,
        keywords: &[
            "new",
            "environment",
            "env",
            "cloud",
            "ssh",
            "local",
            "remote",
            "host",
            "add machine",
            "token",
            "region",
        ],
    },
    ActionSpec {
        id: "sandbox-profile",
        label: "Isolation profile for this worktree…",
        message_key: "action-sandbox-profile",
        hint: "isolation profile",
        default_chords: &[],
        palette: true,
        keywords: &["sandbox", "isolation", "sealed", "standard", "profile"],
    },
    ActionSpec {
        id: "zone-assign",
        label: "Assign workspace to zone…",
        message_key: "action-zone-assign",
        hint: "zone assign",
        default_chords: &[],
        palette: true,
        keywords: &["zone", "firewall", "assign", "unassign", "credentials"],
    },
    ActionSpec {
        id: "toolchain-install",
        label: "Install worktree toolchain",
        message_key: "action-toolchain-install",
        hint: "toolchain install",
        // Palette-only: installation is explicit and must never be bound to a
        // normal pane-opening chord.
        default_chords: &[],
        palette: true,
        keywords: &["toolchain", "mise", "install", "missing"],
    },
    ActionSpec {
        id: "setup-wizard",
        label: "Welcome tour… (theme / sandbox / agent / keys; a = classic setup)",
        message_key: "action-setup-wizard",
        hint: "setup",
        default_chords: &[],
        palette: true,
        keywords: &[
            "welcome",
            "thegn setup",
            "tour",
            "agent",
            "theme",
            "setup",
            "wizard",
            "onboarding",
            "configure",
            "forge",
            "auth",
            "github",
            "issue tracker",
            "hosts",
            "sandbox",
            "appearance",
            "first run",
        ],
    },
    ActionSpec {
        id: "enter-replay",
        label: "Replay pane history",
        message_key: "action-enter-replay",
        hint: "replay",
        default_chords: &["Alt r"],
        palette: true,
        keywords: &[
            "replay",
            "time travel",
            "history",
            "scrub",
            "rewind",
            "recording",
        ],
    },
    ActionSpec {
        id: "export-cast",
        label: "Export pane replay as cast",
        message_key: "action-export-cast",
        hint: "export cast",
        default_chords: &[],
        palette: true,
        keywords: &[
            "export cast",
            "asciicast",
            "save recording",
            "cast file",
            "replay export",
            "record to file",
        ],
    },
    ActionSpec {
        id: "toggle-recorder",
        label: "Toggle session recorder",
        message_key: "action-toggle-recorder",
        hint: "record",
        default_chords: &["Ctrl Alt r"],
        palette: true,
        keywords: &[
            "record",
            "recorder",
            "recording",
            "asciicast",
            "capture",
            "session",
        ],
    },
    ActionSpec {
        id: "fork-session",
        label: "Fork live session",
        message_key: "action-fork-session",
        hint: "fork session",
        default_chords: &[],
        palette: true,
        keywords: &[
            "fork",
            "session",
            "conversation",
            "native session",
            "new session",
        ],
    },
    ActionSpec {
        id: "paste-register",
        label: "Paste from register",
        message_key: "action-paste-register",
        hint: "paste reg",
        default_chords: &[],
        palette: true,
        keywords: &["paste", "register", "yank", "clipboard", "named register"],
    },
    ActionSpec {
        id: "paste-image",
        label: "Paste image",
        message_key: "action-paste-image",
        hint: "paste img",
        default_chords: &[],
        palette: true,
        keywords: &[
            "paste",
            "image",
            "picture",
            "screenshot",
            "clipboard",
            "png",
            "drop",
        ],
    },
    ActionSpec {
        id: "new-project",
        label: "New project",
        message_key: "action-new-project",
        hint: "project",
        default_chords: &["Alt W"],
        palette: true,
        keywords: &[
            "project",
            "repo",
            "repository",
            "workspace",
            "add repo",
            "open repo",
            "create project",
        ],
    },
    ActionSpec {
        id: "delete-project",
        label: "Delete project",
        message_key: "action-delete-project",
        hint: "remove the selected project",
        // No default chord — `Alt X` / `Space X` belong to close-worktree, so
        // this action is palette-driven + user-bindable (also reachable from the
        // sidebar row menu's "Remove project").
        default_chords: &[],
        palette: true,
        keywords: &[
            "remove project",
            "delete repo",
            "close project",
            "drop project",
            "remove repo",
        ],
    },
    ActionSpec {
        id: "integrate",
        label: "Integrate (fold-actor)",
        message_key: "action-integrate",
        hint: "integrate",
        // No default chord — palette-only + user-bindable, gated on
        // [merge_queue].enabled (see palette::build_command_palette_items).
        default_chords: &[],
        palette: true,
        keywords: &[
            "merge queue",
            "fold",
            "land",
            "merge",
            "integrate queue",
            "fold actor",
        ],
    },
    ActionSpec {
        id: "sweep-merged",
        label: "Merge queue: sweep merged worktrees",
        message_key: "action-sweep-merged",
        hint: "sweep merged",
        // No default chord — matches its siblings (integrate, merge-drain):
        // palette-driven + user-bindable, gated on [merge_queue].enabled.
        default_chords: &[],
        palette: true,
        keywords: &[
            "clear merged",
            "sweep merged",
            "clean merged",
            "expire merged",
            "merged worktrees",
            "grace period",
            "tidy worktrees",
        ],
    },
    ActionSpec {
        id: "merge-drain",
        label: "Merge queue: drain (agent autopilot)",
        message_key: "action-merge-drain",
        hint: "drain queue",
        // No default chord — palette + the section's `D`; gated on
        // [merge_queue].enabled like the other fold-actor actions.
        default_chords: &[],
        palette: true,
        keywords: &[
            "merge queue",
            "drain",
            "autopilot",
            "agent",
            "land all",
            "process queue",
        ],
    },
    ActionSpec {
        id: "new-tab",
        label: "New tab — same worktree",
        message_key: "action-new-tab",
        hint: "tab",
        default_chords: &["Alt t"],
        palette: true,
        keywords: &["tab", "new tab", "same worktree", "add tab"],
    },
    ActionSpec {
        id: "new-terminal",
        label: "New terminal",
        message_key: "action-new-terminal",
        hint: "terminal",
        // `Alt T` — the capital T encodes Shift (see `sequence.rs`), so this is
        // physically Alt+Shift+T; `Alt t` (above) is the new-tab sibling. Registered
        // here so the chord surfaces in the keybindings help + the palette's chord
        // hint. `palette: false`: the wizard entry point is pushed explicitly (with
        // its `＋ …` styling) in `palette::build_command_palette_items`, so a
        // `palette: true` here would double-list it.
        default_chords: &["Alt T"],
        palette: false,
        keywords: &[
            "terminal",
            "new terminal",
            "shell",
            "session",
            "console",
            "add terminal",
        ],
    },
    ActionSpec {
        id: "new-pane",
        label: "New pane — smart split",
        message_key: "action-new-pane",
        hint: "smart split",
        default_chords: &["Alt p"],
        palette: true,
        keywords: &[
            "pane",
            "split",
            "new pane",
            "smart split",
            "divide",
            "window split",
        ],
    },
    ActionSpec {
        id: "split-down",
        label: "Split pane down",
        message_key: "action-split-down",
        hint: "split↓",
        default_chords: &["Alt n"],
        palette: true,
        keywords: &[
            "split",
            "split down",
            "horizontal split",
            "pane below",
            "divide down",
            "stack panes",
        ],
    },
    ActionSpec {
        id: "split-right",
        label: "Split pane right",
        message_key: "action-split-right",
        hint: "split→",
        default_chords: &["Alt N"],
        palette: true,
        keywords: &[
            "split",
            "split right",
            "vertical split",
            "pane beside",
            "divide right",
            "side by side",
        ],
    },
    ActionSpec {
        id: "close-pane",
        label: "Close pane",
        message_key: "action-close-pane",
        hint: "close pane",
        // No default chord: the smart `close` action (`Alt x`) closes the pane
        // when the tab is split. Kept explicit + rebindable for "always the
        // pane" semantics.
        default_chords: &[],
        palette: true,
        keywords: &[
            "close pane",
            "kill pane",
            "remove pane",
            "delete pane",
            "exit pane",
        ],
    },
    ActionSpec {
        id: "zoom",
        label: "Toggle zoom",
        message_key: "action-zoom",
        hint: "zoom",
        default_chords: &["Ctrl Alt z"],
        palette: true,
        keywords: &[
            "zoom",
            "fullscreen",
            "full screen",
            "full window",
            "maximize",
            "maximise",
            "expand pane",
            "focus pane",
            "toggle fullscreen",
            "unzoom",
            "solo pane",
            "one pane",
        ],
    },
    ActionSpec {
        id: "redraw",
        label: "Redraw screen",
        message_key: "action-redraw",
        hint: "redraw",
        default_chords: &["Ctrl Shift l"],
        palette: true,
        keywords: &[
            "redraw",
            "refresh",
            "repaint",
            "force redraw",
            "fix screen",
            "clear screen",
            "garbled",
            "corrupted display",
            "ctrl-l",
        ],
    },
    ActionSpec {
        id: "sync-panes",
        label: "Toggle sync-panes (broadcast input)",
        message_key: "action-sync-panes",
        hint: "sync",
        default_chords: &["Ctrl Alt y"],
        palette: true,
        keywords: &[
            "sync panes",
            "broadcast",
            "broadcast input",
            "type to all",
            "mirror input",
            "send to all panes",
        ],
    },
    ActionSpec {
        id: "save-layout",
        label: "Save layout as…",
        message_key: "action-save-layout",
        hint: "save layout",
        default_chords: &[],
        palette: true,
        keywords: &["save layout", "store layout", "layout", "snapshot layout"],
    },
    ActionSpec {
        id: "apply-layout",
        label: "Apply saved layout…",
        message_key: "action-apply-layout",
        hint: "apply layout",
        default_chords: &[],
        palette: true,
        keywords: &["apply layout", "load layout", "restore layout", "layout"],
    },
    ActionSpec {
        id: "export-layout",
        label: "Export layout to file…",
        message_key: "action-export-layout",
        hint: "export layout",
        default_chords: &[],
        palette: true,
        keywords: &[
            "export layout",
            "save layout to file",
            "layout file",
            "write layout",
        ],
    },
    ActionSpec {
        id: "import-layout",
        label: "Import layout from file…",
        message_key: "action-import-layout",
        hint: "import layout",
        default_chords: &[],
        palette: true,
        keywords: &[
            "import layout",
            "load layout from file",
            "layout file",
            "read layout",
        ],
    },
    ActionSpec {
        id: "new-worktree-from-template",
        label: "New worktree from template…",
        message_key: "action-new-worktree-from-template",
        hint: "template",
        default_chords: &[],
        palette: true,
        keywords: &[
            "worktree",
            "template",
            "scaffold",
            "new worktree template",
            "from template",
        ],
    },
    ActionSpec {
        id: "cycle-theme",
        label: "Cycle theme",
        message_key: "action-cycle-theme",
        hint: "theme",
        default_chords: &["Ctrl Alt t"],
        palette: true,
        keywords: &[
            "theme",
            "color scheme",
            "colours",
            "cycle theme",
            "appearance",
            "dark mode",
            "light mode",
        ],
    },
    ActionSpec {
        id: "theme-builder-open",
        label: "Open theme builder",
        message_key: "action-theme-builder-open",
        hint: "theme builder",
        default_chords: &["Ctrl Alt Shift t"],
        palette: true,
        keywords: &[
            "theme",
            "builder",
            "appearance",
            "colors",
            "palette",
            "preview",
            "customize",
        ],
    },
    ActionSpec {
        id: "switch-font",
        // Single chord `Alt f`; the old redundant `Alt F` alias was dropped so
        // Shift keeps its "up-a-level" meaning everywhere in the Alt layer.
        label: "Switch font",
        message_key: "action-switch-font",
        hint: "font",
        default_chords: &["Alt f"],
        palette: true,
        keywords: &["font", "typeface", "switch font", "change font"],
    },
    ActionSpec {
        id: "close",
        label: "Close (pane or tab)",
        message_key: "action-close",
        hint: "close",
        default_chords: &["Alt x"],
        palette: true,
        keywords: &[
            "close",
            "close pane",
            "close tab",
            "smart close",
            "exit",
            "kill",
        ],
    },
    ActionSpec {
        id: "close-tab",
        label: "Close tab",
        message_key: "action-close-tab",
        hint: "close tab",
        // No default chord: `Alt x` is the smart `close` above. Explicit +
        // rebindable for "close the tab specifically".
        default_chords: &[],
        palette: true,
        keywords: &[
            "close tab",
            "remove tab",
            "kill tab",
            "delete tab",
            "exit tab",
        ],
    },
    ActionSpec {
        id: "close-worktree",
        label: "Remove worktree",
        message_key: "action-close-worktree",
        hint: "remove worktree (from disk)",
        default_chords: &["Alt X"],
        palette: true,
        keywords: &[
            "remove worktree",
            "delete worktree",
            "close worktree",
            "prune worktree",
            "drop worktree",
            "from disk",
            "wt rm",
            "thegn wt rm",
        ],
    },
    ActionSpec {
        id: "switch-project",
        label: "Switch project",
        message_key: "action-switch-project",
        hint: "switch",
        default_chords: &["Alt o"],
        palette: true,
        keywords: &[
            "switch project",
            "change repo",
            "change project",
            "jump project",
            "select repo",
        ],
    },
    ActionSpec {
        id: "switch-account",
        label: "Switch agent account",
        message_key: "action-switch-account",
        hint: "account",
        // Palette-only: no default chord is installed by `default_keymap`.
        // A chord was declared here but never bound, so the hint strip,
        // `thegn keys list`, and the Keybindings page all advertised a key
        // that did nothing. Bind it by id in `[keybinds]`.
        default_chords: &[],
        palette: true,
        keywords: &[
            "switch account",
            "agent account",
            "change account",
            "login",
            "identity",
        ],
    },
    ActionSpec {
        id: "switch-bundle",
        label: "Switch env bundle",
        message_key: "action-switch-bundle",
        hint: "bundle",
        // Palette-only: no default chord is installed by `default_keymap`.
        // A chord was declared here but never bound, so the hint strip,
        // `thegn keys list`, and the Keybindings page all advertised a key
        // that did nothing. Bind it by id in `[keybinds]`.
        default_chords: &[],
        palette: true,
        keywords: &[
            "switch bundle",
            "env bundle",
            "environment bundle",
            "change bundle",
        ],
    },
    ActionSpec {
        id: "switch-profile",
        label: "Switch profile",
        message_key: "action-switch-profile",
        hint: "profile",
        // Palette-only: no default chord is installed by `default_keymap`.
        // A chord was declared here but never bound, so the hint strip,
        // `thegn keys list`, and the Keybindings page all advertised a key
        // that did nothing. Bind it by id in `[keybinds]`.
        default_chords: &[],
        palette: true,
        keywords: &[
            "switch profile",
            "profile",
            "change profile",
            "select profile",
        ],
    },
    ActionSpec {
        id: "switch-identity",
        label: "Switch identity",
        message_key: "action-switch-identity",
        hint: "identity",
        // Palette-only by default (reach via Ctrl+Space → "switch identity");
        // rebindable. Avoids clashing with the crowded Ctrl+Alt chord space.
        default_chords: &[],
        palette: true,
        keywords: &[
            "switch identity",
            "identity",
            "git identity",
            "change identity",
            "credentials",
            "mix and match",
        ],
    },
    ActionSpec {
        id: "prev-tab",
        label: "Previous tab",
        message_key: "action-prev-tab",
        hint: "prev tab",
        // Alt+← reaches this via the seamless `nav-left` fall-through (at the
        // left edge with nowhere further to focus); kept chord-free + palette /
        // rebindable for a direct binding.
        default_chords: &[],
        palette: true,
        keywords: &[
            "previous tab",
            "prev tab",
            "back tab",
            "left tab",
            "earlier tab",
        ],
    },
    ActionSpec {
        id: "next-tab",
        label: "Next tab",
        message_key: "action-next-tab",
        hint: "next tab",
        // Reached via `nav-right` at the right edge; chord-free + rebindable.
        default_chords: &[],
        palette: true,
        keywords: &["next tab", "forward tab", "right tab", "later tab"],
    },
    ActionSpec {
        id: "prev-worktree",
        label: "Previous worktree",
        message_key: "action-prev-worktree",
        hint: "prev worktree",
        // Reached via `nav-up` at the top edge; chord-free + rebindable.
        default_chords: &[],
        palette: true,
        keywords: &[
            "previous worktree",
            "prev worktree",
            "back worktree",
            "up worktree",
            "earlier worktree",
        ],
    },
    ActionSpec {
        id: "next-worktree",
        label: "Next worktree",
        message_key: "action-next-worktree",
        hint: "next worktree",
        // Reached via `nav-down` at the bottom edge; chord-free + rebindable.
        default_chords: &[],
        palette: true,
        keywords: &[
            "next worktree",
            "forward worktree",
            "down worktree",
            "later worktree",
        ],
    },
    ActionSpec {
        id: "prev-project",
        label: "Previous project",
        message_key: "action-prev-project",
        hint: "prev ws",
        default_chords: &["Shift Alt Up"],
        palette: true,
        keywords: &[
            "previous project",
            "prev project",
            "back project",
            "earlier repo",
        ],
    },
    ActionSpec {
        id: "next-project",
        label: "Next project",
        message_key: "action-next-project",
        hint: "next ws",
        default_chords: &["Shift Alt Down"],
        palette: true,
        keywords: &["next project", "forward project", "later repo", "workspace"],
    },
    ActionSpec {
        id: "toggle-region",
        label: "Toggle workspaces / terminals",
        message_key: "action-toggle-region",
        hint: "ws↔term",
        default_chords: &["Alt `"],
        palette: true,
        keywords: &[
            "toggle region",
            "workspaces",
            "terminals",
            "switch region",
            "sidebar focus",
            "workspaces vs terminals",
        ],
    },
    ActionSpec {
        id: "move-item-up",
        label: "Move up (workspace/worktree)",
        message_key: "action-move-item-up",
        hint: "move↑",
        default_chords: &["Ctrl Alt Up"],
        palette: true,
        keywords: &[
            "move up",
            "reorder up",
            "reorder workspace",
            "reorder worktree",
            "shift up",
            "promote",
        ],
    },
    ActionSpec {
        id: "move-item-down",
        label: "Move down (workspace/worktree)",
        message_key: "action-move-item-down",
        hint: "move↓",
        default_chords: &["Ctrl Alt Down"],
        palette: true,
        keywords: &[
            "move down",
            "reorder down",
            "reorder workspace",
            "reorder worktree",
            "shift down",
            "demote",
        ],
    },
    ActionSpec {
        id: "move-worktree-to-folder",
        label: "Move worktree to folder…",
        message_key: "action-move-worktree-to-folder",
        hint: "file worktree",
        default_chords: &[],
        palette: true,
        keywords: &[
            "move worktree",
            "folder",
            "file worktree",
            "organize worktree",
            "group worktree",
            "wt folder",
            "thegn wt folder",
        ],
    },
    ActionSpec {
        id: "focus-left",
        label: "Focus left",
        message_key: "action-focus-left",
        hint: "focus←",
        default_chords: &["Ctrl Left", "Ctrl h"],
        palette: true,
        keywords: &[
            "focus left",
            "move focus left",
            "pane left",
            "select left pane",
            "go left",
            "west pane",
        ],
    },
    ActionSpec {
        id: "focus-right",
        label: "Focus right",
        message_key: "action-focus-right",
        hint: "focus→",
        default_chords: &["Ctrl Right", "Ctrl l"],
        palette: true,
        keywords: &[
            "focus right",
            "move focus right",
            "pane right",
            "select right pane",
            "go right",
            "east pane",
        ],
    },
    ActionSpec {
        id: "focus-up",
        label: "Focus up",
        message_key: "action-focus-up",
        hint: "focus↑",
        default_chords: &["Ctrl Up", "Ctrl k"],
        palette: true,
        keywords: &[
            "focus up",
            "move focus up",
            "pane above",
            "select upper pane",
            "go up",
            "north pane",
        ],
    },
    ActionSpec {
        id: "focus-down",
        label: "Focus down",
        message_key: "action-focus-down",
        hint: "focus↓",
        default_chords: &["Ctrl Down", "Ctrl j"],
        palette: true,
        keywords: &[
            "focus down",
            "move focus down",
            "pane below",
            "select lower pane",
            "go down",
            "south pane",
        ],
    },
    // Pane geometry — resize grows the focused pane toward that side; swap
    // exchanges it with its spatial neighbour (focus follows the pane).
    ActionSpec {
        id: "resize-left",
        label: "Resize pane left",
        message_key: "action-resize-left",
        hint: "resize←",
        default_chords: &["Ctrl Shift Left"],
        palette: true,
        keywords: &[
            "resize left",
            "grow pane left",
            "widen pane",
            "shrink neighbour",
            "pane bigger left",
            "adjust split",
        ],
    },
    ActionSpec {
        id: "resize-right",
        label: "Resize pane right",
        message_key: "action-resize-right",
        hint: "resize→",
        default_chords: &["Ctrl Shift Right"],
        palette: true,
        keywords: &[
            "resize right",
            "grow pane right",
            "widen pane",
            "pane bigger right",
            "adjust split",
            "move border right",
        ],
    },
    ActionSpec {
        id: "resize-up",
        label: "Resize pane up",
        message_key: "action-resize-up",
        hint: "resize↑",
        default_chords: &["Ctrl Shift Up"],
        palette: true,
        keywords: &[
            "resize up",
            "grow pane up",
            "taller pane",
            "pane bigger up",
            "adjust split",
            "move border up",
        ],
    },
    ActionSpec {
        id: "resize-down",
        label: "Resize pane down",
        message_key: "action-resize-down",
        hint: "resize↓",
        default_chords: &["Ctrl Shift Down"],
        palette: true,
        keywords: &[
            "resize down",
            "grow pane down",
            "taller pane",
            "pane bigger down",
            "adjust split",
            "move border down",
        ],
    },
    ActionSpec {
        id: "swap-pane-left",
        label: "Swap pane left",
        message_key: "action-swap-pane-left",
        hint: "swap←",
        default_chords: &["Alt H"],
        palette: true,
        keywords: &[
            "swap pane left",
            "move pane left",
            "exchange pane left",
            "rearrange pane",
            "shift pane west",
        ],
    },
    ActionSpec {
        id: "swap-pane-right",
        label: "Swap pane right",
        message_key: "action-swap-pane-right",
        hint: "swap→",
        default_chords: &["Alt L"],
        palette: true,
        keywords: &[
            "swap pane right",
            "move pane right",
            "exchange pane right",
            "rearrange pane",
            "shift pane east",
        ],
    },
    ActionSpec {
        id: "swap-pane-up",
        label: "Swap pane up",
        message_key: "action-swap-pane-up",
        hint: "swap↑",
        default_chords: &["Alt K"],
        palette: true,
        keywords: &[
            "swap pane up",
            "move pane up",
            "exchange pane up",
            "rearrange pane",
            "shift pane north",
        ],
    },
    ActionSpec {
        id: "swap-pane-down",
        label: "Swap pane down",
        message_key: "action-swap-pane-down",
        hint: "swap↓",
        default_chords: &["Alt J"],
        palette: true,
        keywords: &[
            "swap pane down",
            "move pane down",
            "exchange pane down",
            "rearrange pane",
            "shift pane south",
        ],
    },
    ActionSpec {
        id: "rotate-split-cw",
        label: "Rotate split clockwise",
        message_key: "action-rotate-split-cw",
        hint: "rotate↻",
        default_chords: &["Alt ]"],
        palette: true,
        keywords: &[
            "rotate split",
            "flip split",
            "move pane below",
            "move pane beside",
            "change split direction",
        ],
    },
    ActionSpec {
        id: "rotate-split-ccw",
        label: "Rotate split counterclockwise",
        message_key: "action-rotate-split-ccw",
        hint: "rotate↺",
        default_chords: &["Alt ["],
        palette: true,
        keywords: &[
            "rotate split",
            "flip split",
            "move pane below",
            "move pane beside",
            "change split direction",
        ],
    },
    ActionSpec {
        id: "move-tab-left",
        label: "Move tab left",
        message_key: "action-move-tab-left",
        hint: "tab←",
        default_chords: &["Shift Alt Left"],
        palette: true,
        keywords: &[
            "move tab left",
            "reorder tab",
            "rearrange tabs",
            "shift tab west",
        ],
    },
    ActionSpec {
        id: "move-tab-right",
        label: "Move tab right",
        message_key: "action-move-tab-right",
        hint: "tab→",
        default_chords: &["Shift Alt Right"],
        palette: true,
        keywords: &[
            "move tab right",
            "reorder tab",
            "rearrange tabs",
            "shift tab east",
        ],
    },
    ActionSpec {
        id: "break-pane-to-tab",
        label: "Break pane to its own tab",
        message_key: "action-break-pane-to-tab",
        hint: "break",
        default_chords: &["Ctrl Alt Shift b"],
        palette: true,
        keywords: &[
            "break pane",
            "pane to new tab",
            "detach pane to tab",
            "extract pane",
            "move pane to tab",
        ],
    },
    ActionSpec {
        id: "move-pane-to-prev-tab",
        label: "Move pane to previous tab",
        message_key: "action-move-pane-to-prev-tab",
        hint: "pane→tab←",
        default_chords: &["Ctrl Alt Shift Left"],
        palette: true,
        keywords: &[
            "move pane to previous tab",
            "send pane left tab",
            "pane to prev tab",
            "rearrange pane",
        ],
    },
    ActionSpec {
        id: "move-pane-to-next-tab",
        label: "Move pane to next tab",
        message_key: "action-move-pane-to-next-tab",
        hint: "pane→tab→",
        default_chords: &["Ctrl Alt Shift Right"],
        palette: true,
        keywords: &[
            "move pane to next tab",
            "send pane right tab",
            "pane to next tab",
            "rearrange pane",
        ],
    },
    // Nav = the seamless Alt+arrow motion: focus the neighbour (pane, then
    // sidebar / panel / bar / drawer); at the outer edge, fall through to the
    // tab (←/→) or worktree (↑/↓) switch. Resolved in the run loop.
    ActionSpec {
        id: "nav-left",
        label: "Navigate left",
        message_key: "action-nav-left",
        hint: "nav←",
        default_chords: &["Alt Left"],
        palette: true,
        keywords: &[
            "navigate left",
            "focus or previous tab",
            "pane left",
            "left edge previous tab",
            "seamless left",
        ],
    },
    ActionSpec {
        id: "nav-right",
        label: "Navigate right",
        message_key: "action-nav-right",
        hint: "nav→",
        default_chords: &["Alt Right"],
        palette: true,
        keywords: &[
            "navigate right",
            "focus or next tab",
            "pane right",
            "right edge next tab",
            "seamless right",
        ],
    },
    ActionSpec {
        id: "nav-up",
        label: "Previous worktree",
        message_key: "action-nav-up",
        hint: "wt↑",
        default_chords: &["Alt Up"],
        palette: true,
        keywords: &[
            "previous worktree",
            "cycle worktree up",
            "prior worktree in workspace",
        ],
    },
    ActionSpec {
        id: "nav-down",
        label: "Next worktree",
        message_key: "action-nav-down",
        hint: "wt↓",
        default_chords: &["Alt Down"],
        palette: true,
        keywords: &[
            "next worktree",
            "cycle worktree down",
            "following worktree in workspace",
        ],
    },
    ActionSpec {
        id: "toggle-sidebar",
        label: "Cycle sidebar: full / rail / hidden",
        message_key: "action-toggle-sidebar",
        hint: "sidebar",
        default_chords: &["Ctrl Alt s"],
        palette: true,
        keywords: &[
            "toggle sidebar",
            "hide sidebar",
            "show sidebar",
            "sidebar rail",
            "sidebar",
            "tree",
            "workspace tree",
        ],
    },
    ActionSpec {
        id: "sidebar-narrower",
        label: "Sidebar: narrower",
        message_key: "action-sidebar-narrower",
        hint: "narrower",
        default_chords: &["Ctrl Alt ,"],
        palette: true,
        keywords: &[
            "sidebar width",
            "narrow sidebar",
            "shrink sidebar",
            "resize sidebar",
            "smaller sidebar",
            "sidebar size",
        ],
    },
    ActionSpec {
        id: "sidebar-wider",
        label: "Sidebar: wider",
        message_key: "action-sidebar-wider",
        hint: "wider",
        default_chords: &["Ctrl Alt ."],
        palette: true,
        keywords: &[
            "sidebar width",
            "widen sidebar",
            "grow sidebar",
            "resize sidebar",
            "bigger sidebar",
            "sidebar size",
        ],
    },
    ActionSpec {
        id: "warm-pool-increment",
        label: "Warm pool: add a spare",
        message_key: "action-warm-pool-increment",
        hint: "warm+",
        // Palette-only: no default chord is installed by `default_keymap`.
        // A chord was declared here but never bound, so the hint strip,
        // `thegn keys list`, and the Keybindings page all advertised a key
        // that did nothing. Bind it by id in `[keybinds]`.
        default_chords: &[],
        palette: true,
        keywords: &[
            "warm pool",
            "add spare",
            "prewarm",
            "spare worktree",
            "pool increment",
            "more spares",
        ],
    },
    ActionSpec {
        id: "warm-pool-decrement",
        label: "Warm pool: remove a spare",
        message_key: "action-warm-pool-decrement",
        hint: "warm-",
        // Palette-only: no default chord is installed by `default_keymap`.
        // A chord was declared here but never bound, so the hint strip,
        // `thegn keys list`, and the Keybindings page all advertised a key
        // that did nothing. Bind it by id in `[keybinds]`.
        default_chords: &[],
        palette: true,
        keywords: &[
            "warm pool",
            "remove spare",
            "pool decrement",
            "fewer spares",
            "shrink pool",
        ],
    },
    ActionSpec {
        id: "retry-pullbacks",
        label: "Retry failed pull-backs",
        message_key: "action-retry-pullbacks",
        hint: "pull",
        default_chords: &[],
        palette: true,
        keywords: &[
            "sync retry",
            "pull back",
            "pullback",
            "retry pull",
            "sandbox sync",
            "failed pull",
        ],
    },
    ActionSpec {
        id: "toggle-panel",
        label: "Toggle diff / PR panel",
        message_key: "action-toggle-panel",
        hint: "panel",
        default_chords: &["Ctrl Alt p"],
        palette: true,
        keywords: &[
            "toggle panel",
            "diff panel",
            "pr panel",
            "show diff",
            "hide panel",
            "side panel",
        ],
    },
    ActionSpec {
        id: "files-drawer",
        label: "Toggle files drawer",
        message_key: "action-files-drawer",
        hint: "drawer",
        default_chords: &["Ctrl Alt f"],
        palette: true,
        keywords: &[
            "files drawer",
            "toggle files",
            "file list",
            "changed files",
            "drawer",
        ],
    },
    ActionSpec {
        id: "drawer-cycle",
        label: "Cycle drawer occupant",
        message_key: "action-drawer-cycle",
        hint: "drawer+",
        // Palette-only in v1; users may bind it explicitly in [keybinds].
        default_chords: &[],
        palette: true,
        keywords: &["drawer", "cycle drawer", "next drawer tool", "files drawer"],
    },
    ActionSpec {
        id: "drawer-pick",
        label: "Pick drawer occupant",
        message_key: "action-drawer-pick",
        hint: "drawer?",
        // Palette-only in v1; users may bind it explicitly in [keybinds].
        default_chords: &[],
        palette: true,
        keywords: &["drawer", "pick drawer", "drawer tool", "choose drawer"],
    },
    ActionSpec {
        id: "toggle-corner",
        label: "Toggle corner overlay (video)",
        message_key: "action-toggle-corner",
        hint: "corner",
        default_chords: &["Ctrl Alt o"],
        palette: true,
        keywords: &[
            "corner overlay",
            "video",
            "picture in picture",
            "pip",
            "corner",
            "webcam",
        ],
    },
    ActionSpec {
        id: "focus-sidebar",
        label: "Focus workspace sidebar",
        message_key: "action-focus-sidebar",
        hint: "sidebar",
        default_chords: &["Alt s"],
        palette: true,
        keywords: &[
            "focus sidebar",
            "sidebar",
            "jump to sidebar",
            "workspace tree",
            "select sidebar",
        ],
    },
    ActionSpec {
        id: "focus-panel",
        label: "Focus diff / PR panel",
        message_key: "action-focus-panel",
        hint: "panel",
        default_chords: &["Alt ."],
        palette: true,
        keywords: &[
            "focus panel",
            "diff panel",
            "pr panel",
            "jump to panel",
            "select panel",
        ],
    },
    ActionSpec {
        id: "toggle-notifications",
        label: "Toggle Notifications panel",
        message_key: "action-toggle-notifications",
        hint: "notifications",
        default_chords: &["Ctrl Alt i"],
        palette: true,
        keywords: &[
            "notifications",
            "toggle notifications",
            "notification panel",
            "alerts",
            "inbox",
        ],
    },
    ActionSpec {
        id: "open-ci",
        label: "Open CI/CD runs panel",
        message_key: "action-open-ci",
        hint: "ci",
        default_chords: &[],
        palette: true,
        keywords: &[
            "ci",
            "thegn ci",
            "cicd",
            "ci/cd",
            "runs",
            "pipelines",
            "actions",
            "checks",
            "workflows",
            "builds",
            "trigger",
            // The CI panel owns the selected run's rerun/cancel keys. Keep
            // those actions searchable from the command palette even though
            // selection remains in the panel itself.
            "rerun",
            "retry",
            "cancel",
        ],
    },
    ActionSpec {
        id: "open-repo-map",
        label: "Repo map in Symbols",
        message_key: "action-open-repo-map",
        hint: "map",
        default_chords: &[],
        palette: true,
        keywords: &[
            "map",
            "repo map",
            "semantic.map",
            "thegn map",
            "--worktree",
            "--budget",
            "--file",
            "--json",
            "symbols",
            "outline",
        ],
    },
    ActionSpec {
        id: "open-usage",
        label: "AI account usage",
        message_key: "action-open-usage",
        hint: "usage",
        default_chords: &["Alt u"],
        palette: true,
        keywords: &[
            "usage",
            "thegn usage",
            "account usage",
            "rate limit",
            "rate limits",
            "quota",
            "limits",
            "orca",
            "session weekly monthly",
            "claude codex antigravity",
        ],
    },
    ActionSpec {
        id: "open-info",
        label: "Info screen",
        message_key: "action-open-info",
        hint: "info",
        default_chords: &[],
        palette: true,
        keywords: &[
            "info",
            "thegn info",
            "details",
            "workspace info",
            "worktree info",
            "effective config",
            "which backend",
            "sandbox backend",
            "settings source",
            "stats",
        ],
    },
    ActionSpec {
        id: "placement-plan",
        label: "Placement plan for selected worktree",
        message_key: "action-placement-plan",
        hint: "placement plan",
        default_chords: &[],
        palette: true,
        keywords: &["placement", "plan", "capacity", "eligible host", "dry run"],
    },
    ActionSpec {
        id: "placement-explain",
        label: "Last placement decision for selected worktree",
        message_key: "action-placement-explain",
        hint: "placement decision",
        default_chords: &[],
        palette: true,
        keywords: &[
            "placement",
            "decision",
            "reason",
            "why",
            "history",
            "explain",
        ],
    },
    ActionSpec {
        id: "mark-unread",
        label: "Mark worktree unread",
        message_key: "action-mark-unread",
        hint: "unread",
        default_chords: &[],
        palette: true,
        keywords: &[
            "unread",
            "seen",
            "hollow dot",
            "flag",
            "attention",
            "activity",
        ],
    },
    ActionSpec {
        id: "explain-config",
        label: "Explain configuration key…",
        message_key: "action-explain-config",
        hint: "config explain",
        default_chords: &[],
        palette: true,
        keywords: &[
            "config",
            "configuration",
            "setting",
            "effective value",
            "layer",
            "source",
        ],
    },
    ActionSpec {
        id: "open-monitor",
        label: "System monitor",
        message_key: "action-open-monitor",
        hint: "monitor",
        default_chords: &["Ctrl Alt M"],
        palette: true,
        keywords: &[
            "monitor",
            "system monitor",
            "resources",
            "cpu",
            "memory",
            "ram",
            "swap",
            "processes",
            "top htop btop",
            "temperature thermal",
            "gpu vram",
            "network throughput",
            "disk io",
            "battery power",
            "graphs history",
            // Tabs that exist but were unfindable by name from the palette.
            // The pipeline keywords are NOT here: the board is its own surface
            // now (`open-pipeline-board`), and leaving them would have the
            // palette answer "pipeline" with the system monitor.
            "containers docker podman",
        ],
    },
    ActionSpec {
        id: "open-pipeline-board",
        label: "Pipeline board",
        message_key: "action-open-pipeline-board",
        hint: "pipeline",
        default_chords: &["Alt b"],
        palette: true,
        keywords: &[
            "pipeline",
            "board",
            "agents",
            "stages",
            "dispatch",
            "roster",
            "kanban",
            "waiting human",
            "pipeline board",
            "agents dispatch roster stages",
        ],
    },
    ActionSpec {
        id: "open-calendar",
        label: "Calendar & world clocks",
        message_key: "action-open-calendar",
        hint: "calendar",
        default_chords: &["Alt d"],
        palette: true,
        keywords: &[
            "calendar",
            "date",
            "clock",
            "time",
            "month",
            "agenda",
            "schedule",
            "events",
            "world clock",
            "timezone",
            "time zone",
            "tz",
            "utc",
            "meetings",
            "today",
            "diary",
        ],
    },
    ActionSpec {
        id: "open-merge-queue",
        label: "Merge queue",
        message_key: "action-open-merge-queue",
        hint: "merge queue",
        // Palette-only: no default chord is installed by `default_keymap`.
        // A chord was declared here but never bound, so the hint strip,
        // `thegn keys list`, and the Keybindings page all advertised a key
        // that did nothing. Bind it by id in `[keybinds]`.
        default_chords: &[],
        palette: true,
        keywords: &[
            "merge queue",
            "thegn merge list",
            "queue",
            "folds",
            "landing",
            "merge",
            "integrate",
        ],
    },
    ActionSpec {
        id: "open-pr-queue",
        label: "PR queue",
        message_key: "action-open-pr-queue",
        hint: "pr queue",
        // No default chord: `Ctrl Alt q` is the merge queue's, and the two are
        // distinct features. Reachable from the palette and the panel.
        default_chords: &[],
        palette: true,
        keywords: &[
            "pr queue",
            "pull request queue",
            "queue",
            "review",
            "checks",
            "team",
            "babysit",
        ],
    },
    ActionSpec {
        id: "pr-queue-add",
        label: "PR queue: watch this PR",
        message_key: "action-pr-queue-add",
        hint: "watch pr",
        default_chords: &[],
        palette: true,
        keywords: &[
            "pr queue add",
            "watch pr",
            "queue pull request",
            "enqueue pr",
            "shepherd",
        ],
    },
    ActionSpec {
        id: "pr-queue-refresh",
        label: "PR queue: refresh now",
        message_key: "action-pr-queue-refresh",
        hint: "refresh prs",
        default_chords: &[],
        palette: true,
        keywords: [
            "pr queue refresh",
            "pr queue drain",
            "poll pull requests",
            "check prs",
            "refresh pr queue",
        ]
        .as_slice(),
    },
    ActionSpec {
        id: "pr-review-task-handle",
        label: "PR review task: handle queued",
        message_key: "action-pr-review-task-handle",
        hint: "handle review",
        // TUI-only: choose it from the command palette, or press `h` on an
        // explicit per-thread task row in the PR queue panel.
        default_chords: &[],
        palette: true,
        keywords: &[
            "handle review task",
            "resolve review thread",
            "watched pr comments",
            "review agent",
        ],
    },
    ActionSpec {
        id: "share-worktree-port",
        label: "Share worktree port",
        message_key: "action-share-worktree-port",
        hint: "share",
        default_chords: &["Alt Shift S"],
        palette: true,
        keywords: &[
            "share port",
            "expose port",
            "tunnel",
            "share worktree",
            "publish port",
            "forward port",
        ],
    },
    ActionSpec {
        id: "stop-worktree-share",
        label: "Stop worktree shares",
        message_key: "action-stop-worktree-share",
        hint: "unshare",
        default_chords: &[],
        palette: true,
        keywords: &[
            "stop share",
            "unshare",
            "close tunnel",
            "stop port",
            "revoke share",
        ],
    },
    ActionSpec {
        id: "open-shares",
        label: "Open shares panel",
        message_key: "action-open-shares",
        hint: "shares",
        default_chords: &[],
        palette: true,
        keywords: &[
            "shares panel",
            "shared ports",
            "tunnels",
            "open shares",
            "shares",
        ],
    },
    ActionSpec {
        id: "open-keys",
        label: "Open System keybindings",
        message_key: "action-open-keys",
        hint: "keys",
        default_chords: &[],
        palette: true,
        keywords: &[
            "keys",
            "keys list",
            "keys validate",
            "keys hints",
            "keybindings",
            "bindings",
            "shortcuts",
            "system keys",
        ],
    },
    ActionSpec {
        id: "open-logs",
        label: "Open System diagnostic logs",
        message_key: "action-open-logs",
        hint: "logs",
        default_chords: &[],
        palette: true,
        keywords: &[
            "logs",
            "logs tail",
            "logs count",
            "log",
            "diagnostics",
            "system logs",
            "log viewer",
        ],
    },
    ActionSpec {
        id: "palette",
        label: "Command palette",
        message_key: "action-palette",
        hint: "menu",
        default_chords: &["Ctrl Space"],
        palette: true,
        keywords: &[
            "command palette",
            "menu",
            "commands",
            "cmdk",
            "command k",
            "actions",
            "run command",
            "search commands",
        ],
    },
    ActionSpec {
        id: "palette-files",
        label: "Go to file — fuzzy-open a file by path",
        message_key: "action-palette-files",
        hint: "go to file",
        default_chords: &[],
        palette: true,
        keywords: &[
            "go to file",
            "quick open",
            "open file",
            "file picker",
            "find file",
            "file names",
        ],
    },
    ActionSpec {
        id: "palette-content",
        label: "Find in path — search file contents in this worktree",
        message_key: "action-palette-content",
        hint: "find in path",
        default_chords: &[],
        palette: true,
        keywords: &[
            "find in path",
            "find in files",
            "grep",
            "search contents",
            "file contents",
            "content search",
        ],
    },
    ActionSpec {
        id: "launch-menu",
        label: "Launch menu — presets, agents, tools, shell",
        message_key: "action-launch-menu",
        hint: "launch",
        default_chords: &["Ctrl Alt l"],
        palette: true,
        keywords: &[
            "launch",
            "launch menu",
            "preset",
            "presets",
            "agent",
            "tool",
            "shell",
            "run into worktree",
            "open agent",
            "start",
        ],
    },
    ActionSpec {
        id: "plugin-app-drafts",
        label: "Plugin app: draft recovery",
        message_key: "action-plugin-app-drafts",
        hint: "drafts",
        default_chords: &["F2"],
        palette: true,
        keywords: &["plugin", "app", "draft", "recover", "unsaved"],
    },
    ActionSpec {
        id: "plugin-app-requests",
        label: "Plugin app: request recovery",
        message_key: "action-plugin-app-requests",
        hint: "requests",
        default_chords: &["F3"],
        palette: true,
        keywords: &["plugin", "app", "request", "unknown outcome", "recover"],
    },
    ActionSpec {
        id: "help",
        label: "Help — built-in docs",
        message_key: "action-help",
        hint: "help",
        default_chords: &["F1"],
        palette: true,
        keywords: &[
            "help",
            "docs",
            "documentation",
            "manual",
            "keybindings",
            "shortcuts",
            "guide",
            "about",
        ],
    },
    ActionSpec {
        id: "lazygit",
        label: "Open lazygit",
        message_key: "action-lazygit",
        hint: "lazygit",
        default_chords: &["Alt g"],
        palette: true,
        keywords: &[
            "lazygit",
            "git ui",
            "git tui",
            "git",
            "commit",
            "stage",
            "git client",
        ],
    },
    ActionSpec {
        id: "yazi",
        label: "Open yazi drawer",
        message_key: "action-yazi",
        hint: "yazi",
        default_chords: &["Alt y"],
        palette: true,
        keywords: &[
            "yazi",
            "file manager",
            "file browser",
            "files",
            "explorer",
            "drawer",
        ],
    },
    ActionSpec {
        id: "editor",
        label: "Open editor",
        message_key: "action-editor",
        hint: "editor",
        default_chords: &["Alt e"],
        palette: true,
        keywords: &[
            "editor",
            "open editor",
            "edit",
            "vim",
            "nvim",
            "code",
            "text editor",
        ],
    },
    ActionSpec {
        id: "open-in-ide",
        label: "Open focused worktree in IDE",
        message_key: "action-open-in-ide",
        hint: "open in IDE",
        default_chords: &[],
        palette: true,
        keywords: &[
            "ide",
            "open in ide",
            "external editor",
            "project",
            "worktree",
            "vscode",
            "cursor",
            "zed",
        ],
    },
    ActionSpec {
        id: "show-diff",
        label: "Open git diff",
        message_key: "action-show-diff",
        hint: "diff",
        default_chords: &["Alt /"],
        palette: true,
        keywords: &[
            "diff",
            "thegn diff",
            "thegn wt diff",
            "git diff",
            "changes",
            "show diff",
            "unstaged",
            "review changes",
        ],
    },
    ActionSpec {
        id: "git-push",
        label: "Git push (current branch)",
        message_key: "action-git-push",
        hint: "push",
        default_chords: &[],
        palette: true,
        keywords: &[
            "git push",
            "push",
            "upload",
            "publish branch",
            "push branch",
        ],
    },
    ActionSpec {
        id: "git-pull",
        label: "Git pull (current branch)",
        message_key: "action-git-pull",
        hint: "pull",
        default_chords: &[],
        palette: true,
        keywords: &[
            "git pull",
            "pull",
            "sync",
            "update branch",
            "fetch and merge",
        ],
    },
    ActionSpec {
        id: "git-fetch",
        label: "Git fetch (all remotes, prune)",
        message_key: "action-git-fetch",
        hint: "fetch",
        default_chords: &[],
        palette: true,
        keywords: &[
            "git fetch",
            "fetch",
            "prune",
            "refresh remotes",
            "update remotes",
        ],
    },
    ActionSpec {
        id: "rollback",
        label: "Rollback / discard changes…",
        message_key: "action-rollback",
        hint: "rollback",
        default_chords: &[],
        palette: true,
        keywords: &[
            "rollback",
            "discard",
            "revert",
            "undo changes",
            "reset",
            "restore",
            "discard changes",
        ],
    },
    ActionSpec {
        id: "scroll-up",
        label: "Scroll pane up",
        message_key: "action-scroll-up",
        hint: "scroll↑",
        default_chords: &["Shift PageUp", "PageUp"],
        palette: true,
        keywords: &[
            "scroll up",
            "page up",
            "scrollback up",
            "history up",
            "back scroll",
        ],
    },
    ActionSpec {
        id: "scroll-down",
        label: "Scroll pane down",
        message_key: "action-scroll-down",
        hint: "scroll↓",
        default_chords: &["Shift PageDown", "PageDown"],
        palette: true,
        keywords: &[
            "scroll down",
            "page down",
            "scrollback down",
            "history down",
            "forward scroll",
        ],
    },
    ActionSpec {
        id: "copy-pane",
        label: "Copy pane contents",
        message_key: "action-copy-pane",
        hint: "copy",
        default_chords: &["Ctrl Alt c"],
        palette: true,
        keywords: &[
            "copy pane",
            "copy",
            "yank",
            "copy contents",
            "grab output",
            "clipboard",
        ],
    },
    ActionSpec {
        id: "copy-selection",
        label: "Copy selection",
        message_key: "action-copy-selection",
        hint: "copy selection",
        default_chords: &["Ctrl Shift c", "Ctrl Alt Shift c"],
        palette: true,
        keywords: &["copy selection", "selection", "yank"],
    },
    ActionSpec {
        id: "search-pane",
        label: "Search pane history",
        message_key: "action-search-pane",
        hint: "search",
        // Must match what `default_keymap` actually binds. A bare `/` was
        // declared here for a long time while dispatch bound `Ctrl Alt /` —
        // single-key chords are prevented by rule (see the comment beside the
        // `insert_all` in `keymap.rs`), so the hint, `thegn keys list`, and the
        // generated Keybindings page were all advertising a key that does
        // nothing.
        default_chords: &["Ctrl Alt /"],
        palette: true,
        keywords: &[
            "search pane",
            "find",
            "search history",
            "search scrollback",
            "grep pane",
            "find in pane",
        ],
    },
    ActionSpec {
        id: "search-global",
        label: "Search across all panes in the active worktree",
        message_key: "action-search-global",
        hint: "search all",
        default_chords: &["Ctrl /"],
        palette: true,
        keywords: &[
            "search all panes",
            "global search",
            "find across panes",
            "search worktree",
            "grep all",
        ],
    },
    ActionSpec {
        id: "toggle-key-lock",
        label: "Lock/unlock keybinds (pass through)",
        message_key: "action-toggle-key-lock",
        hint: "lock",
        default_chords: &["Ctrl g"],
        palette: true,
        keywords: &[
            "key lock",
            "lock keys",
            "passthrough",
            "pass through",
            "unlock keybinds",
            "disable keybinds",
            "raw input",
        ],
    },
    ActionSpec {
        id: "mode-normal",
        label: "Switch to Normal mode",
        message_key: "action-mode-normal",
        hint: "normal",
        default_chords: &["Ctrl Alt n"],
        palette: true,
        keywords: &["normal mode", "mode", "default mode", "switch mode"],
    },
    ActionSpec {
        id: "mode-vim-normal",
        label: "Switch to Vim-normal mode",
        message_key: "action-mode-vim-normal",
        hint: "vim",
        default_chords: &["Ctrl Alt v"],
        palette: true,
        keywords: &["vim normal", "vim mode", "vi mode", "modal", "vim"],
    },
    ActionSpec {
        id: "mode-vim-insert",
        label: "Switch to Vim-insert mode",
        message_key: "action-mode-vim-insert",
        hint: "insert",
        default_chords: &[],
        palette: true,
        keywords: &["vim insert", "insert mode", "vim", "vi insert"],
    },
    ActionSpec {
        id: "mode-emacs",
        label: "Switch to Emacs mode",
        message_key: "action-mode-emacs",
        hint: "emacs",
        default_chords: &["Ctrl Alt e"],
        palette: true,
        keywords: &["emacs mode", "emacs", "readline mode"],
    },
    ActionSpec {
        id: "toggle-strip",
        label: "Toggle pin strip",
        message_key: "action-toggle-strip",
        hint: "pins",
        default_chords: &["Ctrl Alt b"],
        palette: true,
        keywords: &[
            "pin strip",
            "pins",
            "toggle pins",
            "show pins",
            "hide pins",
            "strip",
        ],
    },
    ActionSpec {
        id: "grow-strip",
        label: "Grow pin strip",
        message_key: "action-grow-strip",
        hint: "pins+",
        default_chords: &["Ctrl Alt ]"],
        palette: true,
        keywords: &[
            "grow pins",
            "bigger pin strip",
            "expand strip",
            "pin strip larger",
            "wider pins",
        ],
    },
    ActionSpec {
        id: "shrink-strip",
        label: "Shrink pin strip",
        message_key: "action-shrink-strip",
        hint: "pins-",
        default_chords: &["Ctrl Alt ["],
        palette: true,
        keywords: &[
            "shrink pins",
            "smaller pin strip",
            "contract strip",
            "pin strip smaller",
            "narrower pins",
        ],
    },
    ActionSpec {
        id: "promote-pin",
        label: "Promote pane to pin strip",
        message_key: "action-promote-pin",
        hint: "pin pane",
        default_chords: &["Ctrl Alt P"],
        palette: true,
        keywords: &[
            "pin pane",
            "promote pin",
            "add pin",
            "pin this pane",
            "move to pins",
        ],
    },
    ActionSpec {
        id: "unpin",
        label: "Unpin focused/first pin",
        message_key: "action-unpin",
        hint: "unpin",
        default_chords: &["Ctrl Alt U"],
        palette: true,
        keywords: &["unpin", "remove pin", "drop pin", "detach pin"],
    },
    ActionSpec {
        id: "quit",
        label: "Quit thegn",
        message_key: "action-quit",
        hint: "quit",
        default_chords: &["Ctrl q"],
        palette: true,
        keywords: &["quit", "exit", "close app", "leave", "shutdown"],
    },
    // The persistent-lifecycle pair (daemon-backed panes): quit is already a
    // detach; these make the two intents explicit and palette-discoverable.
    ActionSpec {
        id: "detach",
        label: "Detach — quit, keep panes running",
        message_key: "action-detach",
        hint: "detach",
        default_chords: &[],
        palette: true,
        keywords: &[
            "detach",
            "quit keep running",
            "background",
            "leave panes running",
            "disconnect",
        ],
    },
    ActionSpec {
        id: "quit-kill",
        label: "Quit and kill sessions",
        message_key: "action-quit-kill",
        hint: "quit+kill",
        default_chords: &[],
        palette: true,
        keywords: &[
            "quit and kill",
            "kill sessions",
            "exit and kill",
            "force quit",
            "shutdown panes",
        ],
    },
    // Media transport (optional [media] feature). Leader: `Alt m`. All inert when
    // media is disabled; surfaced in the palette so they're discoverable.
    ActionSpec {
        id: "media-play-pause",
        label: "Media: Play/Pause",
        message_key: "action-media-play-pause",
        hint: "play/pause",
        default_chords: &["Alt m m"],
        palette: true,
        keywords: &[
            "media",
            "play",
            "pause",
            "play pause",
            "music",
            "toggle playback",
        ],
    },
    ActionSpec {
        id: "media-next",
        label: "Media: Next track",
        message_key: "action-media-next",
        hint: "next",
        default_chords: &["Alt m n"],
        palette: true,
        keywords: &[
            "media",
            "next track",
            "skip track",
            "next song",
            "forward track",
        ],
    },
    ActionSpec {
        id: "media-previous",
        label: "Media: Previous track",
        message_key: "action-media-previous",
        hint: "prev",
        default_chords: &["Alt m p"],
        palette: true,
        keywords: &[
            "media",
            "previous track",
            "prev track",
            "back track",
            "previous song",
        ],
    },
    ActionSpec {
        id: "media-shuffle-toggle",
        label: "Media: Toggle shuffle",
        message_key: "action-media-shuffle-toggle",
        hint: "shuffle",
        default_chords: &["Alt m s"],
        palette: true,
        keywords: &["media", "shuffle", "random", "toggle shuffle"],
    },
    ActionSpec {
        id: "media-loop-cycle",
        label: "Media: Cycle repeat",
        message_key: "action-media-loop-cycle",
        hint: "loop",
        default_chords: &["Alt m r"],
        palette: true,
        keywords: &["media", "repeat", "loop", "cycle repeat", "repeat mode"],
    },
    ActionSpec {
        id: "media-volume-up",
        label: "Media: Volume up",
        message_key: "action-media-volume-up",
        hint: "vol+",
        default_chords: &["Alt m k"],
        palette: true,
        keywords: &["media", "volume up", "louder", "raise volume", "vol up"],
    },
    ActionSpec {
        id: "media-volume-down",
        label: "Media: Volume down",
        message_key: "action-media-volume-down",
        hint: "vol−",
        default_chords: &["Alt m j"],
        palette: true,
        keywords: &[
            "media",
            "volume down",
            "quieter",
            "lower volume",
            "vol down",
        ],
    },
    ActionSpec {
        id: "media-seek-forward",
        label: "Media: Skip forward",
        message_key: "action-media-seek-forward",
        hint: "seek+",
        default_chords: &["Alt m ."],
        palette: true,
        keywords: &[
            "media",
            "seek forward",
            "skip ahead",
            "fast forward",
            "scrub forward",
        ],
    },
    ActionSpec {
        id: "media-seek-back",
        label: "Media: Skip back",
        message_key: "action-media-seek-back",
        hint: "seek−",
        default_chords: &["Alt m ,"],
        palette: true,
        keywords: &["media", "seek back", "rewind", "skip back", "scrub back"],
    },
    ActionSpec {
        id: "media-open-panel",
        label: "Media: Now-Playing panel…",
        message_key: "action-media-open-panel",
        hint: "now playing",
        default_chords: &["Alt m enter"],
        palette: true,
        keywords: &[
            "media",
            "now playing",
            "media panel",
            "player panel",
            "music panel",
        ],
    },
    ActionSpec {
        id: "media-chapter-next",
        label: "Media: Next chapter (video)",
        message_key: "action-media-chapter-next",
        hint: "chapter+",
        default_chords: &["Alt m ]"],
        palette: true,
        keywords: &["media", "next chapter", "chapter forward", "video chapter"],
    },
    ActionSpec {
        id: "media-chapter-prev",
        label: "Media: Previous chapter (video)",
        message_key: "action-media-chapter-prev",
        hint: "chapter−",
        default_chords: &["Alt m ["],
        palette: true,
        keywords: &["media", "previous chapter", "chapter back", "video chapter"],
    },
    ActionSpec {
        id: "media-fullscreen",
        label: "Media: Toggle fullscreen (video)",
        message_key: "action-media-fullscreen",
        hint: "fullscreen",
        default_chords: &["Alt m v"],
        palette: true,
        keywords: &[
            "media",
            "fullscreen video",
            "full screen",
            "maximize video",
            "video fullscreen",
        ],
    },
    ActionSpec {
        id: "media-select-playlist",
        label: "Media: Select playlist…",
        message_key: "action-media-select-playlist",
        hint: "playlist",
        default_chords: &["Alt m l"],
        palette: true,
        keywords: &["media", "playlist", "select playlist", "choose playlist"],
    },
    ActionSpec {
        id: "media-select-player",
        label: "Media: Select player…",
        message_key: "action-media-select-player",
        hint: "player",
        default_chords: &["Alt m o"],
        palette: true,
        keywords: &[
            "media",
            "player",
            "select player",
            "choose player",
            "output device",
        ],
    },
    ActionSpec {
        id: "voice-toggle",
        label: "Voice: toggle recording",
        message_key: "action-voice-toggle",
        hint: "voice",
        default_chords: &["Alt v"],
        palette: true,
        keywords: &[
            "voice",
            "record",
            "dictation",
            "speech to text",
            "transcribe",
            "microphone",
        ],
    },
    ActionSpec {
        id: "voice-cancel",
        label: "Voice: cancel recording/transcription",
        message_key: "action-voice-cancel",
        hint: "voice cancel",
        default_chords: &["Alt V"],
        palette: true,
        keywords: &[
            "voice cancel",
            "cancel recording",
            "discard dictation",
            "stop voice",
            "abort transcription",
        ],
    },
    // Notification routing (items 426/427).
    ActionSpec {
        id: "notify-dnd-toggle",
        label: "Notifications: Toggle do-not-disturb",
        message_key: "action-notify-dnd-toggle",
        hint: "dnd",
        default_chords: &["Ctrl Alt d"],
        palette: true,
        keywords: &[
            "do not disturb",
            "dnd",
            "silence",
            "mute notifications",
            "quiet",
        ],
    },
    ActionSpec {
        id: "notify-mode-cycle",
        label: "Notifications: Cycle routing mode",
        message_key: "action-notify-mode-cycle",
        hint: "notif mode",
        default_chords: &["Ctrl Alt m"],
        palette: true,
        keywords: &[
            "notification mode",
            "routing mode",
            "cycle notifications",
            "notify mode",
        ],
    },
    ActionSpec {
        id: "attention-next",
        label: "Jump to next attention",
        message_key: "action-attention-next",
        hint: "needs you",
        default_chords: &["Alt a"],
        palette: true,
        keywords: &[
            "attention",
            "needs you",
            "next attention",
            "jump to alert",
            "waiting",
            "needs input",
        ],
    },
    ActionSpec {
        id: "jump-lead",
        label: "Jump to the Lead",
        message_key: "action-jump-lead",
        hint: "lead",
        default_chords: &["Alt i"],
        palette: true,
        keywords: &["lead", "meta", "overview", "assistant"],
    },
    ActionSpec {
        id: "lead-approvals",
        label: "Lead: Review pending approvals",
        message_key: "action-lead-approvals",
        hint: "approvals",
        default_chords: &["Alt I"],
        palette: true,
        keywords: &[
            "approvals",
            "approve",
            "reject",
            "review",
            "needs you",
            "lead",
        ],
    },
    ActionSpec {
        id: "mark-all-read",
        label: "Notifications: Mark all as read",
        message_key: "action-mark-all-read",
        hint: "mark all read",
        default_chords: &["Alt Shift R"],
        palette: true,
        keywords: &[
            "mark all read",
            "clear notifications",
            "read all",
            "dismiss all",
            "clear inbox",
        ],
    },
];

pub fn action_specs() -> &'static [ActionSpec] {
    ACTION_SPECS
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every action MUST carry at least one non-empty search keyword — this is
    /// the "new ones are required" gate. The command palette folds `keywords`
    /// into its fuzzy haystack (see `palette::build_command_palette_items`), so a
    /// missing keyword set silently narrows discoverability. Adding an action
    /// without keywords fails here.
    #[test]
    fn every_action_has_search_keywords() {
        for spec in ACTION_SPECS {
            assert!(
                !spec.keywords.is_empty(),
                "action `{}` has no search keywords — add synonyms/alternate \
                 names so it surfaces in the command palette",
                spec.id
            );
            assert!(
                spec.keywords.iter().all(|k| !k.trim().is_empty()),
                "action `{}` has an empty/whitespace keyword",
                spec.id
            );
        }
    }

    #[test]
    fn placement_views_are_searchable_palette_actions() {
        for id in ["placement-plan", "placement-explain"] {
            let spec = ACTION_SPECS
                .iter()
                .find(|spec| spec.id == id)
                .unwrap_or_else(|| panic!("missing placement palette action `{id}`"));
            assert!(spec.palette);
            assert!(!spec.keywords.is_empty());
        }
    }

    #[test]
    fn worktree_lifecycle_actions_are_searchable_by_cli_alias() {
        let remove = ACTION_SPECS
            .iter()
            .find(|spec| spec.id == "close-worktree")
            .expect("close-worktree action spec");
        assert!(remove.keywords.contains(&"wt rm"));
        assert!(remove.keywords.contains(&"thegn wt rm"));

        let folder = ACTION_SPECS
            .iter()
            .find(|spec| spec.id == "move-worktree-to-folder")
            .expect("move-worktree-to-folder action spec");
        assert!(folder.keywords.contains(&"wt folder"));
        assert!(folder.keywords.contains(&"thegn wt folder"));
    }

    fn render_tui_default_chords() -> String {
        let mut rows: Vec<(String, String)> = ACTION_SPECS
            .iter()
            .flat_map(|spec| {
                spec.default_chords
                    .iter()
                    .map(move |chord| ((*chord).to_owned(), spec.id.to_owned()))
            })
            .collect();
        for n in 1..=9 {
            rows.push((
                format!("{} {n}", crate::keymap::SUMMON_WORKTREE_MOD),
                format!("summon-worktree-{n}"),
            ));
            rows.push((
                format!("{} {n}", crate::keymap::SUMMON_WORKSPACE_MOD),
                format!("summon-project-{n}"),
            ));
            rows.push((
                format!("{} {n}", crate::keymap::SUMMON_PIN_MOD),
                format!("summon-pin-{n}"),
            ));
        }
        rows.sort_unstable_by(|(a_chord, a_id), (b_chord, b_id)| {
            a_id.cmp(b_id).then_with(|| a_chord.cmp(b_chord))
        });
        let mut rendered = String::from(
            "# Generated from thegn-host ACTION_SPECS.default_chords + SUMMON_*_MOD (keymap_specs.rs tests).\n\
             # Do not edit: run THEGN_BLESS=1 cargo nextest run -p thegn-host tui_default_chords_tsv\n\
             # One row per (TUI default chord, action id): chord<TAB>id. Read by gui/thegn-gui keymap parity_tests.\n",
        );
        for (chord, id) in rows {
            rendered.push_str(&format!("{chord}\t{id}\n"));
        }
        rendered
    }

    #[test]
    fn tui_default_chords_tsv_matches_action_specs() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test/tui-default-chords.tsv"
        );
        let expected = render_tui_default_chords();
        if std::env::var("THEGN_BLESS").is_ok_and(|value| value == "1") {
            std::fs::write(path, expected).expect("write TUI default chord table");
        } else {
            let actual = std::fs::read_to_string(path).expect("read TUI default chord table");
            assert_eq!(
                actual, expected,
                "test/tui-default-chords.tsv is stale against ACTION_SPECS; run THEGN_BLESS=1 cargo nextest run -p thegn-host tui_default_chords_tsv"
            );
        }
    }

    /// `default_chords` must be what the keymap actually binds.
    ///
    /// It is a *display* field — `chord_hint_for` reads it for the status-bar
    /// hints, `thegn keys list`, and the generated Keybindings help page —
    /// while dispatch comes from `default_keymap`. Nothing kept the two
    /// honest, and `search-pane` drifted: it advertised a bare `/` for a long
    /// time while dispatch bound `Ctrl Alt /`, so every surface published a key
    /// that did nothing.
    #[test]
    fn declared_default_chords_actually_dispatch() {
        use crate::keymap::{Action, Mode, parse_chord};
        use crate::sequence::MatchResult;
        let mut wrong: Vec<String> = Vec::new();
        for spec in ACTION_SPECS {
            let Some(chord) = spec.default_chords.first() else {
                continue;
            };
            let Ok(keys) = parse_chord(chord) else {
                wrong.push(format!("{}: `{chord}` does not parse", spec.id));
                continue;
            };
            // Feed the chord through a fresh default map and see what it fires.
            let mut map = crate::keymap::default_keymap();
            let mut got: Option<Action> = None;
            let app_scoped = Action::from_key(spec.id).is_some_and(|action| action.is_app_scoped());
            for k in keys {
                let result = if app_scoped {
                    map.dispatch_app(Mode::Normal, k)
                } else {
                    map.dispatch(Mode::Normal, k)
                };
                match result {
                    MatchResult::Matched(a) => {
                        got = Some(a);
                        break;
                    }
                    MatchResult::Pending => continue,
                    MatchResult::None => break,
                }
            }
            match got {
                // Some ids are aliases onto a shared Action (e.g. the tool
                // launchers), so compare the resolved action's key, not the id.
                Some(a) if a.key() == spec.id => {}
                Some(a) => wrong.push(format!(
                    "{}: declares `{chord}`, but that fires `{}`",
                    spec.id,
                    a.key()
                )),
                None => wrong.push(format!("{}: declares `{chord}`, which is unbound", spec.id)),
            }
        }
        assert!(
            wrong.is_empty(),
            "default_chords disagree with what default_keymap binds:\n  {}\n\
             Fix the spec (or the binding) — these strings are published to \
             users as real keys.",
            wrong.join("\n  ")
        );
    }
}
