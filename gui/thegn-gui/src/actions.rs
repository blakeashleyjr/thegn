//! Every user-invocable action is one [`UiAction`], dispatched in exactly
//! one place (`App::dispatch`). Key bindings are data ([`keymap`]): a default
//! table merged with the user's `[keybinds]`-style overrides, resolved per
//! context by a pure function. The command palette lists the same actions
//! plus dynamic entries (attach a session, switch tab, pick a theme) and
//! filters them with [`fuzzy`].
//!
//! Actions carry stable ids ([`UiAction::id`]): where the TUI has the same
//! action it is the TUI's own `ACTION_SPECS` id, so one keymap file drives both
//! frontends; GUI-only actions are `gui-…`. [`tui`] is the parity table.

pub mod chord;
pub mod help;
pub mod keymap;
pub mod sidebar_keys;
pub mod tui;

use thegn_term::input::Mods;
use thegn_ui_core::PaneId;
use thegn_ui_core::center::Move;

pub use chord::{Chord, ChordKey, Step};
pub use keymap::{
    Binding, Conflict, ConflictKind, Ctx, Ctxs, Feed, Keymap, OverrideError, OverrideReport, Query,
    SeqState, Source,
};

/// Keys the sidebar understands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarKey {
    /// Next row.
    Down,
    /// Previous row.
    Up,
    /// First row.
    First,
    /// Last row.
    Last,
    /// Activate (attach a session, fold/unfold a repo).
    Open,
    /// Fold the repo (never attaches).
    Collapse,
    /// New shell in the selected worktree.
    NewSession,
}

/// Keys the right panel understands while it has the keyboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelKey {
    /// Next item.
    Down,
    /// Previous item.
    Up,
    /// First item.
    First,
    /// Last item.
    Last,
    /// First item of the next section.
    SectionNext,
    /// Start of this section, or of the one before.
    SectionPrev,
    /// Do what clicking the item does.
    Activate,
    /// Stage the focused changed file.
    Stage,
    /// Unstage the focused changed file.
    Unstage,
    /// Discard the focused changed file's worktree changes (confirms first).
    Discard,
    /// Open the menu of the focused changed file (the keyboard's right click).
    Menu,
}

/// Keys the command palette understands (text is typed, not bound).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteKey {
    /// Run the selected entry.
    Run,
    /// Previous entry.
    Up,
    /// Next entry.
    Down,
    /// A page up.
    PageUp,
    /// A page down.
    PageDown,
    /// Delete the last query character.
    Backspace,
}

/// Keyboard layer used by the native client. The names and transitions match
/// the TUI's `mode-*` actions so the same keybind identifiers work in either
/// frontend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum InputMode {
    /// Standard terminal-friendly bindings.
    #[default]
    Normal,
    /// Vim navigation layer.
    VimNormal,
    /// Vim text-entry layer.
    VimInsert,
    /// Emacs command sequences alongside readline keys.
    Emacs,
}

/// One user action.
#[derive(Clone, Debug, PartialEq)]
pub enum UiAction {
    /// Change the keyboard layer.
    SetInputMode(InputMode),
    /// Open the command palette.
    OpenPalette,
    /// Close it.
    ClosePalette,
    /// New shell session in the selected (or focused pane's) worktree.
    NewSession,
    /// New shell session in this worktree.
    NewSessionIn(String),
    /// Split the focused pane to the right (opens a new shell there).
    SplitRight,
    /// Split the focused pane downward.
    SplitDown,
    /// Close the focused pane (detach, not kill).
    ClosePane,
    /// Move the focused pane into this client's pin strip.
    PinFocused,
    /// Move the selected pin into the active tab and focus it.
    PromotePin,
    /// Remove the selected pane from the pin strip.
    Unpin,
    /// Show or hide this client's pin strip.
    ToggleStrip,
    /// Give the pin strip more height.
    GrowStrip,
    /// Give the center panes more height.
    ShrinkStrip,
    /// Show/hide the sidebar.
    ToggleSidebar,
    /// Show/hide the right panel.
    TogglePanel,
    /// Show the right panel (the current GUI panel is read-only).
    FocusPanel,
    /// Mirror typed input to interactive panes in the active tab.
    SyncPanes,
    /// Move keyboard focus to the sidebar.
    FocusSidebar,
    /// Move keyboard focus to the center.
    FocusCenter,
    /// Next tab.
    NextTab,
    /// Previous tab.
    PrevTab,
    /// Switch to tab `n`.
    SwitchTab(usize),
    /// Close tab `n` (detach all its panes).
    CloseTab(usize),
    /// Close the active tab.
    CloseActiveTab,
    /// Attach this session (switches to its tab when already shown).
    AttachSession(String),
    /// Kill the focused pane's session (interactive panes only).
    KillSession,
    /// Kill the focused session after confirmation.
    QuitKill,
    /// Fork the focused live session.
    ForkSession,
    /// Mark every daemon notification read.
    MarkAllRead,
    /// Open the selected worktree in its configured IDE.
    OpenInIde,
    /// Paste the selected client register into the focused session.
    PasteRegister,
    /// Increase the selected worktree's warm pool target.
    WarmPoolIncrement,
    /// Decrease the selected worktree's warm pool target.
    WarmPoolDecrement,
    /// Show the Info report for the selected worktree.
    OpenInfo,
    /// Inspect the selected worktree's placement plan and last decision.
    InspectPlacement,
    /// Queue the selected worktree's pull request.
    PrQueueAdd,
    /// Start a refresh pass over the selected worktree's PR queue.
    PrQueueRefresh,
    /// Cycle the frame-latency mode.
    CycleLatency,
    /// Toggle the focused pane between observer and interactive.
    ToggleInteractive,
    /// Focus the pane in a direction.
    FocusPane(Move),
    /// Re-list worktrees and sessions.
    Refresh,
    /// Force a full repaint of the current GUI window.
    Redraw,
    /// Report that switching service profiles needs a separate native client.
    SwitchProfile,
    /// Open a separately initialized native client for this service profile.
    SwitchProfileTo(String),
    /// Report that the TUI's local corner-video surface has no GUI equivalent.
    ToggleCorner,
    /// Switch theme preset.
    SetTheme(String),
    /// Quit.
    Quit,
    /// Detach the GUI while daemon-backed panes keep running.
    Detach,
    /// Bigger terminal font.
    ZoomIn,
    /// Smaller terminal font.
    ZoomOut,
    /// Default terminal font size.
    ZoomReset,
    /// Paste the clipboard into the focused interactive pane.
    Paste,
    /// Observer pane: scale its grid to fit the pane (or back to clipping).
    ToggleFit,
    /// Show or hide the frame-time / upload / draw-call readout in the
    /// status bar.
    TogglePerfHud,
    /// Record the composed native GUI view to an asciicast file.
    ToggleRecorder,
    /// Replay the newest GUI recording, read-only.
    EnterReplay,
    /// Export the open (or newest) GUI recording as a `.cast` file.
    ExportCast,
    /// Toggle the key lock: every key but the lock chord goes to the focused
    /// interactive pane's program.
    ToggleKeyLock,
    /// Scroll the focused pane's local history back one page.
    ScrollUp,
    /// Scroll the focused pane's local history forward one page.
    ScrollDown,
    /// Scroll the focused pane to its oldest line.
    ScrollTop,
    /// Scroll the focused pane to the live tail.
    ScrollBottom,
    /// Copy the focused pane's selection.
    CopySelection,
    /// Copy the focused pane's visible screen (the TUI's `copy-pane`).
    CopyPane,
    /// Search the focused pane's screen and scrollback.
    SearchPane,
    /// Search the history of every pane of the shown worktree that this
    /// client holds (the TUI's `search-global`).
    SearchGlobal,
    /// Show a line the pane search found: its pane, scrolled to it. A row of
    /// the search, never bound or listed.
    JumpToSearchHit {
        /// The pane the line is in.
        pane: PaneId,
        /// The line's text.
        line: String,
        /// Lines between it and that pane's newest line.
        from_tail: usize,
    },
    /// Search files in the selected worktree or every registered worktree.
    SearchFiles,
    /// Open the guarded search and replace preview.
    SearchReplaceOpen,
    /// Open the daemon-backed launch catalog picker.
    LaunchMenu,
    /// Close the pane search, restoring the scroll position.
    CloseSearch,
    /// The next search match.
    SearchNext,
    /// The previous search match.
    SearchPrev,
    /// Narrow the sidebar a step.
    SidebarNarrower,
    /// Widen the sidebar a step.
    SidebarWider,
    /// Next theme preset.
    CycleTheme,
    /// Open the terminal monospace font picker.
    SwitchFont,
    /// Use this monospaced font family.
    SelectFont(String),
    /// Open the theme builder.
    ThemeBuilderOpen,
    /// Open the guided setup wizard.
    SetupWizard,
    /// Observer pane / empty center: move focus back to the sidebar.
    BackToSidebar,
    /// A sidebar navigation key.
    Sidebar(SidebarKey),
    /// A right-panel navigation key.
    Panel(PanelKey),
    /// Move the keyboard to the next region: sidebar, panes, panel.
    FocusNextRegion,
    /// Move the keyboard to the previous region.
    FocusPrevRegion,
    /// Copy the focused pane's selection into a named register.
    YankToRegister,
    /// A command-palette navigation key.
    PaletteNav(PaletteKey),
    /// Show thegn's whole TUI full-window (this client's own TUI session).
    EnterTuiMode,
    /// Show this existing `thegn` session full-window (sharing it).
    EnterTuiModeSession(String),
    /// Leave TUI mode: back to the native UI, the TUI keeps running.
    LeaveTuiMode,
    /// Close: the focused pane when the tab is split, else the tab.
    Close,
    /// Split the focused pane along its longer side.
    NewPane,
    /// Step the focused tab's zoom (tiled, the pane alone, full window).
    Zoom,
    /// Grow the focused pane one step toward a direction.
    ResizePane(Move),
    /// Swap the focused pane with its neighbour in a direction.
    SwapPane(Move),
    /// Move the shown tab one place left in its group (no wrap).
    MoveTabLeft,
    /// Move the shown tab one place right in its group (no wrap).
    MoveTabRight,
    /// Move the focused pane into the tab before this one, beside that tab's
    /// focused pane (no wrap).
    MovePaneToPrevTab,
    /// Move the focused pane into the tab after this one (no wrap).
    MovePaneToNextTab,
    /// Move the focused pane into a new tab of its own, right after this one.
    BreakPaneToTab,
    /// Directional navigation (the TUI's `nav-*`: the same move as focus).
    NavPane(Move),
    /// The next worktree in the sidebar's order.
    NextWorktree,
    /// The previous worktree.
    PrevWorktree,
    /// Jump to the worktree at 1-based slot N in visible sidebar order
    /// (TUI `summon-worktree-N`). Out of range is a no-op.
    SummonWorktree(u8),
    /// The next project.
    NextProject,
    /// The previous project.
    PrevProject,
    /// Jump to the project at 1-based slot N in visible sidebar order
    /// (TUI `summon-project-N`). Out of range is a no-op.
    SummonProject(u8),
    /// Focus the pin at 1-based slot `n` in the configured pin strip.
    SummonPin(u8),
    /// Run each action in order as one configured composite.
    Composite(Vec<UiAction>),
    /// Pick a project from the palette.
    SwitchProject,
    /// Open the account picker.
    SwitchAccount,
    /// Open the environment bundle picker.
    SwitchBundle,
    /// Open the identity picker.
    SwitchIdentity,
    /// Pick the isolation profile pinned to the shown worktree.
    SandboxProfile,
    /// Show this project (its first worktree).
    GoProject(String),
    /// Jump to the next pane that rang while out of sight.
    AttentionNext,
    /// A new shell outside any worktree.
    NewTerminal,
    /// Between the terminals and the worktrees.
    ToggleRegion,
    /// Pick a layout for the focused tab from the palette.
    ApplyLayout,
    /// Lay the focused tab out as this preset.
    LayoutPreset(String),
    /// Read a layout from the clipboard and apply it.
    ImportLayout,
    /// Copy the focused tab's layout to the clipboard.
    ExportLayout,
    /// Open (or close) the help pages.
    OpenHelp,
    /// Open (or close) the settings.
    OpenSettings,
    /// Open (or close) the key-binding viewer.
    OpenKeymap,
    /// Open (or close) the notification inbox.
    OpenInbox,
    /// Flip "app keys first": the app's chords win over a program's.
    ToggleAppKeys,
    /// Dismiss every toast on screen.
    DismissToasts,
    /// A lazygit tab in the shown worktree.
    OpenLazygit,
    /// An editor tab in the shown worktree.
    OpenEditor,
    /// Show or hide the shown worktree's drawer (the TUI's `files-drawer`).
    ToggleFilesDrawer,
    /// The TUI's `yazi`: the same toggle as `files-drawer`.
    OpenYazi,
    /// Switch the drawer to its next occupant.
    CycleDrawer,
    /// Pick the drawer's occupant from a list.
    PickDrawer,
    /// A row of that list: show the drawer with this occupant.
    SelectDrawer(String),
    /// A new worktree in the project under the selection (a dialog).
    NewWorktree,
    /// A new worktree from a configured template.
    NewWorktreeFromTemplate,
    /// A new worktree branched off the selected one.
    BranchWorktree,
    /// Add a project (a repository directory).
    NewProject,
    /// Remove a project from thegn (its files stay).
    DeleteProject,
    /// Close the selected worktree, optionally deleting its files.
    CloseWorktree,
    /// File the selected worktree in a folder (or unfile it).
    MoveWorktreeToFolder,
    /// Move the selected worktree up one place.
    MoveItemUp,
    /// Move the selected worktree down one place.
    MoveItemDown,
    /// Rename the selected worktree, folder or project.
    RenameItem,
    /// Pin the selected worktree to the top of its project, or unpin it.
    TogglePin,
    /// Filter the sidebar as you type.
    SidebarFilter,
    /// Open the selected row's context menu.
    SidebarMenu,
    /// Copy the selected worktree's path.
    CopyWorktreePath,
    /// Open the selected worktree's diff.
    ShowDiff,
    /// Open checks and CI logs.
    OpenCi,
    /// Trigger the selected CI workflow.
    CiTrigger,
    /// Rerun the selected CI run.
    CiRerun,
    /// Cancel the selected CI run.
    CiCancel,
    /// Open the merge queue and issues.
    OpenMergeQueue,
    /// Open the PR queue.
    OpenPrQueue,
    /// Open read-only account usage.
    OpenUsage,
    /// Open read-only metrics and client frame stats.
    OpenMonitor,
    /// Open the current calendar month and world clocks.
    OpenCalendar,
    /// Open the read-only pipeline board.
    OpenPipelineBoard,
    /// Open active shares and port forwards.
    OpenShares,
    /// Open the plugin app gallery: the widget fixture, drawn and driven by
    /// the app-view renderer.
    OpenPluginGallery,
    /// Open the current pull request detail.
    OpenPr,
    /// Fetch remotes for the active worktree.
    GitFetch,
    /// Pull the active worktree's current branch.
    GitPull,
    /// Push the active worktree's current branch.
    GitPush,
    /// Open a reviewed confirmation for the active worktree's changes.
    Rollback,
    /// Take every staged change out of the index.
    GitUnstageAll,
    /// Toggle play/pause on the seat-local media player.
    MediaPlayPause,
    /// Skip the seat-local media player to the next track.
    MediaNext,
    /// Return to the previous track on the seat-local media player.
    MediaPrevious,
    /// Toggle shuffle on the seat-local media player.
    MediaShuffleToggle,
    /// Cycle repeat mode on the seat-local media player.
    MediaLoopCycle,
    /// Increase seat-local media volume.
    MediaVolumeUp,
    /// Decrease seat-local media volume.
    MediaVolumeDown,
    /// Seek forward in the current seat-local track.
    MediaSeekForward,
    /// Seek backward in the current seat-local track.
    MediaSeekBack,
    /// Open the seat-local now-playing surface.
    MediaOpenPanel,
    /// Advance to the next chapter on the seat-local media player.
    MediaChapterNext,
    /// Return to the previous chapter on the seat-local media player.
    MediaChapterPrev,
    /// Toggle fullscreen on the seat-local media player.
    MediaFullscreen,
    /// Choose a seat-local media player.
    MediaSelectPlayer,
    /// Choose a playlist from the selected seat-local media player.
    MediaSelectPlaylist,
}

impl UiAction {
    /// Hidden search terms for the command palette. Keep CLI spellings here so
    /// the native client can discover the same typed UI routes by task name.
    pub fn search_terms(&self) -> String {
        let mut terms = self.tui_id().unwrap_or_default().to_string();
        let aliases = match self {
            Self::OpenInbox => "inbox list notify",
            Self::OpenCi => "ci runs thegn ci runs",
            Self::OpenPr => "pr pull request thegn pr status thegn pr open",
            Self::OpenMergeQueue => "merge queue thegn merge list",
            Self::OpenPrQueue => "pr queue",
            Self::ShowDiff => "diff thegn diff wt diff",
            Self::Rollback => "undo discard changes",
            Self::OpenInfo => "info thegn info",
            Self::OpenUsage => "usage thegn usage",
            Self::SetupWizard => "setup thegn setup",
            Self::NewWorktree => "worktree thegn wt new",
            Self::OpenHelp => "help thegn help",
            Self::OpenSettings => "config thegn config",
            Self::OpenPluginGallery => "plugin app view widgets preview",
            Self::SearchReplaceOpen => "search replace thegn search",
            _ => "",
        };
        if !aliases.is_empty() {
            terms.push(' ');
            terms.push_str(aliases);
        }
        terms
    }

    /// The palette label.
    pub fn label(&self) -> String {
        match self {
            Self::SetInputMode(mode) => match mode {
                InputMode::Normal => "Switch to Normal mode".into(),
                InputMode::VimNormal => "Switch to Vim-normal mode".into(),
                InputMode::VimInsert => "Switch to Vim-insert mode".into(),
                InputMode::Emacs => "Switch to Emacs mode".into(),
            },
            Self::OpenPalette => "Command palette".into(),
            Self::ClosePalette => "Close palette".into(),
            Self::NewSession => "New shell session".into(),
            Self::NewSessionIn(w) => {
                format!("New shell session in {}", w.rsplit('/').next().unwrap_or(w))
            }
            Self::SplitRight => "Split right".into(),
            Self::SplitDown => "Split down".into(),
            Self::ClosePane => "Close pane (detach)".into(),
            Self::PinFocused => "Pin focused pane".into(),
            Self::PromotePin => "Promote selected pin into active tab".into(),
            Self::Unpin => "Unpin selected pane".into(),
            Self::ToggleStrip => "Show or hide pin strip".into(),
            Self::GrowStrip => "Grow pin strip".into(),
            Self::ShrinkStrip => "Shrink pin strip".into(),
            Self::ToggleSidebar => "Toggle sidebar".into(),
            Self::TogglePanel => "Toggle right panel".into(),
            Self::FocusPanel => "Focus right panel".into(),
            Self::SyncPanes => "Toggle synchronized pane input".into(),
            Self::FocusSidebar => "Focus sidebar".into(),
            Self::FocusCenter => "Focus panes".into(),
            Self::NextTab => "Next tab".into(),
            Self::PrevTab => "Previous tab".into(),
            Self::SwitchTab(n) => format!("Switch to tab {}", n + 1),
            Self::CloseTab(n) => format!("Close tab {}", n + 1),
            Self::CloseActiveTab => "Close tab (detach)".into(),
            Self::AttachSession(s) => format!("Attach session {s}"),
            Self::KillSession => "Kill focused session".into(),
            Self::QuitKill => "Kill focused session…".into(),
            Self::ForkSession => "Fork focused session".into(),
            Self::MarkAllRead => "Notifications: mark all as read".into(),
            Self::OpenInIde => "Open worktree in IDE".into(),
            Self::PasteRegister => "Paste from register".into(),
            Self::WarmPoolIncrement => "Warm pool: add a spare".into(),
            Self::WarmPoolDecrement => "Warm pool: remove a spare".into(),
            Self::OpenInfo => "Info screen".into(),
            Self::InspectPlacement => {
                "Hosts / Fleet: inspect placement for selected worktree".into()
            }
            Self::PrQueueAdd => "PR queue: watch this PR".into(),
            Self::PrQueueRefresh => "PR queue: refresh now".into(),
            Self::CycleLatency => "Cycle latency mode".into(),
            Self::ToggleInteractive => "Toggle interactive / observer".into(),
            Self::FocusPane(m) => format!("Focus pane {m:?}")
                .to_lowercase()
                .replace("focus pane", "Focus pane"),
            Self::Refresh => "Refresh sessions".into(),
            Self::Redraw => "Redraw screen".into(),
            Self::SwitchProfile => "Switch profile".into(),
            Self::SwitchProfileTo(name) => format!("Open profile: {name}"),
            Self::ToggleCorner => "Toggle corner overlay (video)".into(),
            Self::SetTheme(t) => format!("Theme: {t}"),
            Self::Quit => "Quit".into(),
            Self::Detach => "Detach — quit, keep panes running".into(),
            Self::ZoomIn => "Zoom in (terminal font)".into(),
            Self::ZoomOut => "Zoom out (terminal font)".into(),
            Self::ZoomReset => "Reset zoom".into(),
            Self::Paste => "Paste".into(),
            Self::ToggleFit => "Fit observer grid to pane".into(),
            Self::ToggleKeyLock => "Toggle key lock (keys go to the program)".into(),
            Self::TogglePerfHud => "Toggle performance readout".into(),
            Self::ToggleRecorder => "Toggle GUI recorder".into(),
            Self::EnterReplay => "Replay the latest GUI recording".into(),
            Self::ExportCast => "Export the GUI recording as a cast file".into(),
            Self::ScrollUp => "Scroll back one page".into(),
            Self::ScrollDown => "Scroll forward one page".into(),
            Self::ScrollTop => "Scroll to the oldest line".into(),
            Self::ScrollBottom => "Scroll to the live tail".into(),
            Self::CopySelection => "Copy selection".into(),
            Self::CopyPane => "Copy pane contents".into(),
            Self::SearchPane => "Search pane history".into(),
            Self::SearchGlobal => "Search across all panes (worktree scope)".into(),
            Self::JumpToSearchHit { line, .. } => line.clone(),
            Self::SearchFiles => "Search files in worktree…".into(),
            Self::SearchReplaceOpen => "Search & Replace — workspace-wide find and replace".into(),
            Self::LaunchMenu => "Launch menu — presets, agents, tools, shell".into(),
            Self::CloseSearch => "Close search".into(),
            Self::SearchNext => "Next search match".into(),
            Self::SearchPrev => "Previous search match".into(),
            Self::SidebarNarrower => "Narrow sidebar".into(),
            Self::SidebarWider => "Widen sidebar".into(),
            Self::CycleTheme => "Next theme".into(),
            Self::SwitchFont => "Switch font".into(),
            Self::SelectFont(name) => format!("Use font: {name}"),
            Self::ThemeBuilderOpen => "Theme builder — make and save a theme".into(),
            Self::SetupWizard => "Setup wizard".into(),
            Self::BackToSidebar => "Back to sidebar".into(),
            Self::Sidebar(k) => match k {
                SidebarKey::Down => "Sidebar: next row",
                SidebarKey::Up => "Sidebar: previous row",
                SidebarKey::First => "Sidebar: first row",
                SidebarKey::Last => "Sidebar: last row",
                SidebarKey::Open => "Sidebar: open / fold row",
                SidebarKey::Collapse => "Sidebar: fold repo",
                SidebarKey::NewSession => "Sidebar: new shell in worktree",
            }
            .into(),
            Self::Panel(k) => match k {
                PanelKey::Down => "Panel: next item",
                PanelKey::Up => "Panel: previous item",
                PanelKey::First => "Panel: first item",
                PanelKey::Last => "Panel: last item",
                PanelKey::SectionNext => "Panel: next section",
                PanelKey::SectionPrev => "Panel: previous section",
                PanelKey::Activate => "Panel: open item",
                PanelKey::Stage => "Panel: stage file",
                PanelKey::Unstage => "Panel: unstage file",
                PanelKey::Discard => "Panel: discard file changes…",
                PanelKey::Menu => "Panel: menu for the file",
            }
            .into(),
            Self::FocusNextRegion => "Focus next region".into(),
            Self::FocusPrevRegion => "Focus previous region".into(),
            Self::YankToRegister => "Copy selection to register…".into(),
            Self::EnterTuiMode => "TUI mode: full-window thegn terminal UI".into(),
            Self::EnterTuiModeSession(s) => format!("TUI mode: share thegn session {s}"),
            Self::LeaveTuiMode => "Leave TUI mode".into(),
            Self::Close => "Close pane or tab".into(),
            Self::NewPane => "New pane (split the longer side)".into(),
            Self::Zoom => "Zoom pane (cycle)".into(),
            Self::ResizePane(m) => format!("Resize pane {}", dir_word(*m)),
            Self::SwapPane(m) => format!("Swap pane {}", dir_word(*m)),
            Self::MoveTabLeft => "Move tab left".into(),
            Self::MoveTabRight => "Move tab right".into(),
            Self::MovePaneToPrevTab => "Move pane to previous tab".into(),
            Self::MovePaneToNextTab => "Move pane to next tab".into(),
            Self::BreakPaneToTab => "Break pane to its own tab".into(),
            Self::NavPane(m) => format!("Navigate {}", dir_word(*m)),
            Self::NextWorktree => "Next worktree".into(),
            Self::PrevWorktree => "Previous worktree".into(),
            Self::SummonWorktree(n) => format!("Jump to worktree {n}"),
            Self::NextProject => "Next project".into(),
            Self::PrevProject => "Previous project".into(),
            Self::SummonProject(n) => format!("Jump to project {n}"),
            Self::SummonPin(n) => format!("Focus pin {n}"),
            Self::Composite(actions) => format!("Run {} actions", actions.len()),
            Self::SwitchProject => "Switch project…".into(),
            Self::SwitchAccount => "Switch agent account".into(),
            Self::SwitchBundle => "Switch environment bundle".into(),
            Self::SwitchIdentity => "Switch identity".into(),
            Self::SandboxProfile => "Isolation profile for this worktree…".into(),
            Self::GoProject(root) => format!(
                "Project: {}",
                root.trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap_or(root)
            ),
            Self::AttentionNext => "Jump to the next pane that needs attention".into(),
            Self::NewTerminal => "New terminal".into(),
            Self::ToggleRegion => "Toggle workspaces / terminals".into(),
            Self::ApplyLayout => "Apply a layout…".into(),
            Self::LayoutPreset(name) => format!("Layout: {name}"),
            Self::ImportLayout => "Import layout from the clipboard".into(),
            Self::ExportLayout => "Copy this layout to the clipboard".into(),
            Self::OpenHelp => "Help: the pages and the key reference".into(),
            Self::OpenSettings => "Settings: theme, font, latency, keys".into(),
            Self::OpenKeymap => "Key bindings: every binding and its conflicts".into(),
            Self::OpenInbox => "Notifications: the inbox".into(),
            Self::ToggleAppKeys => {
                "Toggle app keys first (F1 and chords win over the program)".into()
            }
            Self::DismissToasts => "Dismiss notifications on screen".into(),
            Self::OpenLazygit => "Open lazygit".into(),
            Self::OpenEditor => "Open the editor".into(),
            Self::ToggleFilesDrawer => "Toggle files drawer".into(),
            Self::OpenYazi => "Open yazi drawer".into(),
            Self::CycleDrawer => "Cycle drawer occupant".into(),
            Self::PickDrawer => "Pick drawer occupant".into(),
            Self::SelectDrawer(id) => crate::app::drawer_ops::occupant_label(id),
            Self::NewWorktree => "New worktree…".into(),
            Self::NewWorktreeFromTemplate => "New worktree from template…".into(),
            Self::BranchWorktree => "Branch a new worktree off this one…".into(),
            Self::NewProject => "New project…".into(),
            Self::DeleteProject => "Remove project…".into(),
            Self::CloseWorktree => "Close worktree…".into(),
            Self::MoveWorktreeToFolder => "Move worktree to folder…".into(),
            Self::MoveItemUp => "Move worktree up".into(),
            Self::MoveItemDown => "Move worktree down".into(),
            Self::RenameItem => "Rename worktree, folder or project…".into(),
            Self::TogglePin => "Pin or unpin worktree".into(),
            Self::SidebarFilter => "Filter the sidebar".into(),
            Self::SidebarMenu => "Sidebar: row menu".into(),
            Self::CopyWorktreePath => "Copy worktree path".into(),
            Self::ShowDiff => "Show worktree diff".into(),
            Self::OpenCi => "Open checks and CI logs".into(),
            Self::CiTrigger => "CI: trigger selected workflow".into(),
            Self::CiRerun => "CI: rerun selected run".into(),
            Self::CiCancel => "CI: cancel selected run".into(),
            Self::OpenMergeQueue => "Queues and issues".into(),
            Self::OpenPrQueue => "Open pull request queue".into(),
            Self::OpenUsage => "Usage: accounts and spending windows".into(),
            Self::OpenMonitor => "Monitor: metrics and frame stats".into(),
            Self::OpenCalendar => "Calendar and world clocks".into(),
            Self::OpenPipelineBoard => "Pipeline board".into(),
            Self::OpenShares => "Open shares panel".into(),
            Self::OpenPluginGallery => "Plugin app gallery".into(),
            Self::OpenPr => "Pull request details".into(),
            Self::GitFetch => "Fetch git remotes".into(),
            Self::GitPull => "Pull current branch".into(),
            Self::GitPush => "Push current branch".into(),
            Self::Rollback => "Rollback / discard changes…".into(),
            Self::GitUnstageAll => "Unstage all changes".into(),
            Self::MediaPlayPause => "Media: Play/Pause".into(),
            Self::MediaNext => "Media: Next track".into(),
            Self::MediaPrevious => "Media: Previous track".into(),
            Self::MediaShuffleToggle => "Media: Toggle shuffle".into(),
            Self::MediaLoopCycle => "Media: Cycle repeat".into(),
            Self::MediaVolumeUp => "Media: Volume up".into(),
            Self::MediaVolumeDown => "Media: Volume down".into(),
            Self::MediaSeekForward => "Media: Skip forward".into(),
            Self::MediaSeekBack => "Media: Skip back".into(),
            Self::MediaOpenPanel => "Media: Now Playing".into(),
            Self::MediaChapterNext => "Media: Next chapter".into(),
            Self::MediaChapterPrev => "Media: Previous chapter".into(),
            Self::MediaFullscreen => "Media: Toggle fullscreen".into(),
            Self::MediaSelectPlayer => "Media: Select player…".into(),
            Self::MediaSelectPlaylist => "Media: Select playlist…".into(),
            Self::PaletteNav(k) => match k {
                PaletteKey::Run => "Palette: run entry",
                PaletteKey::Up => "Palette: previous entry",
                PaletteKey::Down => "Palette: next entry",
                PaletteKey::PageUp => "Palette: page up",
                PaletteKey::PageDown => "Palette: page down",
                PaletteKey::Backspace => "Palette: delete character",
            }
            .into(),
        }
    }

    /// The stable id: the TUI's `ACTION_SPECS` id where the TUI has this
    /// action, else a `gui-…` id. `None` for actions that carry a runtime
    /// payload and so cannot be bound (attach a session, set a named theme…).
    pub fn id(&self) -> Option<String> {
        if let Self::SwitchTab(n) = self {
            return Some(format!("gui-switch-tab-{}", n + 1));
        }
        if let Self::SummonWorktree(n) = self {
            return (1..=9).contains(n).then(|| format!("summon-worktree-{n}"));
        }
        if let Self::SummonProject(n) = self {
            return (1..=9).contains(n).then(|| format!("summon-project-{n}"));
        }
        if let Self::SummonPin(n) = self {
            return (1..=9).contains(n).then(|| format!("summon-pin-{n}"));
        }
        id_table()
            .into_iter()
            .find(|(_, a)| a == self)
            .map(|(id, _)| id.to_string())
    }

    /// The TUI action id for this action, when the TUI has it.
    pub fn tui_id(&self) -> Option<&'static str> {
        id_table()
            .into_iter()
            .find(|(id, a)| a == self && !id.starts_with("gui-"))
            .map(|(id, _)| id)
    }

    /// The action for a stable id (TUI or GUI-only).
    pub fn from_id(id: &str) -> Option<Self> {
        // `setup-wizard` is canonical. Keep the GUI id accepted for configs
        // written by earlier versions.
        if matches!(id, "setup-wizard" | "gui-setup-wizard") {
            return Some(Self::SetupWizard);
        }
        if id == "gui-copy-selection" {
            return Some(Self::CopySelection);
        }
        if let Some(n) = id
            .strip_prefix("gui-switch-tab-")
            .and_then(|n| n.parse::<usize>().ok())
        {
            return (1..=9).contains(&n).then(|| Self::SwitchTab(n - 1));
        }
        for prefix in [
            "summon-worktree-",
            "summon-project-",
            "summon-workspace-",
            "summon-pin-",
        ] {
            if let Some(n) = id.strip_prefix(prefix).and_then(|n| n.parse::<u8>().ok()) {
                if (1..=9).contains(&n) {
                    return Some(match prefix {
                        "summon-worktree-" => Self::SummonWorktree(n),
                        "summon-pin-" => Self::SummonPin(n),
                        _ => Self::SummonProject(n),
                    });
                }
                return None;
            }
        }
        id_table()
            .into_iter()
            .find(|(i, _)| *i == id)
            .map(|(_, a)| a)
    }
}

fn dir_word(m: Move) -> &'static str {
    match m {
        Move::Left => "left",
        Move::Right => "right",
        Move::Up => "up",
        Move::Down => "down",
    }
}

/// Every bindable action with its stable id. TUI ids come first in meaning:
/// a row whose id lacks the `gui-` prefix is the TUI's own action.
pub fn id_table() -> Vec<(&'static str, UiAction)> {
    use UiAction as A;
    vec![
        ("mode-normal", A::SetInputMode(InputMode::Normal)),
        ("mode-vim-normal", A::SetInputMode(InputMode::VimNormal)),
        ("mode-vim-insert", A::SetInputMode(InputMode::VimInsert)),
        ("mode-emacs", A::SetInputMode(InputMode::Emacs)),
        ("palette", A::OpenPalette),
        ("gui-palette-close", A::ClosePalette),
        ("new-tab", A::NewSession),
        ("split-right", A::SplitRight),
        ("split-down", A::SplitDown),
        ("close-pane", A::ClosePane),
        ("promote-pin", A::PinFocused),
        ("gui-promote-pin-to-center", A::PromotePin),
        ("unpin", A::Unpin),
        ("toggle-strip", A::ToggleStrip),
        ("grow-strip", A::GrowStrip),
        ("shrink-strip", A::ShrinkStrip),
        ("toggle-sidebar", A::ToggleSidebar),
        ("toggle-panel", A::TogglePanel),
        ("focus-panel", A::FocusPanel),
        ("sync-panes", A::SyncPanes),
        ("focus-sidebar", A::FocusSidebar),
        ("gui-focus-center", A::FocusCenter),
        ("next-tab", A::NextTab),
        ("prev-tab", A::PrevTab),
        ("close-tab", A::CloseActiveTab),
        ("gui-kill-session", A::KillSession),
        ("quit-kill", A::QuitKill),
        ("fork-session", A::ForkSession),
        ("mark-all-read", A::MarkAllRead),
        ("open-in-ide", A::OpenInIde),
        ("paste-register", A::PasteRegister),
        ("warm-pool-increment", A::WarmPoolIncrement),
        ("warm-pool-decrement", A::WarmPoolDecrement),
        ("open-info", A::OpenInfo),
        ("gui-placement-inspect", A::InspectPlacement),
        ("pr-queue-add", A::PrQueueAdd),
        ("pr-queue-refresh", A::PrQueueRefresh),
        ("gui-cycle-latency", A::CycleLatency),
        ("gui-toggle-interactive", A::ToggleInteractive),
        ("focus-left", A::FocusPane(Move::Left)),
        ("focus-right", A::FocusPane(Move::Right)),
        ("focus-up", A::FocusPane(Move::Up)),
        ("focus-down", A::FocusPane(Move::Down)),
        ("gui-refresh", A::Refresh),
        ("redraw", A::Redraw),
        ("switch-profile", A::SwitchProfile),
        ("toggle-corner", A::ToggleCorner),
        ("quit", A::Quit),
        ("detach", A::Detach),
        ("gui-zoom-in", A::ZoomIn),
        ("gui-zoom-out", A::ZoomOut),
        ("gui-zoom-reset", A::ZoomReset),
        ("gui-paste", A::Paste),
        ("gui-toggle-fit", A::ToggleFit),
        ("toggle-key-lock", A::ToggleKeyLock),
        ("gui-perf-hud", A::TogglePerfHud),
        ("toggle-recorder", A::ToggleRecorder),
        ("enter-replay", A::EnterReplay),
        ("export-cast", A::ExportCast),
        ("scroll-up", A::ScrollUp),
        ("scroll-down", A::ScrollDown),
        ("gui-scroll-top", A::ScrollTop),
        ("gui-scroll-bottom", A::ScrollBottom),
        ("copy-selection", A::CopySelection),
        ("copy-pane", A::CopyPane),
        ("search-pane", A::SearchPane),
        ("search-global", A::SearchGlobal),
        ("gui-search-files", A::SearchFiles),
        ("search-replace-open", A::SearchReplaceOpen),
        ("launch-menu", A::LaunchMenu),
        ("gui-search-close", A::CloseSearch),
        ("gui-search-next", A::SearchNext),
        ("gui-search-prev", A::SearchPrev),
        ("sidebar-narrower", A::SidebarNarrower),
        ("sidebar-wider", A::SidebarWider),
        ("cycle-theme", A::CycleTheme),
        ("switch-font", A::SwitchFont),
        ("theme-builder-open", A::ThemeBuilderOpen),
        ("setup-wizard", A::SetupWizard),
        ("gui-back-to-sidebar", A::BackToSidebar),
        ("gui-sidebar-down", A::Sidebar(SidebarKey::Down)),
        ("gui-sidebar-up", A::Sidebar(SidebarKey::Up)),
        ("gui-sidebar-first", A::Sidebar(SidebarKey::First)),
        ("gui-sidebar-last", A::Sidebar(SidebarKey::Last)),
        ("gui-sidebar-open", A::Sidebar(SidebarKey::Open)),
        ("gui-sidebar-collapse", A::Sidebar(SidebarKey::Collapse)),
        ("gui-sidebar-new", A::Sidebar(SidebarKey::NewSession)),
        ("gui-panel-down", A::Panel(PanelKey::Down)),
        ("gui-panel-up", A::Panel(PanelKey::Up)),
        ("gui-panel-first", A::Panel(PanelKey::First)),
        ("gui-panel-last", A::Panel(PanelKey::Last)),
        ("gui-panel-section-next", A::Panel(PanelKey::SectionNext)),
        ("gui-panel-section-prev", A::Panel(PanelKey::SectionPrev)),
        ("gui-panel-open", A::Panel(PanelKey::Activate)),
        ("gui-panel-stage", A::Panel(PanelKey::Stage)),
        ("gui-panel-unstage", A::Panel(PanelKey::Unstage)),
        ("gui-panel-discard", A::Panel(PanelKey::Discard)),
        ("gui-panel-menu", A::Panel(PanelKey::Menu)),
        ("gui-git-unstage-all", A::GitUnstageAll),
        ("gui-focus-next-region", A::FocusNextRegion),
        ("gui-focus-prev-region", A::FocusPrevRegion),
        ("gui-yank-to-register", A::YankToRegister),
        ("gui-palette-run", A::PaletteNav(PaletteKey::Run)),
        ("gui-palette-up", A::PaletteNav(PaletteKey::Up)),
        ("gui-palette-down", A::PaletteNav(PaletteKey::Down)),
        ("gui-palette-page-up", A::PaletteNav(PaletteKey::PageUp)),
        ("gui-palette-page-down", A::PaletteNav(PaletteKey::PageDown)),
        (
            "gui-palette-backspace",
            A::PaletteNav(PaletteKey::Backspace),
        ),
        ("gui-tui-enter", A::EnterTuiMode),
        ("gui-tui-leave", A::LeaveTuiMode),
        ("close", A::Close),
        ("new-pane", A::NewPane),
        ("zoom", A::Zoom),
        ("resize-left", A::ResizePane(Move::Left)),
        ("resize-right", A::ResizePane(Move::Right)),
        ("resize-up", A::ResizePane(Move::Up)),
        ("resize-down", A::ResizePane(Move::Down)),
        ("swap-pane-left", A::SwapPane(Move::Left)),
        ("swap-pane-right", A::SwapPane(Move::Right)),
        ("swap-pane-up", A::SwapPane(Move::Up)),
        ("swap-pane-down", A::SwapPane(Move::Down)),
        ("move-tab-left", A::MoveTabLeft),
        ("move-tab-right", A::MoveTabRight),
        ("move-pane-to-prev-tab", A::MovePaneToPrevTab),
        ("move-pane-to-next-tab", A::MovePaneToNextTab),
        ("break-pane-to-tab", A::BreakPaneToTab),
        ("nav-left", A::NavPane(Move::Left)),
        ("nav-right", A::NavPane(Move::Right)),
        ("nav-up", A::NavPane(Move::Up)),
        ("nav-down", A::NavPane(Move::Down)),
        ("next-worktree", A::NextWorktree),
        ("prev-worktree", A::PrevWorktree),
        ("next-project", A::NextProject),
        ("prev-project", A::PrevProject),
        ("switch-project", A::SwitchProject),
        ("switch-account", A::SwitchAccount),
        ("switch-bundle", A::SwitchBundle),
        ("switch-identity", A::SwitchIdentity),
        ("sandbox-profile", A::SandboxProfile),
        ("attention-next", A::AttentionNext),
        ("new-terminal", A::NewTerminal),
        ("toggle-region", A::ToggleRegion),
        ("apply-layout", A::ApplyLayout),
        ("import-layout", A::ImportLayout),
        ("export-layout", A::ExportLayout),
        ("help", A::OpenHelp),
        ("gui-settings", A::OpenSettings),
        ("gui-keymap", A::OpenKeymap),
        ("toggle-notifications", A::OpenInbox),
        ("gui-app-keys-first", A::ToggleAppKeys),
        ("gui-dismiss-toasts", A::DismissToasts),
        ("lazygit", A::OpenLazygit),
        ("editor", A::OpenEditor),
        ("files-drawer", A::ToggleFilesDrawer),
        ("yazi", A::OpenYazi),
        ("drawer-cycle", A::CycleDrawer),
        ("drawer-pick", A::PickDrawer),
        ("new-worktree", A::NewWorktree),
        ("new-worktree-from-template", A::NewWorktreeFromTemplate),
        ("gui-branch-worktree", A::BranchWorktree),
        ("new-project", A::NewProject),
        ("delete-project", A::DeleteProject),
        ("close-worktree", A::CloseWorktree),
        ("move-worktree-to-folder", A::MoveWorktreeToFolder),
        ("move-item-up", A::MoveItemUp),
        ("move-item-down", A::MoveItemDown),
        ("gui-sidebar-rename", A::RenameItem),
        ("gui-sidebar-pin", A::TogglePin),
        ("gui-sidebar-filter", A::SidebarFilter),
        ("gui-sidebar-menu", A::SidebarMenu),
        ("gui-copy-worktree-path", A::CopyWorktreePath),
        ("show-diff", A::ShowDiff),
        ("open-ci", A::OpenCi),
        ("gui-ci-trigger", A::CiTrigger),
        ("gui-ci-rerun", A::CiRerun),
        ("gui-ci-cancel", A::CiCancel),
        ("open-merge-queue", A::OpenMergeQueue),
        ("open-pr-queue", A::OpenPrQueue),
        ("open-usage", A::OpenUsage),
        ("open-monitor", A::OpenMonitor),
        ("open-calendar", A::OpenCalendar),
        ("open-pipeline-board", A::OpenPipelineBoard),
        ("open-shares", A::OpenShares),
        ("gui-plugin-gallery", A::OpenPluginGallery),
        ("gui-open-pr", A::OpenPr),
        ("git-fetch", A::GitFetch),
        ("git-pull", A::GitPull),
        ("git-push", A::GitPush),
        ("media-play-pause", A::MediaPlayPause),
        ("media-next", A::MediaNext),
        ("media-previous", A::MediaPrevious),
        ("media-shuffle-toggle", A::MediaShuffleToggle),
        ("media-loop-cycle", A::MediaLoopCycle),
        ("media-volume-up", A::MediaVolumeUp),
        ("media-volume-down", A::MediaVolumeDown),
        ("media-seek-forward", A::MediaSeekForward),
        ("media-seek-back", A::MediaSeekBack),
        ("media-open-panel", A::MediaOpenPanel),
        ("media-chapter-next", A::MediaChapterNext),
        ("media-chapter-prev", A::MediaChapterPrev),
        ("media-fullscreen", A::MediaFullscreen),
        ("media-select-player", A::MediaSelectPlayer),
        ("media-select-playlist", A::MediaSelectPlaylist),
        ("rollback", A::Rollback),
    ]
}

/// Whether a browser lets this binding's trigger reach the page: F-keys, Alt
/// chords, and the leader (Ctrl+Shift+Space is not a browser shortcut).
pub fn browser_safe(b: &Binding) -> bool {
    b.seq.iter().any(|s| match s {
        Step::Leader => true,
        Step::Chord(c) => {
            matches!(c.key, ChordKey::Key(thegn_term::input::Key::F(_)))
                || c.mods.contains(Mods::ALT)
        }
    })
}

/// Whether this build runs in a browser.
pub const IN_BROWSER: bool = cfg!(target_arch = "wasm32");

/// Bindings worth showing as a hint for `action`: global or UI triggers, not
/// the palette's or sidebar's own navigation keys.
fn hint_bindings<'a>(km: &'a Keymap, action: &UiAction, in_browser: bool) -> Vec<&'a Binding> {
    let mut v: Vec<&Binding> = km
        .bindings()
        .iter()
        // A hint names a chord of the ordinary keymap, not a Vim or Emacs one.
        .filter(|b| b.mode.is_none() && &b.action == action)
        .collect();
    if in_browser {
        v.sort_by_key(|b| !browser_safe(b));
    }
    v
}

/// Every hint for `action`, the ones that work on this target first (in a
/// browser: browser-safe chords), at most `max`, joined with " · ".
pub fn hints(km: &Keymap, action: &UiAction, in_browser: bool, max: usize) -> Option<String> {
    let out: Vec<String> = hint_bindings(km, action, in_browser)
        .iter()
        .take(max)
        .map(|b| b.label(&km.leader))
        .collect();
    (!out.is_empty()).then(|| out.join(" · "))
}

/// The one hint to print for `action` on this target.
pub fn primary_hint(km: &Keymap, action: &UiAction) -> String {
    hint_bindings(km, action, IN_BROWSER)
        .first()
        .map(|b| b.label(&km.leader))
        .unwrap_or_default()
}

/// Fuzzy subsequence match of `query` in `label`, case-insensitive. `None`
/// when some query char is missing; otherwise a score (higher is better)
/// rewarding consecutive runs, word starts and short labels.
pub fn fuzzy(query: &str, label: &str) -> Option<i32> {
    let q: Vec<char> = query
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect();
    if q.is_empty() {
        return Some(0);
    }
    let l: Vec<char> = label.chars().flat_map(char::to_lowercase).collect();
    let mut score = 0i32;
    let mut qi = 0;
    let mut prev_match: Option<usize> = None;
    for (i, &c) in l.iter().enumerate() {
        if qi < q.len() && c == q[qi] {
            score += 10;
            if prev_match == Some(i.wrapping_sub(1)) {
                score += 15;
            }
            if i == 0 || !l[i - 1].is_alphanumeric() {
                score += 20;
            }
            prev_match = Some(i);
            qi += 1;
        }
    }
    (qi == q.len()).then(|| score - l.len() as i32 / 4)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn browser_hints_put_safe_chords_first() {
        let km = Keymap::new();
        assert_eq!(
            hints(&km, &UiAction::OpenPalette, false, 2).as_deref(),
            Some("Ctrl+Shift+P · Ctrl+Space")
        );
        assert_eq!(
            hints(&km, &UiAction::OpenPalette, true, 2).as_deref(),
            Some("Alt+P · Ctrl+Shift+Space P")
        );
        assert_eq!(
            hints(&km, &UiAction::SplitRight, true, 1).as_deref(),
            Some("Alt+\\")
        );
        assert_eq!(
            primary_hint(&km, &UiAction::ToggleSidebar),
            if IN_BROWSER { "Alt+B" } else { "Ctrl+Shift+B" }
        );
        // The leader sequence is a hint too, labelled with the leader chord.
        assert!(
            km.labels_for(&UiAction::OpenPalette)
                .contains(&"Ctrl+Shift+Space P".to_string())
        );
    }

    #[test]
    fn ids_round_trip_and_are_unique() {
        let table = id_table();
        for (i, (id, a)) in table.iter().enumerate() {
            assert_eq!(UiAction::from_id(id).as_ref(), Some(a), "{id}");
            assert_eq!(a.id().as_deref(), Some(*id));
            assert!(
                table[i + 1..].iter().all(|(o, oa)| o != id && oa != a),
                "{id} is listed twice"
            );
        }
        assert_eq!(
            UiAction::SwitchTab(2).id().as_deref(),
            Some("gui-switch-tab-3")
        );
        assert_eq!(
            UiAction::from_id("gui-switch-tab-9"),
            Some(UiAction::SwitchTab(8))
        );
        assert_eq!(UiAction::from_id("gui-switch-tab-10"), None);
        assert_eq!(UiAction::AttachSession("x".into()).id(), None);
        assert_eq!(UiAction::from_id("nope"), None);
        assert_eq!(UiAction::from_id("promote-pin"), Some(UiAction::PinFocused));
        assert_eq!(UiAction::PinFocused.tui_id(), Some("promote-pin"));
        assert_eq!(
            UiAction::from_id("gui-promote-pin-to-center"),
            Some(UiAction::PromotePin)
        );
        assert_eq!(UiAction::PromotePin.tui_id(), None);
    }

    #[test]
    fn summon_ids_round_trip() {
        for n in 1..=9 {
            let worktree_id = format!("summon-worktree-{n}");
            assert_eq!(
                UiAction::from_id(&worktree_id),
                Some(UiAction::SummonWorktree(n))
            );
            assert_eq!(
                UiAction::SummonWorktree(n).id().as_deref(),
                Some(worktree_id.as_str())
            );

            let project_id = format!("summon-project-{n}");
            assert_eq!(
                UiAction::from_id(&project_id),
                Some(UiAction::SummonProject(n))
            );
            assert_eq!(
                UiAction::SummonProject(n).id().as_deref(),
                Some(project_id.as_str())
            );

            let pin_id = format!("summon-pin-{n}");
            assert_eq!(UiAction::from_id(&pin_id), Some(UiAction::SummonPin(n)));
            assert_eq!(
                UiAction::SummonPin(n).id().as_deref(),
                Some(pin_id.as_str())
            );
        }
        assert_eq!(
            UiAction::from_id("summon-workspace-3"),
            Some(UiAction::SummonProject(3))
        );
        assert_eq!(UiAction::from_id("summon-worktree-0"), None);
        assert_eq!(UiAction::from_id("summon-worktree-10"), None);
        assert_eq!(UiAction::from_id("summon-project-x"), None);
        assert_eq!(UiAction::from_id("summon-pin-0"), None);
        assert_eq!(UiAction::from_id("summon-pin-10"), None);
        assert_eq!(UiAction::SummonWorktree(1).tui_id(), None);
        assert_eq!(super::tui::implemented().len(), 137);
    }

    #[test]
    fn tui_ids_are_the_unprefixed_ones() {
        assert_eq!(UiAction::OpenPalette.tui_id(), Some("palette"));
        assert_eq!(UiAction::ToggleKeyLock.tui_id(), Some("toggle-key-lock"));
        assert_eq!(UiAction::Refresh.tui_id(), None);
        assert_eq!(
            UiAction::from_id("setup-wizard"),
            Some(UiAction::SetupWizard)
        );
        assert_eq!(UiAction::SetupWizard.id().as_deref(), Some("setup-wizard"));
        assert_eq!(
            UiAction::from_id("gui-setup-wizard"),
            Some(UiAction::SetupWizard),
            "the legacy GUI id remains a read alias"
        );
    }

    #[test]
    fn copy_selection_keeps_its_legacy_gui_id_as_a_read_alias() {
        assert_eq!(
            UiAction::from_id("copy-selection"),
            Some(UiAction::CopySelection)
        );
        assert_eq!(
            UiAction::from_id("gui-copy-selection"),
            Some(UiAction::CopySelection)
        );
        assert_eq!(
            UiAction::CopySelection.id().as_deref(),
            Some("copy-selection")
        );
    }

    /// The TUI's `search-global` is cross-pane SCROLLBACK search; the GUI's
    /// file search is its own action and must not wear that id or label.
    #[test]
    fn file_search_and_pane_search_are_distinct_actions() {
        assert_eq!(
            UiAction::SearchFiles.id().as_deref(),
            Some("gui-search-files")
        );
        assert_eq!(UiAction::SearchFiles.tui_id(), None);
        assert_eq!(UiAction::SearchFiles.label(), "Search files in worktree…");
        assert!(!UiAction::SearchFiles.label().contains("panes"));
        assert_eq!(
            UiAction::from_id("search-global"),
            Some(UiAction::SearchGlobal)
        );
        assert_eq!(UiAction::SearchGlobal.tui_id(), Some("search-global"));
        assert!(super::tui::implemented().contains(&"search-global"));
        assert_eq!(
            UiAction::SearchGlobal.label(),
            "Search across all panes (worktree scope)"
        );
    }

    /// The eight actions the second parity lane added: their ids are the TUI's
    /// own and every one is implemented.
    #[test]
    fn the_second_parity_lane_actions_carry_the_tuis_ids() {
        for (id, action) in [
            ("sandbox-profile", UiAction::SandboxProfile),
            ("search-global", UiAction::SearchGlobal),
            ("enter-replay", UiAction::EnterReplay),
            ("export-cast", UiAction::ExportCast),
            ("files-drawer", UiAction::ToggleFilesDrawer),
            ("yazi", UiAction::OpenYazi),
            ("drawer-cycle", UiAction::CycleDrawer),
            ("drawer-pick", UiAction::PickDrawer),
        ] {
            assert_eq!(UiAction::from_id(id), Some(action.clone()), "{id}");
            assert_eq!(action.tui_id(), Some(id));
            assert!(super::tui::implemented().contains(&id), "{id}");
        }
        assert_eq!(
            UiAction::SandboxProfile.label(),
            "Isolation profile for this worktree…"
        );
        // Rows of the two lists carry no id: they are payloads, not bindings.
        assert_eq!(UiAction::SelectDrawer("files".into()).id(), None);
        let hit = UiAction::JumpToSearchHit {
            pane: 1,
            line: "x".into(),
            from_tail: 0,
        };
        assert_eq!(hit.id(), None);
    }

    #[test]
    fn every_action_has_a_label() {
        for (id, a) in id_table() {
            assert!(!a.label().is_empty(), "{id}");
        }
    }

    #[test]
    fn command_palette_search_terms_include_cli_aliases_for_ui_routes() {
        for (action, alias) in [
            (UiAction::OpenCi, "thegn ci"),
            (UiAction::OpenPr, "thegn pr"),
            (UiAction::ShowDiff, "thegn diff"),
            (UiAction::SetupWizard, "thegn setup"),
            (UiAction::SearchReplaceOpen, "thegn search"),
        ] {
            let terms = action.search_terms();
            assert!(terms.contains(alias), "{alias}");
            assert!(
                fuzzy(alias, &format!("{} {terms}", action.label())).is_some(),
                "{alias}"
            );
        }
    }

    #[test]
    fn fuzzy_prefers_word_starts_and_runs() {
        assert!(fuzzy("spr", "Split right").is_some());
        assert!(fuzzy("xyz", "Split right").is_none());
        assert!(
            fuzzy("sr", "Split right").unwrap()
                > fuzzy("sr", "sessions refresh list").unwrap() - 100
        );
        assert!(
            fuzzy("tog", "Toggle sidebar").unwrap() > fuzzy("tog", "Attach session tog-1").unwrap()
        );
        assert_eq!(fuzzy("", "anything"), Some(0));
    }
}
