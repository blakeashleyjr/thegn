//! The application state machine — platform-neutral and GPU-free.
//!
//! `App::update(event) -> effects` is the only way state changes. Events are
//! neutral (no winit types): window geometry, keys, pointer, wheel, network
//! results and "pane output arrived". Effects are what the shell must do:
//! network commands, quit, cursor shape, latency cycling. Every change also
//! records **damage** in the shared `thegn_ui_core::render_plan::Damage`
//! channels, with the narrowest channel that applies — pane output only ever
//! touches `Damage::panes` — and an urgency (input redraws now; output is
//! paced). The shell moves that damage into its `LoopCore` after each update.
//!
//! Safety rule for the owner's live work: a session the GUI did not open is
//! attached as an **observer** — no input, no resize — until the user
//! explicitly toggles the pane interactive.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use thegn_gfx::pacing::Instant;

use thegn_client::SessionInfo;
use thegn_gfx::Rect;
use thegn_proto::control_dto::WorktreeInfo;
use thegn_term::emulator::PaneEmulator;
use thegn_term::input::{Key, Mods, MouseButton, MouseEvent, MouseKind, TermModes, encode_mouse};
use thegn_ui_core::PaneId;
use thegn_ui_core::center::{CenterTree, Dir, Grow, Move};
use thegn_ui_core::render_plan::{Damage, Overlays};
use thegn_ui_core::session::{GroupId, TabId};

use self::reqs::ReqKind;
use crate::actions::{IN_BROWSER, UiAction, fuzzy, hints};
use crate::hit::{self, Hit, PaneButton};
use crate::layout::{self, Insets, Layout, LayoutInput, PaletteGeom, Splitter};
use crate::model::{RowKey, RowKind, SidebarOpts, SidebarRow, build_sidebar_with, session_label};
use crate::net::{ConnState, NetCmd, NetEvent, PaneStatus, PaneTerm, PanelData, ToolKind, Topic};
use crate::surfaces::stale::Stale;
use crate::theme::Theme;
use crate::ui::hit_map::SharedHitMap;
use crate::ui::list::VirtualList;

/// A pointer button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerButton {
    /// Primary.
    Left,
    /// Middle (closes tabs).
    Middle,
    /// Secondary.
    Right,
}

/// A key press, already mapped from the toolkit.
#[derive(Clone, Debug, PartialEq)]
pub struct KeyInput {
    /// The neutral key, when it has one.
    pub key: Option<Key>,
    /// The text the layout produced (shift/dead keys applied).
    pub text: Option<String>,
    /// Modifiers held.
    pub mods: Mods,
}

/// Everything that can happen to the app.
#[derive(Debug)]
pub enum UiEvent {
    /// The window's physical size.
    Resized {
        /// Width.
        width: u32,
        /// Height.
        height: u32,
    },
    /// The window edges the platform covers (system bars, soft keyboard).
    Insets(Insets),
    /// The window's scale factor.
    ScaleFactor(f32),
    /// The terminal cell size in physical px (from the font metrics).
    CellSize {
        /// Width.
        w: f32,
        /// Height.
        h: f32,
    },
    /// The installed fonts finished loading (or failed to): the families of
    /// the full catalog and the terminal family now in use. Answers
    /// [`Effect::LoadSystemFonts`].
    SystemFontsReady {
        /// Picker entries.
        families: Vec<String>,
        /// Current terminal family.
        selected: String,
    },
    /// Native startup is scanning installed fonts while exposing the bundled
    /// catalog immediately.
    SystemFontsLoading,
    /// Monospaced families exposed by the renderer and its active family.
    FontFamilies {
        /// Picker entries.
        families: Vec<String>,
        /// Current terminal family.
        selected: String,
    },
    /// Window focus.
    Focused(bool),
    /// Whether the shell is running on a touch-capable input device.
    TouchDevice(bool),
    /// A key press.
    Key(KeyInput),
    /// A held key's autorepeat. Handled as a press, except that it never
    /// answers a question a single press is for.
    KeyRepeat(KeyInput),
    /// Committed IME text.
    Ime(String),
    /// The IME's composition changed; empty `text` ends it. `cursor` is a
    /// byte range inside `text`.
    ImePreedit {
        /// The composing text.
        text: String,
        /// The IME's cursor inside it.
        cursor: Option<(usize, usize)>,
    },
    /// Pointer moved to physical `(x, y)`.
    PointerMoved {
        /// X.
        x: f32,
        /// Y.
        y: f32,
    },
    /// The pointer left the window.
    PointerLeft,
    /// A button changed.
    Button {
        /// Which.
        button: PointerButton,
        /// Pressed or released.
        pressed: bool,
    },
    /// A held touch at physical `(x, y)` began to drag. It presses the primary
    /// button there only over something a drag acts on: a pane or a divider.
    TouchDragStart {
        /// X.
        x: f32,
        /// Y.
        y: f32,
    },
    /// Wheel / touchpad scroll. Positive `dy` scrolls content up (wheel away
    /// from the user). `pixels`: a touchpad pixel delta, else lines.
    Wheel {
        /// Horizontal.
        dx: f32,
        /// Vertical.
        dy: f32,
        /// Pixel delta (true) or line delta.
        pixels: bool,
    },
    /// Wheel / touch scroll anchored at a physical window location.
    WheelAt {
        /// X coordinate used for hit testing.
        x: f32,
        /// Y coordinate used for hit testing.
        y: f32,
        /// Horizontal delta.
        dx: f32,
        /// Vertical delta.
        dy: f32,
        /// Pixel delta (true) or lines.
        pixels: bool,
    },
    /// A driver result.
    Net(NetEvent),
    /// Seat-local media snapshot returned by the native media worker (the
    /// browser build answers a media command with an error through it).
    MediaSnapshot(Result<Option<crate::surfaces::media::MediaSnapshot>, String>),
    /// The loop woke: collect pane output (dirty flags).
    PaneOutput {
        /// The loop's clock.
        now: Instant,
    },
    /// A deadline from [`App::next_deadline`] passed.
    Deadline {
        /// The loop's clock.
        now: Instant,
    },
    /// Clipboard text to paste into the focused pane.
    Paste(String),
    /// A one-line status message from the shell.
    Notice(String),
    /// A recorder lifecycle message must reach notifications during key sequences.
    RecorderNotice(String),
    /// The help pages the shell fetched (`Effect::LoadHelp`), or why it could
    /// not.
    HelpPages(Result<Vec<String>, String>),
    /// The selected pane cast dispatched for replay ([`Effect::LoadReplay`]),
    /// or why it could not be opened.
    ReplayLoaded {
        /// The request it answers ([`Effect::LoadReplay`]).
        token: u64,
        /// The recording, or why not.
        result: Result<Box<crate::surfaces::replay::Cast>, String>,
    },
    /// The window was hidden (occluded, minimised) or shown again.
    Visible(bool),
    /// A cast export's outcome ([`Effect::ExportCast`]): the message to show,
    /// or why it failed.
    CastExported(Result<String, String>),
    /// A frame was presented: advance animations.
    FramePresented,
    /// Run an action (palette, menus, tests).
    Action(UiAction),
}

/// Mouse cursor shapes the shell maps to the toolkit's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CursorKind {
    /// Arrow.
    #[default]
    Default,
    /// Hand (clickable).
    Pointer,
    /// I-beam (terminal).
    Text,
    /// Horizontal resize.
    ColResize,
    /// Vertical resize.
    RowResize,
}

/// What the shell must do after an update.
#[derive(Debug)]
pub enum Effect {
    /// Send to the network driver.
    Net(NetCmd),
    /// Exit the app.
    Quit,
    /// Open a separately initialized desktop client for a process profile.
    OpenProfile(String),
    /// Cycle the frame-latency mode (the pacer and surface live in the shell).
    CycleLatency,
    /// Toggle the desktop-local composed-view recorder.
    ToggleRecorder,
    /// Use this frame-latency mode (the settings; the pacer and surface live
    /// in the shell).
    SetLatency(thegn_gfx::LatencyMode),
    /// Option sends Meta (the settings; the chord gate lives in the shell).
    SetOptionAsMeta(bool),
    /// Save the client's settings: `gui.toml` on the desktop (edited in
    /// place), `localStorage` in the browser.
    PersistConfig {
        cfg: Box<crate::shell::ClientConfig>,
        edited: Option<crate::shell::ConfigSetting>,
    },
    PersistSetupProgress(Box<crate::shell::ClientConfig>),
    /// Change the mouse cursor.
    Cursor(CursorKind),
    /// Read the clipboard and answer with [`UiEvent::Paste`].
    ReadClipboard,
    /// The terminal font size changed (logical px): the shell re-sizes the
    /// view and reports the new [`UiEvent::CellSize`].
    SetFontPx(f32),
    /// The terminal monospace family changed: the shell refreshes metrics and
    /// reports the resulting cell size without replacing terminal contents.
    SetFontFamily(String),
    /// Load the installed fonts off the loop (the first frame uses the bundled
    /// ones) and answer with [`UiEvent::SystemFontsReady`].
    LoadSystemFonts,
    /// The user answered the pairing confirmation: `true` pairs with the
    /// origin it showed, `false` cancels. Sent exactly once per prompt.
    PairDecision(bool),
    /// A program asked to set the system clipboard (OSC 52) and the user has
    /// allowed that (`App::osc52_write`). The text is already bounded.
    WriteClipboard(String),
    /// Open this URL in the system browser. Only ever produced by
    /// `links::vet_url`'s verdict: `http` or `https`, free of control and
    /// direction-changing characters.
    OpenUrl(String),
    /// Fetch the help pages the browser bundle does not embed and answer with
    /// [`UiEvent::HelpPages`]. Only a browser build produces it.
    LoadHelp,
    /// Save the session (the shared model and this client's view of it) to the
    /// client's own storage: a file on the desktop, `localStorage` in the
    /// browser. The text is JSON; [`App::restore_when_ready`] reads it back.
    PersistSession(String),
    /// Run a seat-local media transport command (desktop builds only).
    Media(MediaCommand),
    /// Open the captured pane cast and answer with [`UiEvent::ReplayLoaded`]
    /// (desktop builds only).
    LoadReplay {
        /// Echoed in the answer; only the latest request's is applied.
        token: u64,
        /// The selected pane's retained output, captured at invocation.
        cast: Box<crate::surfaces::replay::Cast>,
    },
    /// Write a cast file beside the recordings after confirmation and answer
    /// with [`UiEvent::CastExported`]: the open replay's cast, else the selected
    /// pane captured when the action was invoked (desktop builds only).
    ExportCast(std::sync::Arc<crate::surfaces::replay::Cast>),
}

/// The first native media-control slice. Commands target this GUI seat, never
/// the connected daemon's machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaCommand {
    /// Toggle play/pause.
    PlayPause,
    /// Advance to the next track.
    Next,
    /// Return to the previous track.
    Previous,
    /// Toggle shuffle based on the current state.
    ShuffleToggle,
    /// Advance the repeat mode.
    LoopCycle,
    /// Raise volume by the default step.
    VolumeUp,
    /// Lower volume by the default step.
    VolumeDown,
    /// Seek forward by the default step for the loaded media kind.
    SeekForward,
    /// Seek backward by the default step for the loaded media kind.
    SeekBack,
    /// Advance to the next chapter.
    ChapterNext,
    /// Return to the previous chapter.
    ChapterPrev,
    /// Toggle fullscreen.
    Fullscreen,
    /// Request a player picker.
    ListPlayers,
    /// Request a playlist picker.
    ListPlaylists,
    /// Read the selected platform's current player and track.
    Refresh,
}

/// One pane: an attached (or attaching) session view.
#[derive(Debug)]
pub struct Pane {
    /// Id within the app.
    pub id: PaneId,
    /// The session, once known (`Open` resolves it asynchronously).
    pub session: Option<String>,
    /// Types and resizes (true) or observes (false).
    pub interactive: bool,
    /// The GUI opened this session itself.
    pub owned: bool,
    /// Its terminal.
    pub term: Arc<PaneTerm>,
    /// Attach state.
    pub status: PaneStatus,
    /// Owning worktree path.
    pub worktree: Option<String>,
    /// Display label.
    pub label: String,
    /// The PTY size last requested (interactive).
    pub sent: Option<(u16, u16)>,
    pointer: Option<(u16, u16)>,
    button: Option<MouseButton>,
    /// Lines scrolled back in the local view.
    pub scrolled: usize,
    /// Observers: scale the font down so the whole PTY grid fits the pane.
    pub fit_grid: bool,
    wheel_accum: f32,
    /// The title the program set (OSC 0/2); `None` until it sets one.
    pub title: Option<String>,
    /// The program rang the bell (or notified) while this pane was not the
    /// one in front: an attention marker, cleared when the pane is focused.
    pub attention: bool,
    /// The bell's visual flash lasts until this instant.
    pub bell_until: Option<Instant>,
    /// The link under the pointer (underlined, with a tooltip).
    pub hover_link: Option<links::LinkInfo>,
    /// Sub-row remainder of a smooth scroll, in rows (positive = content
    /// shifted down); the view moves the pane by it, a timer settles it.
    pub scroll_frac: f32,
    /// The cell size the view last drew this pane with.
    pub drawn_cell: selection::DrawnCell,
    /// Selection state (the selection itself is the emulator's).
    pub sel: selection::SelState,
    /// The program asked for a blinking cursor and it is showing.
    cursor_blinks: bool,
    /// Its session has been opened or attached (a pane the model holds but
    /// nothing shows yet is dormant).
    pub spawned: bool,
}

impl Pane {
    /// What headers and tabs call the pane: the title its program set, else
    /// its session label.
    pub fn display_title(&self) -> &str {
        self.title.as_deref().unwrap_or(&self.label)
    }
}

/// A tab as drawn: the session model's tab seen through this client's view
/// (see [`session_app`]). Read-only: [`App::project`] rebuilds it after every
/// change to the model or the view.
#[derive(Clone, Debug)]
pub struct Tab {
    /// The model's tab id; `None` for TUI mode's own tab, which is outside the
    /// shared model.
    pub id: Option<TabId>,
    /// The tree to lay out (a zoomed tab's is its focused pane alone).
    pub tree: CenterTree,
    /// This client's focused pane.
    pub focus: PaneId,
}

/// Where the installed-font catalog stands. The first frame uses the bundled
/// fonts; the scan starts when something needs the installed ones (the font
/// picker, or a saved family the bundled set does not have).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FontScan {
    /// Nothing asked for the installed fonts yet.
    Idle,
    /// The shell is scanning them.
    Requested,
    /// The catalog is complete.
    Done,
}

/// A pin holding this client's keyboard (see [`App::input_target_id`]). The
/// anchor is the tab and tab-leaf focus it was taken from: while either has
/// moved, the pin no longer has the keyboard.
#[derive(Clone, Copy, Debug)]
struct FocusedPin {
    pane: PaneId,
    tab: Option<TabId>,
    anchor: PaneId,
}

/// Where keys go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    /// The focused pane.
    Center,
    /// Sidebar navigation.
    Sidebar,
    /// The right panel's items.
    Panel,
}

/// One palette entry.
#[derive(Clone, Debug, PartialEq)]
pub struct PaletteItem {
    /// Label.
    pub label: String,
    /// Hidden task names and CLI aliases used only for fuzzy matching.
    pub search: String,
    /// Key hint.
    pub hint: Option<String>,
    /// What it runs.
    pub action: UiAction,
}

/// The open command palette.
#[derive(Clone, Debug, Default)]
pub struct PaletteState {
    /// The query.
    pub query: String,
    /// Every candidate (rebuilt on open).
    all: Vec<PaletteItem>,
    /// Matching entries, best first.
    pub items: Vec<PaletteItem>,
    /// Selected index into `items`.
    pub selected: usize,
    /// First visible index.
    pub top: usize,
    /// The query line's editor (caret, selection); `query` mirrors its text.
    pub input: crate::ui::text_input::TextInput,
    /// Set while the palette is the pane search (`search-global`): its scope.
    /// Typing then searches the panes' history instead of filtering commands.
    pub pane_search: Option<crate::surfaces::pane_search::Scope>,
    /// A line drawn beside the query (the pane search's scope and count).
    pub caption: Option<String>,
}

/// The right panel for one worktree.
#[derive(Clone, Debug, PartialEq)]
pub enum PanelState {
    /// Asked, no answer yet.
    Loading,
    /// The facts.
    Ready(PanelData),
}

#[derive(Clone, Debug)]
enum Drag {
    Sidebar,
    Panel,
    Split(Splitter),
    /// A button pressed inside this pane (forward drags/release to it).
    Pane(PaneId),
    /// A press the program must not see (a focus click, Shift bypass, or a
    /// program that is not reporting): swallowed with its drag and release.
    Local,
    /// A local selection in progress in this pane.
    Select(PaneId),
    /// The scrollbar's thumb, grabbed `grab` px below its top.
    Scrollbar {
        /// The pane.
        pane: PaneId,
        /// Where on the thumb it was grabbed.
        grab: f32,
    },
    /// A worktree row pressed, maybe about to be dragged to a new place
    /// (`sidebar_ops`).
    Reorder,
}

/// The application.
pub struct App {
    /// Colours.
    pub theme: Theme,
    /// Built-in demo data.
    pub demo: bool,
    /// A masthead banner (demo mode, pairing hints).
    pub banner: Option<String>,
    /// Connection state.
    pub conn: ConnState,
    /// `Hello.server`.
    pub server: Option<String>,
    /// Worktrees.
    pub worktrees: Vec<WorktreeInfo>,
    /// Sessions.
    pub sessions: Vec<SessionInfo>,
    /// Agent activity by session.
    pub activity: HashMap<String, String>,
    /// Collapsed repos.
    pub collapsed: HashSet<String>,
    /// Sidebar rows.
    pub rows: Vec<SidebarRow>,
    /// Cached sidebar row geometry, rebuilt only when rows or scale change.
    pub(crate) sidebar_geometry: VirtualList,
    /// Selected sidebar row.
    pub selected: Option<RowKey>,
    /// What the pointer is over.
    pub hover: Hit,
    /// What the primary button went down on and has not released (only
    /// things that draw a pressed state; see [`Hit::has_press_feedback`]).
    pub pressed: Hit,
    hit_map: SharedHitMap,
    tooltip: Option<TooltipState>,
    /// Sidebar width (logical) and visibility.
    pub sidebar_w: f32,
    /// Sidebar shown.
    pub sidebar_visible: bool,
    /// Right panel width (logical).
    pub panel_w: f32,
    /// Right panel shown.
    pub panel_visible: bool,
    /// Sidebar scroll (physical px), current and target.
    pub scroll: f32,
    scroll_target: f32,
    /// Tabs.
    pub tabs: Vec<Tab>,
    /// Active tab.
    pub active: usize,
    /// Panes by id (the model's ids; TUI mode's pane has a reserved one).
    pub panes: HashMap<PaneId, Pane>,
    /// The session model every tab, pane and group change goes through.
    session: session::SessionHost,
    /// What each chrome topic last said.
    store: view_store::ViewStore,
    /// View topics this pairing was refused permission to read.
    refused_topics: HashSet<Topic>,
    /// The moment the event being handled happened, handed in by whoever
    /// delivers events ([`App::update_at`]). Handlers read this instead of a
    /// clock, so the whole state machine is a pure function of its inputs.
    now: Instant,
    /// Wall-clock milliseconds since the epoch at the same moment (see
    /// [`App::wall_now_ms`]).
    wall_ms: u64,
    /// Mutations whose reply was lost and have not been settled (see
    /// [`outcome`]).
    unresolved: outcome::Unresolved,
    /// Topics the daemon's newest body of could not be decoded; the user was
    /// told once for each (see [`App::on_view_unreadable`]).
    told_unreadable: HashSet<Topic>,
    /// The countdown a rate-limited read last put in the status line, so the
    /// line is cleared when the wait ends and only then.
    throttle_notice: Option<String>,
    /// The rest of the help pages are being fetched (browser builds).
    help_fetching: bool,
    /// The worktree whose panel topic is followed.
    subscribed_panel: Option<String>,
    /// The worktree whose daemon keybind layer is currently applied.
    keymap_context: Option<String>,
    /// What a pane about to be created will be: `(interactive, owned)`.
    intents: HashMap<PaneId, session_app::Intent>,
    /// Sessions whose pin was removed while its Open reply was still in flight.
    /// Pane ids are model identities and are never reused within a session.
    pending_pin_kills: HashSet<PaneId>,
    /// The worktree group to return to from the terminals.
    region_return: Option<GroupId>,
    /// `import-layout` asked for the clipboard at this moment: the paste that
    /// answers (soon after) is a layout, not text for a pane.
    layout_import: Option<Instant>,
    /// A save of the session is due at this moment (coalesces a burst).
    persist_due: Option<Instant>,
    /// A save of the session is due now.
    persist_now: bool,
    /// The palette, when open.
    pub palette: Option<PaletteState>,
    /// Native profile choices supplied by the shell's filesystem/config adapter.
    /// The state machine itself never reads profile paths or process env.
    profile_actions: Vec<UiAction>,
    profile_current: String,
    /// A sidebar dialog (new worktree, close, folder, rename...), when open.
    pub dialog: Option<dialog::Dialog>,
    /// The row context menu, when open.
    pub menu: Option<menu::Menu>,
    /// The sidebar's own state: the daemon's detail, the filter, the request
    /// in flight, a drag in progress.
    pub sb: sidebar_ops::SidebarUi,
    /// The pairing confirmation, when a link named an origin the user has not
    /// chosen. While it is open it owns every key and click.
    pub pair: Option<pair::PairPrompt>,
    /// The daemon origin this client talks to (browser), always shown in the
    /// masthead so the user can see where their keystrokes go.
    pub origin: Option<String>,
    /// Keyboard focus.
    pub focus: Focus,
    /// Window size (physical) and scale.
    pub size: (f32, f32),
    /// Window edges the platform covers, physical px (zero on the desktop).
    pub insets: Insets,
    /// Scale factor.
    pub scale: f32,
    /// Terminal cell size (physical px).
    pub cell: (f32, f32),
    /// Panel facts by worktree.
    pub panel: HashMap<String, PanelState>,
    /// One-line status-bar notice.
    pub notice: Option<String>,
    /// The status bar shows the frame-time / upload readout (the palette's
    /// "Toggle performance readout", or `#stats` on the web).
    pub perf_hud: bool,
    /// Mirror typed input to the interactive panes of one tab (see
    /// `app::sync_panes`); always equal to `sync_scope.is_some()`.
    pub sync_panes: bool,
    /// Which of the panel's items the keyboard is on (an index into
    /// `panel_items`, clamped when read).
    pub(crate) panel_cursor: usize,
    /// The right panel's scroll offset and last painted extent.
    pub panel_scroll: panel_scroll::PanelScroll,
    /// The tab and panes sync was switched on for; it ends when either changes.
    pub(crate) sync_scope: Option<sync_panes::Scope>,
    /// Chrome motion: the palette fading in, the sidebar and panel sliding in.
    pub(crate) motion: motion::Motion,
    /// Window focused.
    pub window_focused: bool,
    /// Whether keys were going to a program at the last update (the masthead's
    /// command chip names a chord that depends on it).
    last_typing: bool,
    drag: Option<Drag>,
    pointer: (f32, f32),
    cursor: CursorKind,
    mods: Mods,
    input: input::InputState,
    damage: Damage,
    urgent: bool,
    /// A session to attach once the roster arrives (`--session`).
    pending_attach: Option<(String, bool)>,
    /// A saved layout waits for the roster; `pending_attach` waits for it.
    awaiting_restore: bool,
    /// A worktree picked in the sidebar; the panel shows it until the pane
    /// focus moves.
    explicit_wt: Option<String>,
    /// The wall clock for "as of" ages, when a test or scene has pinned it.
    fixed_wall_ms: Option<u64>,
    /// The calendar's minute-aligned redraw, present only while it is open.
    calendar_due: Option<Instant>,
    /// Deferred month unsubscribe consumed by the next update.
    calendar_unsubscribe: Option<Topic>,
    /// The display zone of the last calendar body received, so a calendar
    /// opened later starts on today in that zone.
    calendar_zone: Option<crate::surfaces::calendar::Zone>,
    /// A read-only overlay topic released when its overlay closes.
    overlay_unsubscribe: Option<Topic>,
    /// The focused pane while keys go to the center (focus-move detection).
    last_center_focus: Option<PaneId>,
    /// The pin holding this client's keyboard, if any (see [`App::input_target_id`]).
    focused_pin: Option<FocusedPin>,
    /// The worktree the panel last asked about.
    panel_shown: Option<String>,
    /// Git refresh deadlines per worktree (debounced after output).
    git_due: HashMap<String, Instant>,
    git_last: HashMap<String, Instant>,
    /// Terminal font size (logical px).
    pub mono_px: f32,
    /// Monospaced families available to the native font picker.
    pub font_families: Vec<String>,
    /// Active terminal family.
    pub mono_family: String,
    /// Where the installed-font catalog stands (see [`FontScan`]).
    font_scan: FontScan,
    /// The font picker is open on the bundled list while the scan runs.
    font_picker_waiting: bool,
    /// Let a program set the system clipboard (OSC 52). Off by default:
    /// terminal output is attacker-influenced.
    pub osc52_write: bool,
    /// The pane the app last told about focus (DECSET 1004).
    focus_reported: Option<PaneId>,
    /// What the daemon's greeting advertised.
    pub daemon_features: crate::net::DaemonFeatures,
    /// Whether the daemon advertised `launch.v1`.
    pub launch_v1: bool,
    /// Monotonic generation shared across launch picker openings.
    launch_generation: u64,
    /// TUI mode: thegn's own TUI, full-window (see [`tui_mode`]).
    tui: tui_mode::TuiMode,
    /// The pane search overlay.
    search: Option<search::SearchState>,
    /// This client's view of the worktree drawer (see [`drawer_ops`]).
    pub drawer: drawer_ops::DrawerRt,
    /// The pane search's cached text and its one debounce deadline.
    psearch: pane_search_ops::PaneSearchRt,
    /// The isolation-profile read the open picker waits for: request, worktree
    /// path, branch.
    sandbox_pick: Option<(u64, String, String)>,
    /// The replay load now wanted (see [`replay_ops`]); an answer for any
    /// other is dropped.
    replay_token: u64,
    /// The window is on screen (not occluded or minimised). A playing replay
    /// arms no deadline while it is not.
    window_visible: bool,
    /// Scratch grid copy for link detection.
    link_scratch: thegn_term::rich::RichSnapshot,
    /// Which pane and publication `link_scratch` is a copy of.
    link_seen: Option<(PaneId, u64)>,
    /// A link awaiting its confirming second Ctrl+click.
    link_pending: Option<(String, Instant)>,
    /// The next autoscroll step of a drag past the pane's edge.
    autoscroll_due: Option<Instant>,
    /// When a smooth scroll's sub-row remainder settles.
    settle_due: Option<Instant>,
    /// Copy a selection when the button is released (client pref).
    pub copy_on_select: bool,
    /// Honour a program's request for a blinking cursor (client pref).
    pub cursor_blink: bool,
    /// The blink phase: `false` hides a blinking cursor.
    pub blink_on: bool,
    blink_due: Option<Instant>,
    /// Help, settings, the key-binding viewer, toasts, the inbox and the
    /// status-bar widgets' bodies (see [`crate::surfaces`]).
    pub surfaces: crate::surfaces::Surfaces,
    /// This run was started with an explicit theme (`--theme`, or the page's
    /// `theme` parameter), which outranks the daemon's.
    pub theme_pinned: bool,
    /// The daemon's theme, before the high-contrast derivation.
    daemon_theme: Option<Theme>,
    /// The shell detected a touch-capable input device (web only).
    pub touch_device: bool,
    /// Whether Ctrl is latched by the touch accessory row.
    pub touch_control: bool,
    /// The chrome hidden as of the last event: [`layout::shed_chrome`] shows
    /// it again only past a gap.
    chrome_shed: layout::ChromeShed,
}

/// How long the pointer rests on an icon button before its tooltip shows.
pub const TOOLTIP_DELAY: Duration =
    Duration::from_millis(crate::ui::tokens::motion::TOOLTIP_DELAY_MS as u64);

/// A tooltip waiting to show (or showing).
#[derive(Clone, Copy, Debug)]
struct TooltipState {
    hit: Hit,
    due: Instant,
    shown: bool,
}

/// How long after `import-layout` asked for the clipboard a paste still counts
/// as its answer (a clipboard read that takes longer is abandoned).
const LAYOUT_IMPORT_WINDOW: Duration = Duration::from_secs(3);

/// A pane must be quiet this long before its worktree's git status refreshes.
pub const GIT_QUIET: Duration = Duration::from_millis(400);
/// At most one git refresh per worktree per this interval.
pub const GIT_MIN_GAP: Duration = Duration::from_secs(2);
/// Default terminal font size (logical px) and its zoom bounds.
pub const MONO_PX_DEFAULT: f32 = 14.0;
const MONO_PX_RANGE: (f32, f32) = (7.0, 36.0);

/// Lines a wheel notch scrolls (sidebar rows / terminal lines).
const WHEEL_LINES: f32 = 3.0;

/// The band the touch key row takes above the status bar (logical px).
const KEY_ROW_BAND_H: f32 =
    crate::ui::tokens::size::TOUCH_ROW_H + 2.0 * crate::ui::tokens::space::SM;

impl App {
    /// Inject the native profile picker model assembled by the shell adapter.
    pub fn set_profile_actions(&mut self, current: String, actions: Vec<UiAction>) {
        self.profile_current = current;
        self.profile_actions = actions;
    }

    /// A fresh app. `now` and `wall_ms` are the moment it starts; every later
    /// event brings its own ([`App::update_at`]).
    pub fn new_at(theme: Theme, demo: bool, now: Instant, wall_ms: u64) -> Self {
        Self {
            theme,
            demo,
            banner: None,
            conn: ConnState::Connecting,
            server: None,
            worktrees: Vec::new(),
            sessions: Vec::new(),
            activity: HashMap::new(),
            collapsed: HashSet::new(),
            rows: Vec::new(),
            sidebar_geometry: VirtualList::new(),
            selected: None,
            hover: Hit::None,
            pressed: Hit::None,
            hit_map: SharedHitMap::new(),
            tooltip: None,
            sidebar_w: layout::SIDEBAR_DEFAULT,
            sidebar_visible: true,
            panel_w: layout::PANEL_DEFAULT,
            panel_visible: true,
            scroll: 0.0,
            scroll_target: 0.0,
            tabs: Vec::new(),
            active: 0,
            panes: HashMap::new(),
            session: session::SessionHost::local(),
            store: view_store::ViewStore::new(),
            refused_topics: HashSet::new(),
            now,
            wall_ms,
            unresolved: outcome::Unresolved::default(),
            told_unreadable: HashSet::new(),
            throttle_notice: None,
            help_fetching: false,
            subscribed_panel: None,
            keymap_context: None,
            intents: HashMap::new(),
            pending_pin_kills: HashSet::new(),
            region_return: None,
            layout_import: None,
            persist_due: None,
            persist_now: false,
            palette: None,
            profile_actions: Vec::new(),
            profile_current: "default".into(),
            dialog: None,
            menu: None,
            sb: sidebar_ops::SidebarUi::default(),
            pair: None,
            origin: None,
            focus: Focus::Sidebar,
            size: (1280.0, 800.0),
            insets: Insets::default(),
            scale: 1.0,
            cell: (8.0, 17.0),
            panel: HashMap::new(),
            notice: None,
            perf_hud: false,
            sync_panes: false,
            panel_cursor: 0,
            panel_scroll: panel_scroll::PanelScroll::default(),
            sync_scope: None,
            motion: motion::Motion::new(false, now),
            window_focused: true,
            last_typing: false,
            drag: None,
            pointer: (-1.0, -1.0),
            cursor: CursorKind::Default,
            mods: Mods::NONE,
            input: input::InputState::default(),
            damage: Damage {
                full: true,
                ..Damage::default()
            },
            urgent: true,
            pending_attach: None,
            awaiting_restore: false,
            explicit_wt: None,
            fixed_wall_ms: None,
            calendar_due: None,
            calendar_unsubscribe: None,
            calendar_zone: None,
            overlay_unsubscribe: None,
            last_center_focus: None,
            focused_pin: None,
            panel_shown: None,
            git_due: HashMap::new(),
            git_last: HashMap::new(),
            mono_px: MONO_PX_DEFAULT,
            font_families: Vec::new(),
            font_scan: FontScan::Idle,
            font_picker_waiting: false,
            mono_family: "DejaVu Sans Mono".into(),
            osc52_write: false,
            focus_reported: None,
            daemon_features: crate::net::DaemonFeatures::default(),
            launch_v1: false,
            launch_generation: 0,
            tui: tui_mode::TuiMode::default(),
            search: None,
            drawer: drawer_ops::DrawerRt::default(),
            psearch: pane_search_ops::PaneSearchRt::default(),
            sandbox_pick: None,
            replay_token: 0,
            window_visible: true,
            link_scratch: thegn_term::rich::RichSnapshot::default(),
            link_seen: None,
            link_pending: None,
            autoscroll_due: None,
            settle_due: None,
            copy_on_select: false,
            cursor_blink: true,
            blink_on: true,
            blink_due: None,
            surfaces: crate::surfaces::Surfaces::default(),
            theme_pinned: false,
            daemon_theme: None,
            touch_device: false,
            touch_control: false,
            chrome_shed: layout::ChromeShed::default(),
        }
    }

    /// Attach `session` as soon as the roster lists it.
    pub fn queue_attach(&mut self, session: String, interactive: bool) {
        self.pending_attach = Some((session, interactive));
    }

    /// Take the accumulated damage and whether any of it is input-urgent.
    pub fn take_damage(&mut self) -> (Damage, bool) {
        let urgent = std::mem::take(&mut self.urgent);
        (std::mem::take(&mut self.damage), urgent)
    }

    /// Live overlays (the palette is a boxed layer: any frame under it is
    /// `Full`, per the render-plan contract).
    pub fn overlays(&self) -> Overlays {
        Overlays {
            layers: self.palette.is_some()
                || self.pair.is_some()
                || self.overlay_open()
                || self.surfaces.overlay.is_some()
                || !self.surfaces.toasts.is_empty(),
            ..Overlays::default()
        }
    }

    /// The active tab.
    pub fn tab(&self) -> Option<&Tab> {
        self.tabs.get(self.active)
    }

    /// The shared pin-strip projection and this client's selected pane.
    pub fn session_pin_strip(&self) -> &pin_strip::PinStripState {
        self.session.pin_strip()
    }

    /// The focused pane of the active tab.
    pub fn focused(&self) -> Option<&Pane> {
        self.input_target_id().and_then(|id| self.panes.get(&id))
    }

    /// The pane that receives typing, paste, search, scroll and selection: a
    /// focused pin while the strip shows it, else the active tab's focused
    /// pane. The shared model's `focused` stays a tab leaf (a pin leaves its
    /// tab's tree), so which pin has *this client's* keyboard lives here.
    /// Every input path asks this one accessor.
    pub fn input_target_id(&self) -> Option<PaneId> {
        if self.drawer.focused && self.drawer_docked() {
            return self.drawer.pane;
        }
        self.focused_pin_id()
            .or_else(|| self.tab().map(|t| t.focus))
    }

    /// The focused pin, while it is a pin, the strip shows it, and neither
    /// the tab nor the pane the keyboard was last on has moved since.
    fn focused_pin_id(&self) -> Option<PaneId> {
        let fp = self.focused_pin.as_ref()?;
        let tab = self.tab()?;
        (tab.id == fp.tab
            && tab.focus == fp.anchor
            && self.session.model().pin_strip_visible
            && self.session.pin_strip().panes.contains(&fp.pane))
        .then_some(fp.pane)
    }

    /// Give the keyboard to pin `pane`, remembering the tab leaf focus it
    /// was taken from so any later move of the tab's own focus ends it.
    pub(super) fn set_focused_pin(&mut self, pane: PaneId) {
        self.focused_pin = self.tab().map(|t| FocusedPin {
            pane,
            tab: t.id,
            anchor: t.focus,
        });
    }

    /// The keyboard is on a tab pane (or nowhere): no pin has it.
    pub(super) fn clear_focused_pin(&mut self) {
        self.focused_pin = None;
    }

    /// Whether to show the web touch keyboard accessory row.
    pub fn touch_accessory_visible(&self) -> bool {
        self.touch_device
            && self.focus == Focus::Center
            && self.focused().is_some_and(|pane| pane.interactive)
            && self.palette.is_none()
            && self.overlay().is_none()
            && self.dialog.is_none()
            && self.menu.is_none()
            && self.pair.is_none()
    }

    /// The height the platform leaves free, logical px.
    fn usable_logical_h(&self) -> f32 {
        self.logical_h_within(self.insets)
    }

    fn logical_h_within(&self, insets: Insets) -> f32 {
        layout::safe_area(self.size, insets).h / self.scale.max(0.25)
    }

    /// What the layout depends on, for the current state.
    fn layout_input(&self) -> LayoutInput {
        // A fullscreen-zoomed pane takes the window: the side zones step away.
        let wide = self.session.zoom() != Grow::Fullscreen;
        LayoutInput {
            size: self.size,
            scale: self.scale,
            sidebar: (self.sidebar_visible && wide).then_some(self.sidebar_w),
            panel: (self.panel_visible && wide).then_some(self.panel_w),
            tabs: self.tabs.len(),
            bottom_band: if self.touch_accessory_visible() {
                KEY_ROW_BAND_H
            } else {
                0.0
            },
            insets: self.insets,
            shed: layout::ChromeShed::default(),
        }
    }

    /// The layout for the current state.
    pub fn layout(&self) -> Layout {
        self.layout_for(self.focus)
    }

    /// The layout as it would be with the keyboard on `focus`. Only a narrow
    /// window cares: it shows the one zone focus is in.
    ///
    /// When the soft keyboard leaves the focused pane less than one terminal
    /// row, the chrome and the other panes give way to it until the keyboard
    /// closes.
    pub(crate) fn layout_for(&self, focus: Focus) -> Layout {
        let l = self.layout_within(focus, self.insets);
        if focus != Focus::Center || self.insets.bottom <= 0.0 || !self.touch_accessory_visible() {
            return l;
        }
        let Some(id) = self.input_target_id() else {
            return l;
        };
        let row = self.cell.1.max(1.0);
        let shows_a_row = |l: &Layout| {
            l.all_panes()
                .find(|p| p.id == id)
                .map(|p| p.content.h >= row)
        };
        if shows_a_row(&l) != Some(false) {
            return l;
        }
        // A pane too short even with nothing at the bottom was made so by the
        // user's splits, not by the keyboard.
        let uncovered = Insets {
            bottom: 0.0,
            ..self.insets
        };
        if shows_a_row(&self.layout_within(focus, uncovered)) != Some(true) {
            return l;
        }
        tui_mode::above_key_row(l, id, KEY_ROW_BAND_H, row)
    }

    /// The zones and panes in the window `insets` leave, however little room
    /// that gives each.
    fn layout_within(&self, focus: Focus, insets: Insets) -> Layout {
        let selected = match focus {
            Focus::Sidebar => layout::NarrowZone::Sidebar,
            Focus::Center => layout::NarrowZone::Center,
            Focus::Panel => layout::NarrowZone::Panel,
        };
        let pins = self.session.pin_strip();
        let mut center_tree = self.tab().map(|t| t.tree.clone());
        let all_pinned = center_tree.as_ref().is_some_and(|tree| {
            let leaves = tree.pane_ids();
            !leaves.is_empty() && leaves.iter().all(|pane| pins.panes.contains(pane))
        });
        if all_pinned {
            center_tree = None;
        } else if let Some(tree) = &mut center_tree {
            for pane in &pins.panes {
                tree.remove(*pane);
            }
        }
        // The drawer docks in the band above the status bar: reserved in the
        // input (so the columns end above it), then carved out of the band.
        // A one-zone narrow window shows it with the panes only.
        let mut input = LayoutInput {
            insets,
            ..self.layout_input()
        };
        let usable_h = self.logical_h_within(insets);
        let drawer_h = layout::drawer_logical_h(usable_h);
        let drawer = self.drawer_shown()
            && layout::drawer_fits(usable_h)
            && (!layout::is_narrow(&input) || selected == layout::NarrowZone::Center);
        if drawer {
            input.bottom_band += drawer_h;
        }
        if focus == Focus::Center
            && let Some(tree) = &center_tree
        {
            input.shed = self.chrome_to_shed(&input, tree, drawer);
        }
        let mut l = layout::compute_adaptive_with_pins(
            &input,
            center_tree.as_ref(),
            selected,
            &pins.panes,
            self.session.model().pin_strip_visible,
            self.session.model().pin_strip_ratio,
        );
        if drawer && let Some(id) = self.drawer.pane {
            l.dock_drawer(id, drawer_h);
        }
        self.tui_layout(l)
    }

    /// The chrome a touch device hides to show enough rows of `tree`, the
    /// center's panes (see [`layout::shed_chrome`]).
    fn chrome_to_shed(
        &self,
        input: &LayoutInput,
        tree: &CenterTree,
        drawer: bool,
    ) -> layout::ChromeShed {
        if !self.touch_device {
            return layout::ChromeShed::default();
        }
        // An observer pane has no key row, so the masthead stays to open the
        // palette, and the pane header to make the pane interactive.
        let key_row = self.focused().is_some_and(|pane| pane.interactive);
        let pins = self.session.pin_strip();
        let model = self.session.model();
        let pin_strip =
            (!pins.panes.is_empty() && model.pin_strip_visible).then_some(model.pin_strip_ratio);
        // The key row leaves while the palette or a dialog is open. Count it
        // all the same, so that opening one does not bring chrome back.
        let mut input = *input;
        if key_row && !self.touch_accessory_visible() {
            input.bottom_band += KEY_ROW_BAND_H;
        }
        layout::shed_chrome(
            &input,
            &layout::ShedRequest {
                row: self.cell.1,
                current: self.chrome_shed,
                pane_header: key_row
                    && !drawer
                    && pin_strip.is_none()
                    && tree.pane_ids().len() == 1,
                masthead: key_row,
                pin_strip,
            },
        )
    }

    /// Whether the window is too narrow for every configured zone, so one
    /// zone is shown at a time (the one the keyboard is in).
    pub fn is_narrow(&self) -> bool {
        layout::is_narrow(&self.layout_input())
    }

    /// [`Self::is_narrow`], counting `zone` as configured even while hidden:
    /// showing a hidden zone in a window that cannot hold it beside the panes
    /// is the same narrow case, and the toggle must bring that zone up at once
    /// rather than flip a preference whose effect is not on screen.
    pub(crate) fn is_narrow_with(&self, zone: Focus) -> bool {
        let mut input = self.layout_input();
        if self.session.zoom() != Grow::Fullscreen {
            match zone {
                Focus::Sidebar => input.sidebar = input.sidebar.or(Some(self.sidebar_w)),
                Focus::Panel => input.panel = input.panel.or(Some(self.panel_w)),
                Focus::Center => {}
            }
        }
        layout::is_narrow(&input)
    }

    /// Whether the sidebar is on screen now (visible, and given room).
    pub fn sidebar_shown(&self) -> bool {
        self.layout().sidebar.is_some()
    }

    /// Whether the right panel is on screen now (visible, and given room).
    pub fn panel_shown(&self) -> bool {
        self.layout().panel.is_some()
    }

    /// The palette's geometry, when open.
    pub fn palette_geom(&self) -> Option<PaletteGeom> {
        self.palette.as_ref().map(|p| {
            layout::palette(
                self.layout().window,
                self.scale,
                p.items.len().saturating_sub(p.top),
            )
        })
    }

    /// The worktree the right panel shows: the selected row's, else the
    /// focused pane's.
    /// A sidebar pick wins until the pane focus moves; then the focused
    /// pane's worktree; then the selected row's.
    pub fn panel_worktree(&self) -> Option<String> {
        self.explicit_wt
            .clone()
            .or_else(|| self.focused().and_then(|p| p.worktree.clone()))
            .or_else(|| self.selected.as_ref().and_then(|k| self.worktree_of(k)))
    }

    /// Staleness of one worktree panel section. Missing metadata remains
    /// unknown for older daemons.
    pub fn panel_section_stale(
        &self,
        worktree: &str,
        section: crate::net::PanelSection,
    ) -> Option<(Option<bool>, Option<u64>)> {
        let topic = Topic::Panel {
            worktree: worktree.to_owned(),
            section,
        };
        self.store
            .version(&topic)
            .map(|_| (self.store.stale(&topic), self.store.stale_since_ms(&topic)))
    }

    /// Whether `worktree`'s review conversation is stale, and since when.
    pub fn review_stale(&self, worktree: &str) -> Option<Stale> {
        match self.panel_section_stale(worktree, crate::net::PanelSection::Review) {
            Some((Some(true), since_ms)) => Some(Stale { since_ms }),
            _ => None,
        }
    }

    /// Wall-clock milliseconds since the epoch: the reference for "as of" ages.
    /// As of the last event; nothing ticks it (see [`crate::surfaces::stale`]).
    pub fn wall_now_ms(&self) -> u64 {
        self.fixed_wall_ms.unwrap_or(self.wall_ms)
    }

    /// Pin (or release) the wall clock, so a test or a golden scene shows a
    /// fixed "as of" age.
    pub fn set_fixed_wall_ms(&mut self, now_ms: Option<u64>) {
        self.fixed_wall_ms = now_ms;
        self.input_chrome();
    }

    /// Whether any part of `worktree`'s panel is stale, and since when (the
    /// earliest stamp). `None` when every part held is live, or none is held.
    pub fn panel_stale(&self, worktree: &str) -> Option<Stale> {
        let mut found: Option<Stale> = None;
        for section in [
            crate::net::PanelSection::Whole,
            crate::net::PanelSection::Git,
            crate::net::PanelSection::Pr,
            crate::net::PanelSection::Ci,
            crate::net::PanelSection::Review,
        ] {
            if let Some((Some(true), since_ms)) = self.panel_section_stale(worktree, section) {
                found = Some(Stale {
                    since_ms: match found {
                        Some(f) => f.since_ms.min(since_ms),
                        None => since_ms,
                    },
                });
            }
        }
        found
    }

    /// Whether `worktree`'s git data (the part commits, pulls and pushes act
    /// on) is stale, and since when. A daemon that sends the whole panel in
    /// one body is held to the same rule.
    pub fn git_stale(&self, worktree: &str) -> Option<Stale> {
        [
            crate::net::PanelSection::Git,
            crate::net::PanelSection::Whole,
        ]
        .into_iter()
        .find_map(
            |section| match self.panel_section_stale(worktree, section) {
                Some((Some(true), since_ms)) => Some(Stale { since_ms }),
                _ => None,
            },
        )
    }

    /// The staged paths of `worktree` as its panel last reported them; `None`
    /// when that is not known (no panel yet, or its git part failed).
    pub fn staged_for(&self, worktree: &str) -> Option<Vec<String>> {
        git_ops::staged_paths(&self.panel, worktree)
    }

    /// Whether the sidebar's detail is stale, and since when.
    pub fn sidebar_stale(&self) -> Option<Stale> {
        (self.store.stale(&Topic::Sidebar) == Some(true)).then(|| Stale {
            since_ms: self.store.stale_since_ms(&Topic::Sidebar),
        })
    }

    fn worktree_of(&self, k: &RowKey) -> Option<String> {
        match k {
            RowKey::Worktree(p) => Some(p.clone()),
            RowKey::Session(id) => self.rows.iter().find_map(|r| match &r.kind {
                RowKind::Session {
                    id: i, worktree, ..
                } if i == id => worktree.clone(),
                _ => None,
            }),
            _ => None,
        }
    }

    /// The earliest pending deadline (a debounced git refresh), if any. While
    /// nothing is pending this is `None`: no timer exists when idle.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.git_due
            .values()
            .copied()
            .chain(self.input_deadline())
            .chain(self.tooltip_deadline())
            .chain(self.bell_deadline())
            .chain(self.autoscroll_deadline())
            .chain(self.settle_deadline())
            .chain(self.blink_deadline())
            .chain(self.tui_deadline())
            .chain(self.persist_deadline())
            .chain(self.surfaces_deadline())
            .chain(self.replay_deadline())
            .chain(self.pane_search_deadline())
            .chain(self.calendar_due)
            .chain(self.outcome_deadline())
            .chain(match &self.surfaces.overlay {
                Some(crate::surfaces::Overlay::Pipeline(s)) => s.next_tick,
                _ => None,
            })
            .chain(self.motion.deadline())
            .min()
    }

    fn fire_deadlines(&mut self, now: Instant, fx: &mut Vec<Effect>) {
        self.expire_input(now);
        self.fire_tooltip(now);
        self.expire_bells(now);
        self.autoscroll_tick(now);
        self.settle_scroll(now);
        self.fire_blink(now);
        self.tui_fire(now, fx);
        self.flush_persist(now, fx);
        self.fire_surfaces(now);
        self.fire_replay(now);
        self.fire_pane_search(now);
        self.fire_outcomes(now, fx);
        if matches!(&self.surfaces.overlay, Some(crate::surfaces::Overlay::Pipeline(state))
            if state.next_tick.is_some_and(|due| due <= now))
        {
            self.damage.chrome = true;
            self.pipeline_arm();
        }
        if self.calendar_due.is_some_and(|due| due <= now)
            && matches!(
                self.surfaces.overlay,
                Some(crate::surfaces::Overlay::Calendar(_))
            )
        {
            self.damage.chrome = true;
            self.calendar_due = Some(now + self.calendar_wait());
        }
        if self.motion.advance(now) {
            // An animation frame (including the one that lands it): the zones
            // re-place themselves; nothing else is rebuilt.
            self.damage.chrome = true;
        }
        let due: Vec<String> = self
            .git_due
            .iter()
            .filter(|(_, t)| **t <= now)
            .map(|(w, _)| w.clone())
            .collect();
        for w in due {
            let earliest = self.git_last.get(&w).map(|t| *t + GIT_MIN_GAP);
            match earliest {
                Some(e) if now < e => {
                    self.git_due.insert(w, e);
                }
                _ => {
                    self.git_due.remove(&w);
                    self.git_last.insert(w.clone(), now);
                    if self.panel_visible && self.panel_worktree().as_deref() == Some(w.as_str()) {
                        // The poll path's refresh: asking again for a topic
                        // already followed is a fresh body of it.
                        fx.push(Effect::Net(NetCmd::Subscribe(Topic::panel(w))));
                    }
                }
            }
        }
    }

    /// The pane focus moved into the center: forget the sidebar pick and
    /// highlight the focused pane's worktree.
    fn on_focus_moved(&mut self) {
        if self.panel_worktree() != self.focused().and_then(|pane| pane.worktree.clone()) {
            self.surfaces.reqs.retire(ReqKind::Placement);
        }
        self.explicit_wt = None;
        let Some(p) = self.focused() else { return };
        let key = p
            .worktree
            .clone()
            .map(RowKey::Worktree)
            .or_else(|| p.session.clone().map(RowKey::Session));
        if let Some(k) = key
            && self.selected.as_ref() != Some(&k)
            && self.rows.iter().any(|r| r.key == k)
        {
            self.selected = Some(k);
            self.ensure_selected_visible();
            self.damage.sidebar = true;
        }
    }

    /// Follow the panel topic of the worktree the panel shows (and only while
    /// it is shown): a daemon does no work for a topic nobody holds.
    fn sync_panel(&mut self, fx: &mut Vec<Effect>) {
        let w = self.panel_worktree();
        if w != self.panel_shown {
            self.panel_shown = w;
            self.damage.chrome = true;
        }
        // TUI mode hides the panel without closing it: keep following what it
        // showed, so entering and leaving costs the daemon nothing.
        if self.tui_active() {
            return;
        }
        let want = if self.panel_visible {
            self.panel_shown.clone()
        } else {
            None
        };
        if want == self.subscribed_panel {
            return;
        }
        if let Some(old) = self.subscribed_panel.take() {
            fx.push(Effect::Net(NetCmd::Unsubscribe(Topic::panel(old.clone()))));
            if self.daemon_features.review_v1 {
                fx.push(Effect::Net(NetCmd::Unsubscribe(Topic::Panel {
                    worktree: old,
                    section: crate::net::PanelSection::Review,
                })));
            }
        }
        if let Some(w) = want {
            // Keep the old facts on screen until the topic's first body.
            self.panel.entry(w.clone()).or_insert(PanelState::Loading);
            fx.push(Effect::Net(NetCmd::Subscribe(Topic::panel(w.clone()))));
            if self.daemon_features.review_v1 {
                fx.push(Effect::Net(NetCmd::Subscribe(Topic::Panel {
                    worktree: w.clone(),
                    section: crate::net::PanelSection::Review,
                })));
            }
            self.subscribed_panel = Some(w);
        }
    }

    fn paste(&mut self, text: &str, fx: &mut Vec<Effect>) {
        if let Some(asked) = self.layout_import.take()
            && asked.elapsed() <= LAYOUT_IMPORT_WINDOW
        {
            self.import_layout(text, fx);
            return;
        }
        if self.surface_paste(text) {
            return;
        }
        if self.overlay_paste(text, fx) {
            return;
        }
        if self.palette.is_some() {
            self.palette_edit(crate::ui::text_input::Edit::Paste(text.to_string()), fx);
            return;
        }
        if self.search.is_some() {
            self.search_insert(text, true);
            return;
        }
        // A narrow window can keep the tab's focused pane while the sidebar or
        // the details replace it on screen. A paste is explicit input, so it
        // goes to a pane only when that pane is on screen with the keyboard.
        if !self.focused_pane_on_screen() {
            return;
        }
        let Some(p) = self.focused() else { return };
        if !p.interactive {
            self.notice = Some("paste: the focused pane is an observer".into());
            self.damage.statusbar = true;
            return;
        }
        self.send_paste_to_focused(text, fx);
    }

    fn set_mono_px(&mut self, px: f32, fx: &mut Vec<Effect>) {
        let px = px.clamp(MONO_PX_RANGE.0, MONO_PX_RANGE.1);
        if px != self.mono_px {
            self.mono_px = px;
            self.notice = Some(format!("font {px:.0}px"));
            fx.push(Effect::SetFontPx(px));
            self.geometry();
        }
    }

    /// Take the renderer's picker list and the family it is using.
    fn apply_font_families(&mut self, families: Vec<String>, selected: String) -> bool {
        self.font_families = families;
        let unavailable = self
            .surfaces
            .prefs
            .font_family
            .as_deref()
            .filter(|saved| *saved != selected.as_str())
            .map(str::to_owned);
        self.mono_family = selected;
        let notice = if self.font_scan != FontScan::Requested {
            unavailable.map(|saved| {
                format!(
                    "saved monospace font is unavailable: {saved}; using {}",
                    self.mono_family
                )
            })
        } else {
            None
        };
        if let Some(notice) = notice {
            self.notice = Some(notice);
            self.damage.statusbar = true;
            true
        } else {
            false
        }
    }

    /// The font palette entries: the active family first, then the rest.
    fn font_picker_actions(&self) -> Vec<UiAction> {
        let mut fonts = self.font_families.clone();
        fonts.sort_by_key(|name| name.to_lowercase());
        let mut actions = vec![UiAction::SelectFont(self.mono_family.clone())];
        actions.extend(
            fonts
                .into_iter()
                .filter(|name| name != &self.mono_family)
                .map(UiAction::SelectFont),
        );
        actions
    }

    /// The installed fonts arrived while the picker was open on the bundled
    /// list: show the full one (a half-typed filter is not carried over).
    fn refresh_font_picker(&mut self, preserve_notice: bool) {
        let showing_fonts = self.palette.as_ref().is_some_and(|palette| {
            !palette.all.is_empty()
                && palette
                    .all
                    .iter()
                    .all(|item| matches!(item.action, UiAction::SelectFont(_)))
        });
        if showing_fonts {
            self.open_palette_with(self.font_picker_actions());
        }
        if !preserve_notice {
            self.notice = Some(format!("{} fonts available", self.font_families.len()));
        }
        self.damage.statusbar = true;
    }

    fn select_font(&mut self, name: String, fx: &mut Vec<Effect>) {
        if !self.font_families.iter().any(|family| family == &name) {
            self.notice = Some(format!("monospaced font is no longer available: {name}"));
            self.damage.statusbar = true;
            return;
        }
        self.palette = None;
        if self.mono_family == name {
            if self.surfaces.prefs.font_family.as_deref() != Some(name.as_str()) {
                self.surfaces.prefs.font_family = Some(name.clone());
                fx.push(Effect::PersistConfig {
                    cfg: Box::new(self.surfaces.prefs.clone()),
                    edited: None,
                });
            }
            self.notice = Some(format!("font: {name}"));
            self.damage.statusbar = true;
            return;
        }
        self.mono_family = name.clone();
        fx.push(Effect::SetFontFamily(name.clone()));
        self.surfaces.prefs.font_family = Some(name.clone());
        fx.push(Effect::PersistConfig {
            cfg: Box::new(self.surfaces.prefs.clone()),
            edited: None,
        });
        self.notice = Some(format!("font: {name}"));
        self.geometry();
    }

    /// Live (non-exited) session count.
    pub fn live_sessions(&self) -> usize {
        self.sessions
            .iter()
            .filter(|s| s.exited_at_ms.is_none())
            .count()
    }

    /// `(rows, cols)` of terminal cells that fit `content`.
    pub fn fit(&self, content: Rect) -> (u16, u16) {
        let (cw, ch) = (self.cell.0.max(1.0), self.cell.1.max(1.0));
        let cols = (content.w / cw).floor().clamp(2.0, 1000.0) as u16;
        let rows = (content.h / ch).floor().clamp(1.0, 500.0) as u16;
        (rows, cols)
    }

    /// Whether keys go to an interactive pane right now.
    pub fn typing(&self) -> bool {
        self.palette.is_none()
            && self.pair.is_none()
            && !self.overlay_open()
            && self.surfaces.overlay.is_none()
            && self.search.is_none()
            && self.focus == Focus::Center
            && self.focused().is_some_and(|p| p.interactive)
    }

    /// Whether the tab's focused pane is on screen and has the keyboard. A
    /// narrow window shows one zone at a time, so the pane the tab still
    /// remembers as focused can be off screen.
    fn focused_pane_on_screen(&self) -> bool {
        if self.focus != Focus::Center {
            return false;
        }
        let Some(id) = self.input_target_id() else {
            return false;
        };
        let layout = self.layout();
        layout.all_panes().any(|pane| pane.id == id)
    }

    /// Whether the focused interactive pane is on screen with the keyboard
    /// (see [`Self::focused_pane_on_screen`]): the one place pasted bytes may go.
    pub(super) fn terminal_visible_and_focused(&self) -> bool {
        self.focused_pane_on_screen() && self.focused().is_some_and(|pane| pane.interactive)
    }

    /// Whether a sidebar scroll animation is in flight.
    pub fn animating(&self) -> bool {
        (self.scroll - self.scroll_target).abs() > 0.5
    }

    // ---- damage helpers -------------------------------------------------

    fn input_chrome(&mut self) {
        self.damage.chrome = true;
        self.urgent = true;
    }

    fn input_sidebar(&mut self) {
        self.damage.sidebar = true;
        self.urgent = true;
    }

    fn input_bars(&mut self) {
        self.damage.bars = true;
        self.urgent = true;
    }

    fn geometry(&mut self) {
        self.damage.full = true;
        self.urgent = true;
        self.settle_focus();
    }

    // ---- update ---------------------------------------------------------

    /// Apply one event that happened at `now` (wall clock `wall_ms`); returns
    /// the effects for the shell. These are the only clocks the handlers see.
    pub fn update_at(&mut self, ev: UiEvent, now: Instant, wall_ms: u64) -> Vec<Effect> {
        self.now = now;
        self.wall_ms = wall_ms;
        let mut fx = Vec::new();
        let saved_setup_step = self.surfaces.prefs.setup_step;
        let saved_setup_complete = self.surfaces.prefs.setup_complete;
        let saved_setup_started = self.surfaces.prefs.setup_started;
        let saved_setup_run_complete = self.surfaces.prefs.setup_run_complete;
        match ev {
            UiEvent::Resized { width, height } => {
                let s = (width as f32, height as f32);
                if s != self.size {
                    self.size = s;
                    self.geometry();
                }
            }
            UiEvent::Insets(insets) => {
                if insets != self.insets {
                    self.insets = insets;
                    self.geometry();
                }
            }
            UiEvent::ScaleFactor(s) => {
                if s > 0.0 && s != self.scale {
                    self.scale = s;
                    self.rebuild_sidebar_geometry();
                    self.geometry();
                }
            }
            UiEvent::CellSize { w, h } => {
                if (w, h) != self.cell {
                    self.cell = (w, h);
                    self.geometry();
                }
            }
            UiEvent::FontFamilies { families, selected } => {
                self.apply_font_families(families, selected);
            }
            UiEvent::SystemFontsReady { families, selected } => {
                self.font_scan = FontScan::Done;
                let unavailable_notice = self.apply_font_families(families, selected);
                if std::mem::take(&mut self.font_picker_waiting) {
                    self.refresh_font_picker(unavailable_notice);
                }
            }
            UiEvent::SystemFontsLoading => self.font_scan = FontScan::Requested,
            UiEvent::Focused(f) => {
                self.window_focused = f;
                // The cursor is hollow in an unfocused window and the pane
                // ring dims: repaint.
                self.damage.chrome = true;
                self.mods = Mods::NONE;
                if !f {
                    self.touch_control = false;
                    self.input.on_focus_lost();
                    if let Some(d) = self.dialog.as_mut() {
                        d.set_preedit(None);
                    }
                }
            }
            UiEvent::TouchDevice(on) => {
                if self.touch_device != on {
                    self.touch_device = on;
                    self.damage.chrome = true;
                }
            }
            UiEvent::Key(k) => self.on_key(k, false, &mut fx),
            UiEvent::KeyRepeat(k) => self.on_key(k, true, &mut fx),
            UiEvent::Ime(text) => self.on_ime_commit(text, &mut fx),
            UiEvent::ImePreedit { text, cursor } => self.on_preedit(text, cursor),
            UiEvent::PointerMoved { x, y } => self.on_move(x, y, &mut fx),
            UiEvent::PointerLeft => {
                self.pointer = (-1.0, -1.0);
                self.set_hover(Hit::None);
            }
            UiEvent::Button { button, pressed } => self.on_button(button, pressed, &mut fx),
            UiEvent::TouchDragStart { x, y } => self.on_touch_drag_start(x, y, &mut fx),
            UiEvent::Wheel { dx, dy, pixels } => self.on_wheel(dx, dy, pixels, &mut fx),
            UiEvent::WheelAt {
                x,
                y,
                dx,
                dy,
                pixels,
            } => self.on_wheel_at(Some((x, y)), dx, dy, pixels, &mut fx),
            UiEvent::Net(ev) => self.on_net(ev, &mut fx),
            UiEvent::PaneOutput { now } => self.collect_output(now),
            UiEvent::Deadline { now } => self.fire_deadlines(now, &mut fx),
            UiEvent::Paste(text) => self.paste(&text, &mut fx),
            UiEvent::Notice(n) => {
                self.reset_notice_dedupe();
                self.notice = Some(n);
                self.damage.statusbar = true;
                self.urgent = true;
            }
            UiEvent::MediaSnapshot(result) => {
                let error_notice = result.as_ref().err().cloned();
                if let Some(crate::surfaces::Overlay::Media(state)) = &mut self.surfaces.overlay {
                    state.loading = false;
                    match result {
                        Ok(snapshot) => {
                            state.snapshot = snapshot;
                            state.error = None;
                        }
                        Err(error) => state.error = Some(error),
                    }
                    self.damage.chrome = true;
                    self.urgent = true;
                }
                if let Some(error) = error_notice {
                    self.notice = Some(format!("Media: {error}"));
                    self.damage.statusbar = true;
                    self.urgent = true;
                }
            }
            UiEvent::RecorderNotice(n) => {
                self.notice = Some(n.clone());
                self.damage.statusbar = true;
                self.notify_recorder(&n);
                self.urgent = true;
            }
            UiEvent::HelpPages(result) => self.on_help_pages(result),
            UiEvent::ReplayLoaded { token, result } => self.on_replay_loaded(token, result),
            UiEvent::Visible(visible) => self.on_window_visible(visible),
            UiEvent::CastExported(result) => self.on_cast_exported(result),
            UiEvent::FramePresented => self.step_animation(),
            UiEvent::Action(a) => self.dispatch(a, &mut fx),
        }
        // The shown worktree (or its drawer slot) may have changed under any
        // event: the drawer's runtime follows it.
        if self.drawer_out_of_sync() {
            self.sync_drawer(&mut fx);
        }
        // The keyboard never rests on a drawer that is not on screen
        // (fullscreen zoom, TUI mode, a narrow window's other zones, a window
        // too short to dock it).
        if self.drawer.focused && self.drawer.pane.is_some() && !self.drawer_docked() {
            self.drawer.focused = false;
            self.input_chrome();
        }
        self.settle_focus();
        let center = (self.focus == Focus::Center)
            .then(|| self.input_target_id())
            .flatten();
        if center != self.last_center_focus {
            self.last_center_focus = center;
            if center.is_some() {
                self.on_focus_moved();
            }
        }
        self.sync_panel(&mut fx);
        // The masthead's command chip advertises a chord that works in the
        // current context, so a change of who owns the keys repaints it.
        let typing = self.typing();
        if typing != self.last_typing {
            self.last_typing = typing;
            self.damage.bars = true;
        }
        self.sync_search();
        let keymap_context = self.panel_worktree().and_then(|path| {
            self.store
                .worktrees()?
                .iter()
                .find(|worktree| worktree.path == path)
                .map(|worktree| worktree.id.clone())
        });
        if keymap_context != self.keymap_context {
            self.refresh_keymap_from_config();
        }
        self.sync_blink();
        self.surfaces_epilogue();
        let active_setup_step = match self.surfaces.overlay.as_ref() {
            Some(crate::surfaces::Overlay::SetupWizard(state)) => state.current,
            _ => self.surfaces.setup_state.current,
        };
        self.surfaces.prefs.setup_step = active_setup_step;
        if self.surfaces.prefs.setup_step != saved_setup_step
            || self.surfaces.prefs.setup_complete != saved_setup_complete
            || self.surfaces.prefs.setup_started != saved_setup_started
            || self.surfaces.prefs.setup_run_complete != saved_setup_run_complete
        {
            fx.push(Effect::PersistSetupProgress(Box::new(
                self.surfaces.prefs.clone(),
            )));
        }
        if self.touch_device || self.chrome_shed != layout::ChromeShed::default() {
            let shed = self.layout_within(self.focus, self.insets).shed;
            if shed != self.chrome_shed {
                self.chrome_shed = shed;
                self.geometry();
            }
        }
        if self.damage.full || self.damage.chrome || self.damage.switch {
            self.sync_sizes(&mut fx);
        }
        self.report_focus(&mut fx);
        if let Some(topic) = self.calendar_unsubscribe.take() {
            fx.push(Effect::Net(NetCmd::Unsubscribe(topic)));
        }
        if let Some(topic) = self.overlay_unsubscribe.take() {
            fx.push(Effect::Net(NetCmd::Unsubscribe(topic)));
        }
        let want = self.cursor_for(self.hover);
        if want != self.cursor {
            self.cursor = want;
            fx.push(Effect::Cursor(want));
        }
        fx
    }

    /// Track modifiers (the shell reports changes).
    pub fn set_mods(&mut self, mods: Mods) {
        self.mods = mods;
    }

    fn collect_output(&mut self, now: Instant) {
        // The panes on screen: a narrow window can hide the active tab's own
        // panes behind the sidebar or the details, and their output must not
        // wake a repaint of a zone that is not drawn.
        let layout = self.layout();
        let visible: Vec<PaneId> = layout.all_panes().map(|pane| pane.id).collect();
        let watched = self
            .panel_visible
            .then(|| self.panel_shown.clone())
            .flatten();
        let mut chrome = false;
        let mut output_seen = false;
        for (id, p) in &mut self.panes {
            // Always clear the flag, so the next output wakes again; hidden
            // tabs are rebuilt whole when shown.
            if !p.term.take_dirty() {
                continue;
            }
            output_seen = true;
            if visible.contains(id) {
                self.damage.panes.insert(*id);
            }
            // The program may have changed the cursor's blink or shape.
            let blinks = {
                let emu = p.term.lock();
                emu.cursor_visible() && emu.cursor_style().blinking
            };
            p.cursor_blinks = blinks;
            // The local view may have moved (or reset) with the output.
            let offset = p.term.display_offset();
            if offset != p.scrolled {
                p.scrolled = offset;
                chrome = true;
            }
            // Poll path only: debounce a git refresh of the watched worktree,
            // re-armed by every burst, fired once the pane is quiet. A daemon
            // with the view stream pushes the panel by itself.
            if !self.daemon_features.views_v1
                && p.worktree.is_some()
                && p.worktree == watched
                && let Some(w) = &p.worktree
            {
                self.git_due.insert(w.clone(), now + GIT_QUIET);
            }
        }
        if chrome {
            self.damage.chrome = true;
        }
        if output_seen {
            self.blink_restart();
            self.pane_search_output();
        }
        let hovering: Vec<PaneId> = self
            .panes
            .iter()
            .filter(|(_, p)| p.hover_link.is_some())
            .map(|(id, _)| *id)
            .collect();
        for id in hovering {
            self.refresh_link_hover(id);
        }
    }

    fn step_animation(&mut self) {
        if self.animating() {
            self.scroll += (self.scroll_target - self.scroll) * 0.35;
            if (self.scroll - self.scroll_target).abs() <= 0.5 {
                self.scroll = self.scroll_target;
            }
            // Paced like output: one step per refresh interval.
            self.damage.sidebar = true;
        }
    }

    /// The layout with the sidebar in it, for scroll bounds: a narrow window
    /// shows another zone, but the roster still changes underneath, and its
    /// saved scroll must be clamped against the sidebar's own geometry.
    fn sidebar_layout(&self) -> Layout {
        let current = self.layout_within(self.focus, self.insets);
        if current.sidebar.is_some() || !self.is_narrow() || self.session.zoom() == Grow::Fullscreen
        {
            return current;
        }
        let l = layout::compute_adaptive(
            &LayoutInput {
                bottom_band: 0.0,
                ..self.layout_input()
            },
            self.tab().map(|t| &t.tree),
            layout::NarrowZone::Sidebar,
        );
        self.tui_layout(l)
    }

    fn max_scroll(&self) -> f32 {
        let l = self.sidebar_layout();
        let Some(side) = l.sidebar else { return 0.0 };
        let total = self.sidebar_geometry.content_height()
            + (crate::ui::tokens::space::SM * self.scale).round();
        (total - layout::sidebar_list(side, self.scale).h).max(0.0)
    }

    fn rebuild_sidebar_geometry(&mut self) {
        self.sidebar_geometry.set_heights(
            self.rows
                .iter()
                .map(|row| layout::sidebar_row_height(&row.kind, self.scale)),
        );
    }

    fn rebuild_rows(&mut self) {
        let opts = SidebarOpts {
            collapsed: &self.collapsed,
            detail: self.sb.detail.as_ref(),
            filter: self.sb.filter.text(),
            pins: &self.surfaces.prefs.pinned_worktrees,
        };
        self.rows = build_sidebar_with(&self.worktrees, &self.sessions, &self.activity, opts);
        self.rebuild_sidebar_geometry();
        let max = self.max_scroll();
        self.scroll_target = self.scroll_target.min(max);
        self.scroll = self.scroll.min(max);
        self.damage.sidebar = true;
    }

    // ---- network --------------------------------------------------------

    fn on_net(&mut self, ev: NetEvent, fx: &mut Vec<Effect>) {
        self.tui_observe(&ev, fx);
        match ev {
            NetEvent::Conn(c) => {
                if c != self.conn {
                    if let ConnState::Failed(e) = &c {
                        self.notice = Some(format!("daemon: {e}"));
                    }
                    self.on_conn_change(&c);
                    // What was held belongs to a link that is gone: it stays
                    // on screen, marked stale, until a live frame replaces it.
                    if matches!(c, ConnState::Reconnecting(_) | ConnState::Failed(_))
                        && self.store.mark_all_stale(self.wall_now_ms()) > 0
                    {
                        let stale = self.worktrees_stale();
                        if let Some(crate::surfaces::Overlay::Search(state)) =
                            &mut self.surfaces.overlay
                        {
                            state.stale = stale;
                            state.message =
                                Some("worktree data is stale; waiting for a live update".into());
                        }
                        self.input_chrome();
                    }
                    self.conn = c;
                    self.input_bars();
                }
            }
            NetEvent::CiResult {
                req,
                op,
                run_id,
                result,
            } => self.on_ci_result(req, op, &run_id, result, fx),
            NetEvent::SidebarResult { id, what, result } => {
                self.on_sidebar_result(id, what, result, fx)
            }
            ev @ (NetEvent::GitDiffList { .. }
            | NetEvent::GitDiffFile { .. }
            | NetEvent::GitDiffFileFingerprint { .. }
            | NetEvent::GitResult { .. }
            | NetEvent::GitDiscardResult { .. }) => self.on_git_event(ev, fx),
            NetEvent::ReviewData {
                req,
                surface,
                result,
            } => self.on_review_data(req, surface, result, fx),
            NetEvent::SearchQueryResult { generation, result } => {
                self.search_query_result(generation, result);
            }
            NetEvent::SearchReplaceResult { generation, result } => {
                self.search_replace_result(generation, result, fx);
            }
            NetEvent::LaunchCatalogResult { generation, result } => {
                self.launch_catalog_result(generation, result)
            }
            NetEvent::LaunchOpenResult { generation, result } => {
                self.launch_open_result(generation, result, fx)
            }
            NetEvent::LaunchFeature(available) => {
                let was_available = self.launch_v1;
                self.launch_v1 = available;
                if let Some(crate::surfaces::Overlay::Launch(state)) = &mut self.surfaces.overlay {
                    if !available {
                        self.launch_generation = self.launch_generation.wrapping_add(1);
                        state.generation = self.launch_generation;
                        state.launching = false;
                        state.loading = false;
                        state.error = Some("not available on this daemon".into());
                    } else if !was_available {
                        self.launch_generation = self.launch_generation.wrapping_add(1);
                        state.generation = self.launch_generation;
                        state.loading = true;
                        state.error = None;
                        fx.push(Effect::Net(NetCmd::LaunchCatalog {
                            generation: state.generation,
                        }));
                    }
                }
                self.input_chrome();
            }
            NetEvent::SessionActionResult { req, id, result } => {
                self.on_session_action_result(req, id, result)
            }
            NetEvent::NotificationResult {
                req,
                all,
                id,
                result,
            } => self.notification_result(req, all, id, result),
            NetEvent::BindingsList { req, result } => self.binding_list_result(req, result),
            NetEvent::BindingsSet { req, result } => self.binding_set_result(req, result),
            NetEvent::ConnectionAct { req, result } => self.connection_act_result(req, result, fx),
            NetEvent::Features(f) => {
                let first = f.views_v1 && !self.daemon_features.views_v1;
                let review_new = f.review_v1 && !self.daemon_features.review_v1;
                let notifications_new =
                    f.notifications_v1 && !self.daemon_features.notifications_v1;
                let calendar_new = f.calendar_v1 && !self.daemon_features.calendar_v1;
                let calendar_was_ready =
                    self.daemon_features.calendar_v1 && self.daemon_features.views_v1;
                let pipeline_new = f.pipeline_v1 && !self.daemon_features.pipeline_v1;
                let shares_new = f.shares_v1 && !self.daemon_features.shares_v1;
                let plugins_new = f.plugins_v1 && !self.daemon_features.plugins_v1;
                let search_new = f.search_v1 && !self.daemon_features.search_v1;
                let plugins_were_served =
                    self.daemon_features.plugins_v1 && self.daemon_features.views_v1;
                self.daemon_features = f;
                let mut arm_calendar = false;
                if let Some(crate::surfaces::Overlay::Search(state)) = &mut self.surfaces.overlay {
                    if !f.search_v1 {
                        state.message = Some("not available on this daemon".into());
                    } else if search_new {
                        state.message = None;
                    }
                }
                // A daemon that stopped offering the sidebar topic takes its
                // badges with it.
                if !f.sidebar_v1 && self.sb.detail.take().is_some() {
                    self.rebuild_rows();
                }
                if first {
                    self.follow_widget_topics(fx);
                }
                self.on_plugins_feature(first, plugins_new, plugins_were_served, fx);
                if review_new && let Some(worktree) = &self.subscribed_panel {
                    fx.push(Effect::Net(NetCmd::Subscribe(Topic::Panel {
                        worktree: worktree.clone(),
                        section: crate::net::PanelSection::Review,
                    })));
                }
                self.on_notifications_feature(f.notifications_v1, notifications_new, fx);
                if pipeline_new
                    && matches!(
                        self.surfaces.overlay,
                        Some(crate::surfaces::Overlay::Pipeline(_))
                    )
                {
                    fx.push(Effect::Net(NetCmd::Subscribe(Topic::Pipeline)));
                }
                if shares_new
                    && matches!(
                        self.surfaces.overlay,
                        Some(crate::surfaces::Overlay::Shares(_))
                    )
                {
                    fx.push(Effect::Net(NetCmd::Subscribe(Topic::Shares)));
                }
                if let Some(crate::surfaces::Overlay::Calendar(state)) = &mut self.surfaces.overlay
                {
                    let ready = f.calendar_v1 && f.views_v1;
                    let topic = Topic::Calendar {
                        year: state.year,
                        month: state.month,
                    };
                    state.available = ready;
                    if ready && (calendar_new || !calendar_was_ready) {
                        fx.push(Effect::Net(NetCmd::Subscribe(topic)));
                        arm_calendar = true;
                    } else if !ready && calendar_was_ready {
                        self.calendar_due = None;
                        self.calendar_unsubscribe = Some(topic);
                    }
                }
                if arm_calendar {
                    self.calendar_arm();
                }
            }
            NetEvent::Hello { server } => {
                self.server = Some(server);
                self.input_bars();
            }
            NetEvent::View {
                topic,
                epoch,
                rev,
                stale,
                stale_since_ms,
                body,
            } => {
                // A stale body is shown (it is the best thing known), marked
                // as such; when the daemon cannot say since when, it is since
                // now. Controls that would act on it say why they are off.
                let unreadable_body = matches!(body, crate::net::ViewBody::Malformed);
                let since = stale_since_ms.or_else(|| {
                    (stale == Some(true) || unreadable_body).then(|| self.wall_now_ms())
                });
                match self
                    .store
                    .apply_with_staleness(topic.clone(), epoch, rev, stale, since, body)
                {
                    view_store::Applied::Updated => {
                        self.told_unreadable.remove(&topic);
                        self.on_view(&topic, fx);
                    }
                    view_store::Applied::Unreadable => self.on_view_unreadable(&topic),
                    view_store::Applied::Stale => {}
                }
                // Any body of the topic, even one the store already held, is
                // the daemon's current word on it: it ends a wait on it.
                self.settle_outcomes_for_topic(&topic);
            }
            NetEvent::OutcomeUnknown { affects, what } => {
                self.on_outcome_unknown(affects, what, fx)
            }
            NetEvent::Throttled {
                what,
                retry_in_ms,
                attempt,
            } => {
                if retry_in_ms == 0 {
                    // The wait is over (the repeat is on its way): take the
                    // countdown away, unless something newer replaced it.
                    if let Some(text) = self.throttle_notice.take()
                        && self.notice.as_deref() == Some(text.as_str())
                    {
                        self.notice = None;
                    }
                } else {
                    let text = format!(
                        "{what}: the daemon is busy — retrying in {}s (try {attempt} of {})",
                        retry_in_ms.div_ceil(1_000).max(1),
                        crate::net::fault::MAX_READ_RETRIES,
                    );
                    self.notice = Some(text.clone());
                    self.throttle_notice = Some(text);
                }
                self.damage.statusbar = true;
            }
            NetEvent::ViewGone { topic } => {
                self.told_unreadable.remove(&topic);
                if self.store.remove(&topic) {
                    self.on_view_gone(&topic);
                }
            }
            NetEvent::Activity { session, state } => {
                if self.activity.get(&session) != Some(&state) {
                    self.activity.insert(session, state);
                    self.rebuild_rows();
                }
            }
            NetEvent::DrawerOpened { token, result } => self.on_drawer_opened(token, result, fx),
            NetEvent::SandboxProfileRead {
                req,
                worktree,
                result,
            } => self.on_sandbox_profile_read(req, &worktree, result),
            NetEvent::InfoRead {
                req,
                worktree,
                result,
            } => self.on_info_read(req, &worktree, result),
            NetEvent::PlacementInspectRead {
                req,
                worktree,
                result,
            } => self.on_placement_inspect_read(req, &worktree, result),
            NetEvent::PaneSession { pane, session } => {
                if self.pending_pin_kills.remove(&pane) {
                    fx.push(Effect::Net(NetCmd::Kill { session }));
                } else {
                    if let Some(p) = self.panes.get_mut(&pane) {
                        p.label = session.clone();
                        p.session = Some(session.clone());
                        self.damage.chrome = true;
                    }
                    // The pane's session is part of the shared model (and so of
                    // what is saved): only the authority records it.
                    if self.tui_pane() != Some(pane) && self.session.model().owns_pane(pane) {
                        match self.session.author(
                            thegn_ui_core::session::SessionOp::SetPaneSession { pane, session },
                        ) {
                            Ok(out) => {
                                if out.changed() {
                                    self.schedule_persist();
                                }
                            }
                            Err(e) => log::debug!("pane {pane}: its session was not recorded: {e}"),
                        }
                    }
                }
            }
            NetEvent::PaneStatus { pane, status } => {
                let mut first_attach = false;
                let mut not_opened = None;
                if let Some(p) = self.panes.get_mut(&pane) {
                    first_attach = matches!(p.status, PaneStatus::Connecting);
                    if p.status != status {
                        p.status = status.clone();
                        self.damage.chrome = true;
                        // Still no session: the open itself failed, and the
                        // pane stays blank.
                        if let (None, PaneStatus::Error(why)) = (&p.session, &status) {
                            not_opened = Some(why.clone());
                        }
                    }
                }
                // A narrow pane header has no status text, so a toast says it.
                if let Some(why) = not_opened {
                    self.notify(crate::surfaces::toast::Level::Warn, &why);
                }
                // Only the FIRST screen of an attach is reconciled with what
                // the pane asked for (a resize lost before the attach). A
                // snapshot after a reconnect or a gap describes a PTY that
                // another client may have resized meanwhile: re-asserting our
                // size then would resize the shared PTY merely because the
                // connection dropped, and fight that client.
                if first_attach && let PaneStatus::Attached { cols, rows } = status {
                    self.reconcile_attached_size(pane, (rows, cols), fx);
                }
                if self.drawer.pane == Some(pane) {
                    self.on_drawer_status(&status, fx);
                }
            }
            NetEvent::Term { pane, event } => self.on_term_event(pane, event, fx),
            NetEvent::AwaitingApproval => {
                if self.conn != ConnState::AwaitingApproval {
                    self.conn = ConnState::AwaitingApproval;
                    self.notice = Some("paired: waiting for an operator to approve this browser (`thegn pair approve`)".into());
                    self.input_bars();
                }
            }
            NetEvent::PairConfirm { origin, warnings } => self.open_pair_prompt(origin, warnings),
            NetEvent::Unauthorized => {
                self.conn = ConnState::Failed("unauthorized".into());
                self.notice = Some(
                    "the daemon rejected this client's token — open a new pairing link".into(),
                );
                self.input_bars();
            }
            NetEvent::Notice(n) => {
                self.notice = Some(n);
                // A refusal takes the topic's status-bar figure away at once.
                if crate::app::overlay_data::refusal_for("usage", self.notice.as_deref()).is_some()
                    && self.refused_topics.insert(Topic::Usage)
                {
                    self.damage.statusbar = true;
                }
                if crate::app::overlay_data::refusal_for("metrics", self.notice.as_deref())
                    .is_some()
                    && self.refused_topics.insert(Topic::Metrics)
                {
                    self.damage.statusbar = true;
                }
                if crate::app::overlay_data::refusal_for("notifications", self.notice.as_deref())
                    .is_some()
                    && self.refused_topics.insert(Topic::Notifications)
                {
                    self.input_chrome();
                }
                for (name, topic) in [("pipeline", Topic::Pipeline), ("shares", Topic::Shares)] {
                    if crate::app::overlay_data::refusal_for(name, self.notice.as_deref()).is_some()
                    {
                        self.refused_topics.insert(topic);
                        self.damage.chrome = true;
                    }
                }
                if crate::app::overlay_data::refusal_for("pipeline", self.notice.as_deref())
                    .is_some()
                    && let Some(crate::surfaces::Overlay::Pipeline(state)) =
                        &mut self.surfaces.overlay
                {
                    state.next_tick = None;
                }
                match &mut self.surfaces.overlay {
                    Some(crate::surfaces::Overlay::Usage(s)) => {
                        if let Some(refusal) =
                            crate::app::overlay_data::refusal_for("usage", self.notice.as_deref())
                        {
                            s.refusal = Some(refusal);
                        }
                    }
                    Some(crate::surfaces::Overlay::Monitor(s)) => {
                        if let Some(refusal) =
                            crate::app::overlay_data::refusal_for("metrics", self.notice.as_deref())
                        {
                            s.refusal = Some(refusal);
                        }
                    }
                    Some(crate::surfaces::Overlay::Calendar(s)) => {
                        if let Some(reason) = crate::surfaces::calendar::refusal(
                            s.year,
                            s.month,
                            self.notice.as_deref(),
                        ) {
                            s.refusal = Some(reason);
                        }
                    }
                    _ => {}
                }
                self.input_chrome();
                self.damage.statusbar = true;
            }
        }
    }

    // ---- chrome topics ----------------------------------------------------

    /// The store took a newer body of `topic`: derive what the app draws from
    /// it.
    fn on_view(&mut self, topic: &Topic, fx: &mut Vec<Effect>) {
        match topic {
            Topic::Worktrees => {
                self.worktrees = self
                    .store
                    .worktrees()
                    .map(<[_]>::to_vec)
                    .unwrap_or_default();
                let stale = self.worktrees_stale();
                if let Some(crate::surfaces::Overlay::Search(state)) = &mut self.surfaces.overlay {
                    state.stale = stale;
                    if !stale
                        && state
                            .message
                            .as_deref()
                            .is_some_and(|m| m.contains("stale"))
                    {
                        state.message = None;
                    }
                }
                self.rebuild_rows();
                self.input_bars();
                if self.selected.is_none()
                    && let Some(w) = self.worktrees.first()
                {
                    self.select(RowKey::Worktree(w.path.clone()), fx);
                }
                self.try_open_after(fx);
            }
            Topic::Sidebar => {
                self.sb.detail = self.store.sidebar().cloned();
                self.rebuild_rows();
            }
            Topic::Sessions => {
                self.sessions = self.store.sessions().map(<[_]>::to_vec).unwrap_or_default();
                let paths: Vec<&str> = self.worktrees.iter().map(|w| w.path.as_str()).collect();
                for p in self.panes.values_mut() {
                    if let Some(info) = p
                        .session
                        .as_ref()
                        .and_then(|id| self.sessions.iter().find(|s| &s.id == id))
                    {
                        p.label = session_label(info);
                        if p.worktree.is_none() {
                            p.worktree = crate::model::owner(info, &paths)
                                .map(str::to_string)
                                .or_else(|| info.worktree.clone());
                        }
                    }
                }
                self.rebuild_rows();
                self.damage.chrome = true;
                if let Some(why) = self.settle_queued_attach(fx) {
                    self.notice = Some(why);
                }
            }
            Topic::Status => self.input_bars(),
            Topic::Config => {
                self.refresh_keymap_from_config();
                self.refresh_theme_from_config();
            }
            Topic::Panel { worktree, section } => {
                if *section == crate::net::PanelSection::Review {
                    self.on_review_topic(worktree);
                }
                let Some(data) = self.store.panel(worktree) else {
                    return;
                };
                let shown = self.panel_visible
                    && self.panel_worktree().as_deref() == Some(worktree.as_str());
                self.panel.insert(worktree.clone(), PanelState::Ready(data));
                if shown {
                    self.damage.chrome = true;
                }
            }
            Topic::Usage => {
                if self.refused_topics.remove(&Topic::Usage) {
                    self.damage.statusbar = true;
                }
                if let Some(crate::surfaces::Overlay::Usage(state)) = &mut self.surfaces.overlay {
                    state.refusal = None;
                }
                self.on_widget_view();
            }
            Topic::Metrics => {
                if self.refused_topics.remove(&Topic::Metrics) {
                    self.damage.statusbar = true;
                }
                if let Some(crate::surfaces::Overlay::Monitor(state)) = &mut self.surfaces.overlay {
                    state.refusal = None;
                }
                self.on_widget_view();
            }
            Topic::Weather | Topic::Plugins => self.on_widget_view(),
            Topic::Notifications => self.on_notification_view(),
            Topic::Pipeline => {
                self.refused_topics.remove(&Topic::Pipeline);
                self.pipeline_arm();
                self.damage.chrome = true;
            }
            Topic::Shares => {
                self.refused_topics.remove(&Topic::Shares);
                self.damage.chrome = true;
            }
            Topic::Calendar { year, month } => {
                self.refused_topics.remove(&Topic::Calendar {
                    year: *year,
                    month: *month,
                });
                if let Some(crate::surfaces::Overlay::Calendar(state)) = &mut self.surfaces.overlay
                    && state.year == *year
                    && state.month == *month
                {
                    state.refusal = None;
                }
                self.calendar_body_arrived(*year, *month, fx);
                // The body may move a transition nearer than the minute.
                self.calendar_arm();
                self.damage.chrome = true;
            }
            Topic::Other(_) => {}
        }
    }

    /// The daemon ended `topic`.
    fn on_view_gone(&mut self, topic: &Topic) {
        if matches!(topic, Topic::Config) {
            self.refresh_keymap_from_config();
            self.refresh_theme_from_config();
        }
        self.on_widget_view_gone(topic);
        if matches!(topic, Topic::Pipeline | Topic::Shares) {
            self.damage.chrome = true;
        }
        if topic == &Topic::Pipeline
            && let Some(crate::surfaces::Overlay::Pipeline(state)) = &mut self.surfaces.overlay
        {
            state.next_tick = None;
        }
        if matches!(topic, Topic::Sidebar) && self.sb.detail.take().is_some() {
            self.rebuild_rows();
        }
        if let Topic::Panel { worktree, .. } = topic {
            let shown =
                self.panel_visible && self.panel_worktree().as_deref() == Some(worktree.as_str());
            self.panel.remove(worktree);
            if shown {
                self.damage.chrome = true;
            }
        }
    }

    /// The shared session model every tab, pane and group lives in.
    pub fn session_model(&self) -> &thegn_ui_core::session::SessionModel {
        self.session.model()
    }

    /// The daemon's status, once it has sent one.
    pub fn daemon_status(&self) -> Option<&crate::net::StatusSummary> {
        self.store.status()
    }

    // ---- selection / panel ------------------------------------------------

    fn select(&mut self, key: RowKey, fx: &mut Vec<Effect>) {
        let wt = self.worktree_of(&key);
        if self.panel_worktree() != wt {
            self.surfaces.reqs.retire(ReqKind::Placement);
        }
        if wt.is_some() {
            self.explicit_wt = wt;
        }
        if self.selected.as_ref() != Some(&key) {
            self.selected = Some(key);
            self.input_sidebar();
            self.ensure_selected_visible();
        }
        self.sync_panel(fx);
    }

    /// Focus a sidebar row by its model index. Accessibility can target rows
    /// outside the painted virtual window, so this path cannot depend on a
    /// pointer hit region.
    pub(crate) fn focus_sidebar_row(&mut self, index: usize) -> Vec<Effect> {
        // A delayed focus request must not move the keyboard (or the selection)
        // behind a modal, any more than a delayed activation may.
        if !self.sidebar_a11y_actions_available() {
            return Vec::new();
        }
        let Some(key) = self.rows.get(index).map(|row| row.key.clone()) else {
            return Vec::new();
        };
        self.focus = Focus::Sidebar;
        let mut effects = Vec::new();
        self.select(key, &mut effects);
        self.ensure_selected_visible();
        self.input_chrome();
        effects
    }

    /// Focus a sidebar row by its stable daemon identity. Accessibility events
    /// can arrive while the retained hit map still contains pre-update indices.
    pub(crate) fn focus_sidebar_key(&mut self, key: &crate::model::RowKey) -> Vec<Effect> {
        let Some(index) = self.rows.iter().position(|row| &row.key == key) else {
            return Vec::new();
        };
        self.focus_sidebar_row(index)
    }

    /// Activate a sidebar row by its model index. Native accessibility can
    /// request a row outside the painted virtual window, so activation must
    /// use the current model rather than the retained hit map.
    pub(crate) fn activate_sidebar_row(&mut self, index: usize) -> Vec<Effect> {
        let mut effects = Vec::new();
        self.focus = Focus::Sidebar;
        self.activate_row(index, false, &mut effects);
        self.ensure_selected_visible();
        self.input_chrome();
        effects
    }

    /// Activate a sidebar row by stable identity, ignoring a stale painted index.
    pub(crate) fn activate_sidebar_key(&mut self, key: &crate::model::RowKey) -> Vec<Effect> {
        if !self.sidebar_a11y_actions_available() {
            return Vec::new();
        }
        let Some(index) = self.rows.iter().position(|row| &row.key == key) else {
            return Vec::new();
        };
        self.activate_sidebar_row(index)
    }

    /// Open the worktree's new-session action represented by its stable plus button.
    pub(crate) fn activate_sidebar_plus(&mut self, key: &crate::model::RowKey) -> Vec<Effect> {
        if !self.sidebar_a11y_actions_available() {
            return Vec::new();
        }
        let Some(row) = self.rows.iter().find(|row| &row.key == key) else {
            return Vec::new();
        };
        let crate::model::RowKind::Worktree { path, .. } = &row.kind else {
            return Vec::new();
        };
        let path = path.clone();
        let mut effects = Vec::new();
        self.open_shell(Some(path), None, &mut effects);
        effects
    }

    /// Whether a delayed browser accessibility action may still target the
    /// sidebar in the current UI state. The published browser tree can lag a
    /// frame behind modal, layout, and daemon updates.
    pub(crate) fn sidebar_a11y_actions_available(&self) -> bool {
        self.layout().sidebar.is_some() && self.a11y_not_behind_modal()
    }

    /// Whether no palette, dialog, overlay, pairing or search owns input. A
    /// delayed browser accessibility request that arrives while one does is
    /// stale: it was made against a frame that has since been covered.
    pub(crate) fn a11y_not_behind_modal(&self) -> bool {
        self.palette.is_none()
            && !self.overlay_open()
            && self.pair.is_none()
            && self.surfaces.overlay.is_none()
            && self.search.is_none()
    }

    fn ensure_selected_visible(&mut self) {
        let Some(sel) = &self.selected else { return };
        let Some(i) = self.rows.iter().position(|r| &r.key == sel) else {
            return;
        };
        let l = self.layout();
        let Some(side) = l.sidebar else { return };
        let list = layout::sidebar_list(side, self.scale);
        let top = self.sidebar_geometry.top(i);
        let bottom = top + self.sidebar_geometry.height(i);
        if top < self.scroll_target {
            self.scroll_target = top.max(0.0);
        } else if bottom > self.scroll_target + list.h {
            self.scroll_target = (bottom - list.h).min(self.max_scroll());
        }
    }

    // ---- panes and tabs ---------------------------------------------------
    //
    // Tabs and panes live in the session model (see `session_app`): nothing
    // here writes `tabs` or `active`.

    /// A runtime pane for the model's pane `id`: its terminal and attach
    /// state. Dormant until something shows it (`spawned`).
    #[allow(clippy::too_many_arguments)]
    fn new_runtime(
        &mut self,
        id: PaneId,
        session: Option<String>,
        interactive: bool,
        owned: bool,
        worktree: Option<String>,
        rows: u16,
        cols: u16,
    ) {
        self.link_seen = None;
        let label = session
            .as_ref()
            .and_then(|s| self.sessions.iter().find(|i| &i.id == s))
            .map(session_label)
            .or_else(|| session.clone())
            .unwrap_or_else(|| "new shell".to_string());
        self.panes.insert(
            id,
            Pane {
                id,
                session,
                interactive,
                owned,
                term: PaneTerm::new(rows, cols),
                status: PaneStatus::Connecting,
                worktree,
                label,
                sent: None,
                pointer: None,
                button: None,
                scrolled: 0,
                fit_grid: true,
                wheel_accum: 0.0,
                title: None,
                attention: false,
                bell_until: None,
                hover_link: None,
                scroll_frac: 0.0,
                drawn_cell: selection::DrawnCell::default(),
                sel: selection::SelState::default(),
                cursor_blinks: false,
                spawned: false,
            },
        );
    }

    fn content_of(&self, pane: PaneId) -> Option<Rect> {
        let layout = self.layout();
        layout.all_panes().find(|p| p.id == pane).map(|p| p.content)
    }

    /// Resize interactive panes whose fit changed (after any geometry or
    /// layout change). Observers are never resized.
    fn sync_sizes(&mut self, fx: &mut Vec<Effect>) {
        let l = self.layout();
        for g in l.all_panes() {
            let fit = self.fit(g.content);
            if self.tui_pane() == Some(g.id) {
                // The TUI's PTY follows the window after a debounce.
                self.tui_size_wanted(g.id, fit);
                continue;
            }
            let Some(p) = self.panes.get_mut(&g.id) else {
                continue;
            };
            if !p.interactive || p.sent == Some(fit) {
                continue;
            }
            p.sent = Some(fit);
            p.term.resize(fit.0, fit.1);
            self.damage.panes.insert(g.id);
            // Always sent, even before the session id is known: the driver
            // parks a resize for an attach still in flight and replays the
            // latest one when it completes, so it is never lost.
            fx.push(Effect::Net(NetCmd::Resize {
                pane: g.id,
                rows: fit.0,
                cols: fit.1,
            }));
        }
    }

    // ---- actions ----------------------------------------------------------

    /// Run one action. The single dispatch point for keys, clicks and the
    /// palette.
    pub fn dispatch(&mut self, action: UiAction, fx: &mut Vec<Effect>) {
        // A prefix belongs to the current keyboard owner; any dispatched UI
        // action may change that owner or put a modal surface above it.
        if locala_lifecycle::dispatch(self, &action, fx) {
            return;
        }
        if self.tui_dispatch(&action, fx)
            || (self.tui_active() && !tui_mode::allowed_while_active(&action))
        {
            return;
        }
        if matches!(
            &action,
            UiAction::MediaPlayPause
                | UiAction::MediaNext
                | UiAction::MediaPrevious
                | UiAction::MediaShuffleToggle
                | UiAction::MediaLoopCycle
                | UiAction::MediaVolumeUp
                | UiAction::MediaVolumeDown
                | UiAction::MediaSeekForward
                | UiAction::MediaSeekBack
                | UiAction::MediaChapterNext
                | UiAction::MediaChapterPrev
                | UiAction::MediaFullscreen
        ) && let Some(crate::surfaces::Overlay::Media(state)) = &mut self.surfaces.overlay
        {
            state.loading = true;
            state.error = None;
        }
        match action {
            UiAction::SetInputMode(mode) => {
                self.input.mode = mode;
                self.input.seq.clear();
                self.damage.statusbar = true;
                self.urgent = true;
            }
            UiAction::MediaPlayPause => fx.push(Effect::Media(MediaCommand::PlayPause)),
            UiAction::MediaNext => fx.push(Effect::Media(MediaCommand::Next)),
            UiAction::MediaPrevious => fx.push(Effect::Media(MediaCommand::Previous)),
            UiAction::MediaShuffleToggle => fx.push(Effect::Media(MediaCommand::ShuffleToggle)),
            UiAction::MediaLoopCycle => fx.push(Effect::Media(MediaCommand::LoopCycle)),
            UiAction::MediaVolumeUp => fx.push(Effect::Media(MediaCommand::VolumeUp)),
            UiAction::MediaVolumeDown => fx.push(Effect::Media(MediaCommand::VolumeDown)),
            UiAction::MediaSeekForward => fx.push(Effect::Media(MediaCommand::SeekForward)),
            UiAction::MediaSeekBack => fx.push(Effect::Media(MediaCommand::SeekBack)),
            UiAction::MediaChapterNext => fx.push(Effect::Media(MediaCommand::ChapterNext)),
            UiAction::MediaChapterPrev => fx.push(Effect::Media(MediaCommand::ChapterPrev)),
            UiAction::MediaFullscreen => fx.push(Effect::Media(MediaCommand::Fullscreen)),
            UiAction::MediaSelectPlayer => fx.push(Effect::Media(MediaCommand::ListPlayers)),
            UiAction::MediaSelectPlaylist => fx.push(Effect::Media(MediaCommand::ListPlaylists)),
            UiAction::MediaOpenPanel => self.dispatch_surface(&action, fx),
            UiAction::SwitchAccount | UiAction::SwitchBundle | UiAction::SwitchIdentity => {
                self.dispatch_bindings_action(&action, fx);
            }
            UiAction::OpenPalette => self.open_palette(),
            UiAction::PasteRegister => self.open_paste_register(),
            UiAction::YankToRegister => self.open_yank_register(),
            UiAction::QuitKill
            | UiAction::KillSession
            | UiAction::ForkSession
            | UiAction::MarkAllRead
            | UiAction::OpenInIde
            | UiAction::WarmPoolIncrement
            | UiAction::WarmPoolDecrement
            | UiAction::PrQueueAdd
            | UiAction::PrQueueRefresh
            | UiAction::SandboxProfile => {
                self.dispatch_session_action(&action, fx);
            }
            UiAction::OpenInfo => self.open_info(fx),
            UiAction::InspectPlacement => self.inspect_placement(fx),
            UiAction::OpenHelp
            | UiAction::OpenSettings
            | UiAction::OpenKeymap
            | UiAction::OpenInbox
            | UiAction::OpenCi
            | UiAction::CiTrigger
            | UiAction::CiRerun
            | UiAction::CiCancel
            | UiAction::OpenPr
            | UiAction::OpenMergeQueue
            | UiAction::OpenPrQueue
            | UiAction::OpenUsage
            | UiAction::OpenMonitor
            | UiAction::OpenPipelineBoard
            | UiAction::OpenShares
            | UiAction::OpenPluginGallery
            | UiAction::OpenCalendar
            | UiAction::SetupWizard
            | UiAction::ThemeBuilderOpen
            | UiAction::ShowDiff
            | UiAction::Rollback
            | UiAction::GitFetch
            | UiAction::GitPull
            | UiAction::GitPush
            | UiAction::GitUnstageAll
            | UiAction::ToggleAppKeys
            | UiAction::DismissToasts => {
                if matches!(
                    action,
                    UiAction::ShowDiff
                        | UiAction::Rollback
                        | UiAction::GitFetch
                        | UiAction::GitPull
                        | UiAction::GitPush
                        | UiAction::GitUnstageAll
                ) {
                    self.dispatch_git_action(&action, fx);
                } else if matches!(
                    action,
                    UiAction::OpenCi
                        | UiAction::OpenPr
                        | UiAction::OpenMergeQueue
                        | UiAction::OpenPrQueue
                ) {
                    self.dispatch_review_action(&action, fx);
                } else if matches!(action, UiAction::CiTrigger | UiAction::CiRerun | UiAction::CiCancel) {
                    let code = match &action {
                        UiAction::CiTrigger => crate::surfaces::checks::CiButton::Trigger.code(),
                        UiAction::CiRerun => crate::surfaces::checks::CiButton::RerunAll.code(),
                        UiAction::CiCancel => crate::surfaces::checks::CiButton::Cancel.code(),
                        _ => crate::surfaces::checks::CiButton::RerunAll.code(),
                    };
                    self.checks_action(code, fx);
                } else {
                    self.dispatch_surface(&action, fx);
                }
            }
            UiAction::ClosePalette => {
                if self.palette.take().is_some() {
                    self.input_chrome();
                }
            }
            UiAction::NewSession => {
                let wt = self.panel_worktree();
                self.open_shell(wt, None, fx);
            }
            UiAction::NewSessionIn(w) => self.open_shell(Some(w), None, fx),
            UiAction::SplitRight | UiAction::SplitDown => {
                let dir = if action == UiAction::SplitRight {
                    Dir::Row
                } else {
                    Dir::Col
                };
                let wt = self
                    .focused()
                    .and_then(|p| p.worktree.clone())
                    .or_else(|| self.panel_worktree());
                self.open_shell(wt, Some(dir), fx);
            }
            UiAction::ClosePane => {
                if let Some(id) = self.input_target_id() {
                    self.close_pane(id, fx);
                }
            }
            UiAction::PinFocused => {
                if let Some(id) = self.input_target_id()
                    && self.panes.contains_key(&id)
                    && !self.session.model().pins.iter().any(|pin| pin.pane == id)
                {
                    let op = thegn_ui_core::session::SessionOp::PromotePaneToPin { pane: id };
                    if let Some(out) = self.run_op(op) {
                        // `finish` mirrors the model's pins into the client's
                        // strip (and drops a selection it does not list yet):
                        // select the new pin only after it is there.
                        self.finish(out, fx);
                        self.session.pin_strip_mut().select(id);
                        // The keyboard stays with the pane just pinned.
                        self.focus_pin(id, fx);
                    }
                }
            }
            UiAction::Unpin => {
                let selected = self.session.pin_strip().selected;
                if let Some(id) = selected {
                    self.unpin(id, fx);
                }
            }
            UiAction::PromotePin => {
                let selected = self.session.pin_strip().selected;
                if let (Some(id), Some(tab)) = (
                    selected.filter(|id| self.panes.contains_key(id)),
                    self.tab().and_then(|tab| tab.id),
                ) {
                    let op =
                        thegn_ui_core::session::SessionOp::PromotePinToCenter { pane: id, tab };
                    if let Some(out) = self.run_op(op) {
                        self.finish(out, fx);
                        self.focus_pane(id);
                        self.focus = Focus::Center;
                        self.input_chrome();
                    }
                }
            }
            UiAction::ToggleStrip => {
                if let Some(out) = self.run_op(thegn_ui_core::session::SessionOp::TogglePinStrip) {
                    self.finish(out, fx);
                    // A hidden strip's pin no longer has the keyboard.
                    if !self.session.model().pin_strip_visible && self.focused_pin.take().is_some()
                    {
                        let layout = self.layout();
                        let kept = self
                            .tab()
                            .map(|tab| tab.focus)
                            .filter(|id| layout.panes.iter().any(|pane| pane.id == *id));
                        if kept.is_some() {
                            // The tab's own focus is on screen: the keyboard returns to it.
                            self.input_chrome();
                        } else if let Some(visible) = layout.panes.first().map(|pane| pane.id) {
                            self.focus_pane(visible);
                        } else {
                            // No terminal is visible to receive input while the
                            // strip is hidden. Keep keyboard and paste off the
                            // hidden focused pane.
                            self.focus = Focus::Sidebar;
                        }
                    }
                    self.geometry();
                }
            }
            UiAction::GrowStrip | UiAction::ShrinkStrip => {
                let op = if action == UiAction::GrowStrip {
                    thegn_ui_core::session::SessionOp::GrowPinStrip
                } else {
                    thegn_ui_core::session::SessionOp::ShrinkPinStrip
                };
                if let Some(out) = self.run_op(op) {
                    self.finish(out, fx);
                    self.geometry();
                }
            }
            UiAction::SyncPanes => self.toggle_sync_panes(),
            UiAction::ToggleSidebar if self.is_narrow_with(Focus::Sidebar) => {
                self.narrow_toggle(Focus::Sidebar, fx)
            }
            UiAction::TogglePanel if self.is_narrow_with(Focus::Panel) => {
                self.narrow_toggle(Focus::Panel, fx)
            }
            UiAction::ToggleSidebar => {
                self.sidebar_visible = !self.sidebar_visible;
                if self.sidebar_visible {
                    self.motion.sidebar_shown(self.now);
                }
                if !self.sidebar_visible && self.focus == Focus::Sidebar {
                    self.focus = Focus::Center;
                }
                self.geometry();
            }
            UiAction::TogglePanel => {
                self.panel_visible = !self.panel_visible;
                if self.panel_visible {
                    self.motion.panel_shown(self.now);
                }
                self.geometry();
                self.sync_panel(fx);
            }
            UiAction::FocusPanel => self.focus_panel(fx),
            UiAction::FocusNextRegion => self.focus_region(true, fx),
            UiAction::FocusPrevRegion => self.focus_region(false, fx),
            UiAction::FocusSidebar => {
                if self.session.zoom() == Grow::Fullscreen {
                    // A fullscreen pane takes the window: the sidebar has no
                    // room, so the keyboard stays with the pane.
                    self.focus = Focus::Center;
                    self.input_chrome();
                    return;
                }
                if !self.sidebar_visible {
                    self.sidebar_visible = true;
                    self.geometry();
                }
                self.focus = Focus::Sidebar;
                if self.selected.is_none()
                    && let Some(r) = self.rows.first()
                {
                    let k = r.key.clone();
                    self.select(k, fx);
                }
                self.input_chrome();
            }
            UiAction::FocusCenter => {
                self.focus_visible_pane(fx);
            }
            UiAction::NextTab | UiAction::PrevTab => {
                let n = self.tabs.len();
                if n > 1 {
                    let i = if action == UiAction::NextTab {
                        (self.active + 1) % n
                    } else {
                        (self.active + n - 1) % n
                    };
                    self.switch_tab(i);
                }
            }
            UiAction::SwitchTab(i) => self.switch_tab(i),
            UiAction::CloseTab(i) => self.close_tab(i, fx),
            UiAction::CloseActiveTab => {
                let i = self.active;
                self.close_tab(i, fx);
            }
            UiAction::AttachSession(s) => self.attach(&s, false, fx),
            UiAction::CycleLatency => {
                fx.push(Effect::CycleLatency);
                self.damage.statusbar = true;
                self.urgent = true;
            }
            UiAction::ToggleRecorder => fx.push(Effect::ToggleRecorder),
            UiAction::SwitchFont => {
                // The installed fonts are scanned on first use, off the loop:
                // the picker opens on the bundled list at once and is
                // refreshed when the scan answers.
                if self.font_scan != FontScan::Done {
                    if self.font_scan == FontScan::Idle {
                        self.font_scan = FontScan::Requested;
                        fx.push(Effect::LoadSystemFonts);
                    }
                    self.font_picker_waiting = true;
                    self.notice = Some("loading installed fonts…".into());
                    self.damage.statusbar = true;
                }
                self.open_palette_with(self.font_picker_actions());
            }
            UiAction::SelectFont(name) => self.select_font(name, fx),
            UiAction::ToggleInteractive => self.toggle_interactive(fx),
            UiAction::FocusPane(m) | UiAction::NavPane(m) => self.move_focus(m),
            UiAction::Close => self.close_focused(fx),
            UiAction::NewPane => self.new_pane(fx),
            UiAction::Zoom => self.zoom(),
            UiAction::ResizePane(m) => self.resize_pane(m, fx),
            UiAction::SwapPane(m) => self.swap_pane(m, fx),
            UiAction::MoveTabLeft => self.move_tab(false, fx),
            UiAction::MoveTabRight => self.move_tab(true, fx),
            UiAction::MovePaneToPrevTab => self.move_pane_to_adjacent_tab(false, fx),
            UiAction::MovePaneToNextTab => self.move_pane_to_adjacent_tab(true, fx),
            UiAction::BreakPaneToTab => self.break_pane_to_tab(fx),
            UiAction::NextWorktree => self.step_worktree(true, fx),
            UiAction::PrevWorktree => self.step_worktree(false, fx),
            UiAction::SummonWorktree(n) => self.summon_worktree(n, fx),
            UiAction::NextProject => self.step_project(true, fx),
            UiAction::PrevProject => self.step_project(false, fx),
            UiAction::SummonProject(n) => self.summon_project(n, fx),
            UiAction::SummonPin(n) => self.summon_pin(n, fx),
            UiAction::Composite(actions) => {
                for action in actions {
                    self.dispatch(action, fx);
                }
            }
            UiAction::SwitchProject => self.open_palette_with(self.project_actions()),
            UiAction::GoProject(root) => {
                let first = self
                    .worktrees
                    .iter()
                    .filter(|w| w.repo_root == root)
                    .map(|w| w.path.clone())
                    .min();
                if let Some(path) = first {
                    self.show_worktree(&path, fx);
                }
            }
            UiAction::AttentionNext => self.attention_next(fx),
            UiAction::NewTerminal => self.new_terminal(fx),
            UiAction::ToggleRegion => self.toggle_region(fx),
            UiAction::ApplyLayout => self.open_palette_with(Self::layout_actions()),
            UiAction::LayoutPreset(name) => self.apply_layout(&name, fx),
            UiAction::ImportLayout => {
                self.layout_import = Some(self.now);
                fx.push(Effect::ReadClipboard);
            }
            UiAction::ExportLayout => self.export_layout(fx),
            UiAction::OpenLazygit => self.open_tool(ToolKind::Lazygit, fx),
            UiAction::OpenEditor => self.open_tool(ToolKind::Editor, fx),
            UiAction::ToggleFilesDrawer | UiAction::OpenYazi => self.toggle_files_drawer(fx),
            UiAction::CycleDrawer => self.cycle_drawer(fx),
            UiAction::PickDrawer => self.pick_drawer(fx),
            UiAction::SelectDrawer(occupant) => self.select_drawer(&occupant, fx),
            UiAction::SearchGlobal => self.open_pane_search(),
            UiAction::JumpToSearchHit {
                pane,
                line,
                from_tail,
            } => self.jump_to_search_hit(pane, &line, from_tail, fx),
            UiAction::EnterReplay => self.enter_replay(fx),
            UiAction::ExportCast => self.export_cast(),
            UiAction::Refresh => fx.push(Effect::Net(NetCmd::Refresh)),
            UiAction::Redraw => {
                self.damage.full = true;
                self.urgent = true;
            }
            UiAction::SwitchProfile => {
                #[cfg(target_arch = "wasm32")]
                self.native_action_unavailable(
                    "Profile switching requires the native desktop client.",
                );
                #[cfg(not(target_arch = "wasm32"))]
                self.open_palette_with(self.profile_actions.clone());
            }
            UiAction::SwitchProfileTo(name) => {
                if name == self.profile_current {
                    self.notice = Some(format!("Profile {name} is already active."));
                    self.input_chrome();
                } else {
                    fx.push(Effect::OpenProfile(name));
                }
            }
            UiAction::ToggleCorner => self.native_action_unavailable(
                "Corner video pins are unavailable in the native GUI; they require the TUI's local terminal graphics path.",
            ),
            UiAction::SetTheme(name) => match self.resolve_theme(&name) {
                Some(t) => {
                    self.theme = t;
                    self.geometry();
                }
                None => self.notice = Some(format!("no theme {name}")),
            },
            UiAction::Quit => fx.push(Effect::Quit),
            UiAction::Detach => {}
            UiAction::ZoomIn => self.set_mono_px(self.mono_px + 1.0, fx),
            UiAction::ZoomOut => self.set_mono_px(self.mono_px - 1.0, fx),
            UiAction::ZoomReset => self.set_mono_px(MONO_PX_DEFAULT, fx),
            UiAction::Paste if self.search.is_some() || self.palette.is_some() => {
                fx.push(Effect::ReadClipboard)
            }
            UiAction::Paste => {
                if self.terminal_visible_and_focused() {
                    fx.push(Effect::ReadClipboard);
                } else {
                    self.notice = Some("paste: focus an interactive pane first".into());
                    self.damage.statusbar = true;
                    self.urgent = true;
                }
            }
            UiAction::CopySelection => self.copy_selection(fx),
            UiAction::CopyPane => self.copy_pane(fx),
            UiAction::SearchPane => self.open_search(),
            UiAction::SearchFiles => {
                self.open_search_overlay(crate::surfaces::search::Mode::Search, fx)
            }
            UiAction::SearchReplaceOpen => {
                self.open_search_overlay(crate::surfaces::search::Mode::Replace, fx)
            }
            UiAction::LaunchMenu => self.open_launch_menu(fx),
            UiAction::CloseSearch => self.close_search(true),
            UiAction::SearchNext => self.search_step(thegn_term::select::SearchDirection::Forward),
            UiAction::SearchPrev => self.search_step(thegn_term::select::SearchDirection::Backward),
            UiAction::TogglePerfHud => {
                self.perf_hud = !self.perf_hud;
                self.damage.statusbar = true;
            }
            UiAction::ScrollTop => self.scroll_to_top(),
            UiAction::ScrollBottom => self.scroll_to_bottom(),
            UiAction::NewWorktree
            | UiAction::NewWorktreeFromTemplate
            | UiAction::BranchWorktree
            | UiAction::NewProject
            | UiAction::DeleteProject
            | UiAction::CloseWorktree
            | UiAction::MoveWorktreeToFolder
            | UiAction::MoveItemUp
            | UiAction::MoveItemDown
            | UiAction::RenameItem
            | UiAction::TogglePin
            | UiAction::SidebarFilter
            | UiAction::SidebarMenu
            | UiAction::CopyWorktreePath => self.dispatch_sidebar(action, fx),
            UiAction::ToggleKeyLock
            | UiAction::ScrollUp
            | UiAction::ScrollDown
            | UiAction::SidebarNarrower
            | UiAction::SidebarWider
            | UiAction::CycleTheme
            | UiAction::BackToSidebar
            | UiAction::Sidebar(_)
            | UiAction::Panel(_)
            | UiAction::PaletteNav(_) => self.dispatch_input(action, fx),
            // Handled by `tui_dispatch` before this match.
            UiAction::EnterTuiMode | UiAction::EnterTuiModeSession(_) | UiAction::LeaveTuiMode => {}
            UiAction::ToggleFit => {
                if let Some(id) = self.input_target_id()
                    && let Some(p) = self.panes.get_mut(&id)
                {
                    p.fit_grid = !p.fit_grid;
                    self.notice = Some(if p.interactive {
                        "fit applies to observer panes (interactive panes resize their PTY)".into()
                    } else if p.fit_grid {
                        "observer grid scaled to fit the pane".into()
                    } else {
                        "observer grid at full size (clipped)".into()
                    });
                    self.damage.panes.insert(id);
                    self.input_chrome();
                }
            }
        }
    }

    /// Surface a host-only action gap in the normal GUI status area instead of
    /// accepting a key or palette activation as a silent no-op.
    fn native_action_unavailable(&mut self, message: &str) {
        self.notice = Some(message.to_string());
        self.damage.statusbar = true;
        self.urgent = true;
    }

    fn toggle_interactive(&mut self, fx: &mut Vec<Effect>) {
        let Some(id) = self.input_target_id() else {
            return;
        };
        let fit = self.content_of(id).map(|c| self.fit(c));
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        let Some(session) = p.session.clone() else {
            return;
        };
        p.interactive = !p.interactive;
        let (rows, cols) = if p.interactive {
            let f = fit.unwrap_or((24, 80));
            p.sent = Some(f);
            f
        } else {
            p.sent = None;
            p.term.size()
        };
        let msg = if p.interactive {
            "interactive: keys and size now go to"
        } else {
            "observer: watching"
        };
        self.notice = Some(format!("{msg} {session}"));
        fx.push(Effect::Net(NetCmd::Attach {
            pane: id,
            term: p.term.clone(),
            session,
            interactive: p.interactive,
            rows,
            cols,
        }));
        self.input_chrome();
    }

    // ---- palette ----------------------------------------------------------

    fn open_palette(&mut self) {
        let mut all: Vec<UiAction> = vec![
            UiAction::NewSession,
            UiAction::SplitRight,
            UiAction::SplitDown,
            UiAction::ClosePane,
            UiAction::PinFocused,
            UiAction::PromotePin,
            UiAction::Unpin,
            UiAction::ToggleStrip,
            UiAction::GrowStrip,
            UiAction::ShrinkStrip,
            UiAction::CloseActiveTab,
            UiAction::ToggleSidebar,
            UiAction::TogglePanel,
            UiAction::FocusPanel,
            UiAction::SyncPanes,
            UiAction::TogglePerfHud,
            UiAction::ToggleRecorder,
            UiAction::MediaOpenPanel,
            UiAction::FocusSidebar,
            UiAction::NextTab,
            UiAction::PrevTab,
            UiAction::ToggleInteractive,
            UiAction::CycleLatency,
            UiAction::OpenHelp,
            UiAction::OpenSettings,
            UiAction::OpenKeymap,
            UiAction::OpenInbox,
            UiAction::OpenCi,
            UiAction::CiTrigger,
            UiAction::CiRerun,
            UiAction::CiCancel,
            UiAction::OpenPr,
            UiAction::OpenMergeQueue,
            UiAction::OpenPrQueue,
            UiAction::OpenUsage,
            UiAction::OpenMonitor,
            UiAction::OpenPipelineBoard,
            UiAction::OpenShares,
            UiAction::OpenPluginGallery,
            UiAction::OpenCalendar,
            UiAction::SetupWizard,
            UiAction::ThemeBuilderOpen,
            UiAction::ShowDiff,
            UiAction::Rollback,
            UiAction::GitFetch,
            UiAction::GitPull,
            UiAction::GitPush,
            UiAction::GitUnstageAll,
            UiAction::MediaPlayPause,
            UiAction::MediaNext,
            UiAction::MediaPrevious,
            UiAction::MediaShuffleToggle,
            UiAction::MediaLoopCycle,
            UiAction::MediaVolumeUp,
            UiAction::MediaVolumeDown,
            UiAction::MediaSeekForward,
            UiAction::MediaSeekBack,
            UiAction::MediaChapterNext,
            UiAction::MediaChapterPrev,
            UiAction::MediaFullscreen,
            UiAction::MediaSelectPlayer,
            UiAction::MediaSelectPlaylist,
            UiAction::ToggleAppKeys,
            UiAction::DismissToasts,
            UiAction::Paste,
            UiAction::CopySelection,
            UiAction::CopyPane,
            UiAction::SearchPane,
            UiAction::SearchGlobal,
            UiAction::SearchFiles,
            UiAction::SearchReplaceOpen,
            UiAction::LaunchMenu,
            UiAction::ScrollTop,
            UiAction::ScrollBottom,
            UiAction::ZoomIn,
            UiAction::ZoomOut,
            UiAction::ZoomReset,
            UiAction::ToggleFit,
            UiAction::Refresh,
            UiAction::Redraw,
            UiAction::SwitchProfile,
            UiAction::ToggleCorner,
            UiAction::Quit,
            UiAction::Detach,
            UiAction::ToggleKeyLock,
            UiAction::SetInputMode(crate::actions::InputMode::Normal),
            UiAction::SetInputMode(crate::actions::InputMode::VimNormal),
            UiAction::SetInputMode(crate::actions::InputMode::VimInsert),
            UiAction::SetInputMode(crate::actions::InputMode::Emacs),
            UiAction::ScrollUp,
            UiAction::ScrollDown,
            UiAction::SidebarNarrower,
            UiAction::SidebarWider,
            UiAction::CycleTheme,
            UiAction::SwitchFont,
            UiAction::FocusCenter,
            UiAction::Close,
            UiAction::NewPane,
            UiAction::Zoom,
            UiAction::MoveTabLeft,
            UiAction::MoveTabRight,
            UiAction::MovePaneToPrevTab,
            UiAction::MovePaneToNextTab,
            UiAction::BreakPaneToTab,
            UiAction::NextWorktree,
            UiAction::PrevWorktree,
            UiAction::NextProject,
            UiAction::PrevProject,
            UiAction::SwitchProject,
            UiAction::SwitchAccount,
            UiAction::SwitchBundle,
            UiAction::SwitchIdentity,
            UiAction::AttentionNext,
            UiAction::NewTerminal,
            UiAction::ToggleRegion,
            UiAction::ApplyLayout,
            UiAction::ImportLayout,
            UiAction::ExportLayout,
            UiAction::OpenLazygit,
            UiAction::OpenEditor,
            UiAction::ToggleFilesDrawer,
            UiAction::OpenYazi,
            UiAction::CycleDrawer,
            UiAction::PickDrawer,
            UiAction::SandboxProfile,
            UiAction::EnterReplay,
            UiAction::ExportCast,
            UiAction::QuitKill,
            UiAction::ForkSession,
            UiAction::MarkAllRead,
            UiAction::OpenInIde,
            UiAction::PasteRegister,
            UiAction::YankToRegister,
            UiAction::FocusNextRegion,
            UiAction::FocusPrevRegion,
            UiAction::WarmPoolIncrement,
            UiAction::WarmPoolDecrement,
            UiAction::OpenInfo,
            UiAction::InspectPlacement,
            UiAction::PrQueueAdd,
            UiAction::PrQueueRefresh,
        ];
        for m in [Move::Left, Move::Right, Move::Up, Move::Down] {
            all.push(UiAction::FocusPane(m));
            all.push(UiAction::ResizePane(m));
            all.push(UiAction::SwapPane(m));
        }
        all.extend(self.tui_palette_actions());
        all.extend(self.sidebar_palette_actions());
        for (i, _) in self.tabs.iter().enumerate() {
            all.push(UiAction::SwitchTab(i));
        }
        for s in &self.sessions {
            if s.exited_at_ms.is_none() {
                all.push(UiAction::AttachSession(s.id.clone()));
            }
        }
        for w in &self.worktrees {
            all.push(UiAction::NewSessionIn(w.path.clone()));
        }
        for t in self.theme_names() {
            all.push(UiAction::SetTheme(t));
        }
        self.open_palette_with(all);
    }

    /// The palette's entries for `switch-project`: one per project.
    fn project_actions(&self) -> Vec<UiAction> {
        let mut roots: Vec<String> = self.worktrees.iter().map(|w| w.repo_root.clone()).collect();
        roots.sort();
        roots.dedup();
        roots.into_iter().map(UiAction::GoProject).collect()
    }

    /// Open the palette over exactly `all`.
    fn open_palette_with(&mut self, all: Vec<UiAction>) {
        if self.pair.is_some() || self.dialog.is_some() {
            // A pending pairing question or a dialog stays on top.
            return;
        }
        let items: Vec<PaletteItem> = all
            .into_iter()
            .map(|a| {
                let label = match &a {
                    UiAction::SwitchTab(i) => {
                        let name = self
                            .tabs
                            .get(*i)
                            .and_then(|t| t.tree.pane_ids().first().copied())
                            .and_then(|p| self.panes.get(&p))
                            .map_or("", |p| p.label.as_str());
                        format!("Switch to tab {}: {name}", i + 1)
                    }
                    UiAction::AttachSession(id) => {
                        let label = self
                            .sessions
                            .iter()
                            .find(|s| &s.id == id)
                            .map(session_label)
                            .unwrap_or_default();
                        format!("Attach session: {label}")
                    }
                    UiAction::SwitchProfileTo(name) => {
                        if *name == self.profile_current {
                            format!("Profile: {name} ✓ (current)")
                        } else {
                            format!("Profile: {name}")
                        }
                    }
                    UiAction::SelectFont(name) if name == "DejaVu Sans Mono" => {
                        if name == &self.mono_family {
                            format!("Bundled font: {name} (current)")
                        } else {
                            format!("Bundled font: {name}")
                        }
                    }
                    UiAction::SelectFont(name) if name == &self.mono_family => {
                        format!("Current font: {name}")
                    }
                    other => other.label(),
                };
                PaletteItem {
                    hint: hints(self.bindings(), &a, IN_BROWSER, 2),
                    label,
                    search: a.search_terms(),
                    action: a,
                }
            })
            .collect();
        self.palette = Some(PaletteState {
            query: String::new(),
            items: items.clone(),
            all: items,
            selected: 0,
            top: 0,
            input: Default::default(),
            pane_search: None,
            caption: None,
        });
        self.motion.palette_opened(self.now);
        self.input_chrome();
    }

    fn refilter(&mut self) {
        if self
            .palette
            .as_ref()
            .is_some_and(|p| p.pane_search.is_some())
        {
            // Typing in the pane search arms one debounce deadline; the match
            // runs when it fires, over the text read when the search opened.
            self.arm_pane_search();
            self.input_chrome();
            return;
        }
        if let Some(p) = &mut self.palette {
            let mut scored: Vec<(i32, usize)> = p
                .all
                .iter()
                .enumerate()
                .filter_map(|(i, it)| {
                    // A row whose visible label matches ranks by the label
                    // alone; the hidden search terms, matched on their own so
                    // a query cannot straddle label and terms, only find rows
                    // the label misses.
                    fuzzy(&p.query, &it.label)
                        .or_else(|| fuzzy(&p.query, &it.search))
                        .map(|s| {
                            let safe_default =
                                matches!(&it.action, UiAction::GitPull | UiAction::GitPush);
                            (s - if safe_default { 10_000 } else { 0 }, i)
                        })
                })
                .collect();
            // Stable: equal scores keep the catalog order.
            scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
            p.items = scored.into_iter().map(|(_, i)| p.all[i].clone()).collect();
            p.selected = 0;
            p.top = 0;
        }
        self.input_chrome();
    }

    fn palette_move(&mut self, delta: isize) {
        // Rows that fit the window (fewer than PALETTE_VISIBLE in a short one).
        let vis = layout::palette_capacity(self.layout().window, self.scale);
        if let Some(p) = &mut self.palette {
            if p.items.is_empty() {
                return;
            }
            let n = p.items.len() as isize;
            p.selected = (p.selected as isize + delta).rem_euclid(n) as usize;
            if p.selected < p.top {
                p.top = p.selected;
            } else if p.selected >= p.top + vis {
                p.top = p.selected + 1 - vis;
            }
        }
        self.input_chrome();
    }

    fn palette_run(&mut self, index: Option<usize>, fx: &mut Vec<Effect>) {
        let Some(p) = self.palette.take() else { return };
        self.input_chrome();
        if let Some(item) = p.items.get(index.unwrap_or(p.selected)) {
            self.dispatch(item.action.clone(), fx);
        }
    }

    // ---- keys -------------------------------------------------------------

    /// Enter/click on a row: attach a session, fold/unfold a repo, select a
    /// worktree.
    fn activate_row(&mut self, i: usize, collapse_only: bool, fx: &mut Vec<Effect>) {
        let Some(row) = self.rows.get(i).cloned() else {
            return;
        };
        self.select(row.key.clone(), fx);
        match row.kind {
            RowKind::Worktree { path, .. } if !collapse_only => {
                self.explicit_wt = Some(path);
                self.sync_panel(fx);
            }
            RowKind::Session { id, .. } if !collapse_only => self.attach(&id, false, fx),
            RowKind::Folder {
                name, repo_root, ..
            } => self.toggle_folder(&repo_root, &name, collapse_only),
            RowKind::Repo { .. } => {
                if let RowKey::Repo(root) = &row.key {
                    let was = self.collapsed.contains(root);
                    if was && !collapse_only {
                        self.collapsed.remove(root);
                    } else if !was {
                        self.collapsed.insert(root.clone());
                    }
                    self.rebuild_rows();
                    self.urgent = true;
                }
            }
            _ => {}
        }
    }

    fn focused_content_rows(&self) -> u16 {
        let Some(id) = self.input_target_id() else {
            return 10;
        };
        self.content_of(id).map_or(10, |c| self.fit(c).0).max(1)
    }

    /// Scroll the focused pane's local view by `lines` (positive = back).
    fn scroll_focused(&mut self, lines: i32) {
        let Some(id) = self.input_target_id() else {
            return;
        };
        self.scroll_pane(id, lines);
    }

    /// Scroll a pane's local view by `lines` (positive = back in history).
    /// The emulator clamps to its history; `scrollback()` is the offset.
    fn scroll_pane(&mut self, id: PaneId, lines: i32) {
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        let offset = p.term.scroll_by(lines);
        if offset == p.scrolled {
            return;
        }
        p.scrolled = offset;
        self.damage.panes.insert(id);
        // The header shows "scrolled · N lines".
        self.damage.chrome = true;
        self.urgent = true;
    }

    fn modes(p: &Pane) -> TermModes {
        // TODO(thegn-term): `extended_keys` is tracked by the host's query
        // parser, not the emulator, so Shift+Enter is sent as plain Enter.
        p.term.modes()
    }

    /// Typed input (a key press or committed IME text) for the focused pane,
    /// mirrored to the tab's other interactive panes while sync is on.
    fn send_to_focused(&mut self, bytes: Vec<u8>, fx: &mut Vec<Effect>) {
        self.send_input(bytes, self.sync_panes, false, fx);
    }

    /// A paste for the focused pane only: never mirrored (see `app::sync_panes`).
    fn send_paste_to_focused(&mut self, text: &str, fx: &mut Vec<Effect>) {
        if self.sync_panes {
            self.notice = Some("sync panes: the paste went to the focused pane only".into());
            self.damage.statusbar = true;
        }
        self.send_input(text.as_bytes().to_vec(), false, true, fx);
    }

    fn send_input(&mut self, bytes: Vec<u8>, mirror: bool, paste: bool, fx: &mut Vec<Effect>) {
        // An empty paste still goes out: a bracketed-paste program sees the
        // bracket pair (some read it as "paste from the clipboard").
        if (bytes.is_empty() && !paste) || self.focus != Focus::Center {
            return;
        }
        let layout = self.layout();
        let visible: HashSet<PaneId> = layout.all_panes().map(|pane| pane.id).collect();
        let Some(focused) = self.input_target_id() else {
            return;
        };
        let tab_panes = self.tab().map_or_else(Vec::new, |tab| tab.tree.pane_ids());
        if !visible.contains(&focused) {
            return;
        }
        let interactive = |id: PaneId| self.panes.get(&id).is_some_and(|pane| pane.interactive);
        let ids = sync_panes::destinations(
            mirror,
            (focused, interactive(focused)),
            tab_panes
                .into_iter()
                .filter(|id| visible.contains(id))
                .map(|id| (id, interactive(id))),
        );
        let sent_any = !ids.is_empty();
        for id in ids {
            if let Some(p) = self.panes.get_mut(&id) {
                p.scroll_frac = 0.0;
                p.wheel_accum = 0.0;
                if p.scrolled > 0 {
                    p.term.scroll_reset();
                    p.scrolled = 0;
                    self.damage.panes.insert(id);
                }
                self.clear_selection(id);
            }
            fx.push(Effect::Net(if paste {
                NetCmd::Paste {
                    pane: id,
                    text: String::from_utf8_lossy(&bytes).into_owned(),
                }
            } else {
                NetCmd::Input {
                    pane: id,
                    bytes: bytes.clone(),
                }
            }));
            if !paste
                && let Some(p) = self.panes.get(&id)
                && p.term.predict_input(&bytes)
            {
                self.damage.panes.insert(id);
                self.urgent = true;
            }
        }
        if sent_any {
            self.blink_restart();
        }
    }

    /// Switch sync on for the shown tab, or off.
    fn toggle_sync_panes(&mut self) {
        if self.sync_scope.is_some() {
            self.end_sync_panes("sync panes off");
            return;
        }
        let scope = self.tab().and_then(|tab| {
            Some(sync_panes::Scope {
                tab: tab.id?,
                panes: tab.tree.pane_ids(),
            })
        });
        let Some(scope) = scope else {
            self.notice = Some("sync panes: open a tab with panes first".into());
            self.damage.statusbar = true;
            self.urgent = true;
            return;
        };
        self.sync_scope = Some(scope);
        self.sync_panes = true;
        self.notice = Some(
            "sync panes on: typing goes to every interactive pane in this tab (paste excluded)"
                .into(),
        );
        self.sync_changed();
    }

    fn end_sync_panes(&mut self, why: &str) {
        self.sync_scope = None;
        self.sync_panes = false;
        self.notice = Some(why.into());
        self.sync_changed();
    }

    fn sync_changed(&mut self) {
        self.damage.chrome = true;
        self.damage.statusbar = true;
        self.urgent = true;
    }

    /// After the tabs were rebuilt: sync ends if its tab is no longer shown or a
    /// pane joined it.
    pub(super) fn enforce_sync_scope(&mut self) {
        let Some(scope) = &self.sync_scope else {
            return;
        };
        let panes = self.tab().map(|t| t.tree.pane_ids()).unwrap_or_default();
        if let Err(ended) = sync_panes::check(scope, self.tab().and_then(|t| t.id), &panes) {
            self.end_sync_panes(ended.notice());
        }
    }

    // ---- pointer ----------------------------------------------------------

    fn hit(&self, x: f32, y: f32) -> (Hit, Layout) {
        if let Some(id) = self.tui_hit_pane() {
            // TUI mode: every point of the window is the TUI.
            return (Hit::Pane(id), self.layout());
        }
        hit::probe(self, x, y)
    }

    /// The hit map the view registers into while it paints (see [`crate::hit`]).
    pub fn hit_map(&self) -> SharedHitMap {
        self.hit_map.clone()
    }

    /// The element whose tooltip is showing, if any.
    pub fn tooltip(&self) -> Option<Hit> {
        self.tooltip.as_ref().filter(|t| t.shown).map(|t| t.hit)
    }

    /// Hovering a tooltip-bearing element arms a one-shot timer; leaving it
    /// (or pressing) cancels. Nothing is pending once it has fired.
    fn arm_tooltip(&mut self, h: Hit) {
        let was_shown = self.tooltip.as_ref().is_some_and(|t| t.shown);
        self.tooltip = h.has_tooltip().then(|| TooltipState {
            hit: h,
            due: self.now + TOOLTIP_DELAY,
            shown: false,
        });
        if was_shown {
            self.input_chrome();
        }
    }

    fn tooltip_deadline(&self) -> Option<Instant> {
        self.tooltip.as_ref().filter(|t| !t.shown).map(|t| t.due)
    }

    fn fire_tooltip(&mut self, now: Instant) {
        if let Some(t) = self.tooltip.as_mut()
            && !t.shown
            && t.due <= now
        {
            t.shown = true;
            self.input_chrome();
        }
    }

    fn set_pressed(&mut self, h: Hit) {
        if h != Hit::None && self.tooltip.take().is_some_and(|t| t.shown) {
            self.input_chrome();
        }
        let h = if h.has_press_feedback() { h } else { Hit::None };
        if self.pressed != h {
            self.pressed = h;
            self.input_chrome();
        }
    }

    fn cursor_for(&self, h: Hit) -> CursorKind {
        if let Some(d) = &self.drag {
            return match d {
                Drag::Sidebar | Drag::Panel => CursorKind::ColResize,
                Drag::Split(s) if s.dir == Dir::Row => CursorKind::ColResize,
                Drag::Split(_) => CursorKind::RowResize,
                Drag::Pane(_) | Drag::Local | Drag::Select(_) => CursorKind::Text,
                Drag::Scrollbar { .. } | Drag::Reorder => CursorKind::Default,
            };
        }
        match h {
            Hit::SidebarEdge | Hit::PanelEdge => CursorKind::ColResize,
            Hit::Splitter(i) => match self.layout().splitters.get(i).map(|s| s.dir) {
                Some(Dir::Row) => CursorKind::ColResize,
                _ => CursorKind::RowResize,
            },
            Hit::SidebarRow(_)
            | Hit::SidebarPlus(_)
            | Hit::Tab(_)
            | Hit::TabClose(_)
            | Hit::NewTab
            | Hit::PaletteItem(_)
            | Hit::DialogButton(_)
            | Hit::DialogItem(_)
            | Hit::MenuItem(_)
            | Hit::SidebarFilterClear
            | Hit::PaneMode(_)
            | Hit::PaneButton(..)
            | Hit::MastPalette
            | Hit::MastSidebar
            | Hit::MastPanel
            | Hit::MastTerminal
            | Hit::MastTui => CursorKind::Pointer,
            Hit::Pane(id) if self.panes.get(&id).is_some_and(|p| p.hover_link.is_some()) => {
                CursorKind::Pointer
            }
            Hit::Pane(_) => CursorKind::Text,
            Hit::DialogField(_) => CursorKind::Text,
            Hit::Surface(s) if s.is_text() => CursorKind::Text,
            Hit::Surface(s) if s.clickable() => CursorKind::Pointer,
            _ => CursorKind::Default,
        }
    }

    fn set_hover(&mut self, h: Hit) {
        if h == self.hover {
            return;
        }
        let zone = |h: Hit| match h {
            Hit::SidebarRow(_) | Hit::SidebarPlus(_) | Hit::SidebarFilterClear => 1,
            Hit::Tab(_)
            | Hit::TabClose(_)
            | Hit::NewTab
            | Hit::PaletteItem(_)
            | Hit::Splitter(_)
            | Hit::PaneMode(_)
            | Hit::PaneButton(..)
            | Hit::MastPalette
            | Hit::MastSidebar
            | Hit::MastPanel
            | Hit::MastTerminal
            | Hit::MastTui
            | Hit::Surface(_) => 2,
            _ => 0,
        };
        let (a, b) = (zone(self.hover), zone(h));
        let overlay = self.hover.is_overlay() || h.is_overlay();
        self.hover = h;
        self.surface_hover(h);
        self.arm_tooltip(h);
        if overlay || a == 2 || b == 2 {
            self.input_chrome();
        } else if a == 1 || b == 1 {
            self.input_sidebar();
        }
    }

    fn pane_cell(&self, l: &Layout, id: PaneId, x: f32, y: f32) -> Option<(u16, u16)> {
        let g = l.all_panes().find(|p| p.id == id)?;
        let p = self.panes.get(&id)?;
        let (rows, cols) = p.term.size();
        let (cw, ch) = (self.cell.0.max(1.0), self.cell.1.max(1.0));
        let cx = ((x - g.content.x) / cw).floor();
        let cy = ((y - g.content.y) / ch).floor();
        (cx >= 0.0 && cy >= 0.0 && cx < f32::from(cols) && cy < f32::from(rows))
            .then_some((cx as u16, cy as u16))
    }

    fn mouse_to_pane(&mut self, id: PaneId, kind: MouseKind, fx: &mut Vec<Effect>) {
        let Some(p) = self.panes.get(&id) else { return };
        if !p.interactive {
            return;
        }
        let Some((col, row)) = p.pointer else { return };
        let ev = MouseEvent {
            kind,
            col,
            row,
            mods: self.mods,
        };
        if let Some(b) = encode_mouse(ev, &Self::modes(p)) {
            fx.push(Effect::Net(NetCmd::Input { pane: id, bytes: b }));
        }
    }

    fn on_move(&mut self, x: f32, y: f32, fx: &mut Vec<Effect>) {
        self.pointer = (x, y);
        if self.pair.is_some() {
            self.pair_hover(x, y);
            return;
        }
        if self.overlay_move(x, y) {
            return;
        }
        match self.drag.clone() {
            Some(Drag::Reorder) => {
                self.drag_move(x, y);
                return;
            }
            Some(Drag::Sidebar) => {
                let left = layout::safe_area(self.size, self.insets).x;
                let w = ((x - left) / self.scale).clamp(layout::SIDEBAR_MIN, layout::SIDEBAR_MAX);
                if w != self.sidebar_w {
                    self.sidebar_w = w;
                    self.geometry();
                }
                return;
            }
            Some(Drag::Panel) => {
                let safe = layout::safe_area(self.size, self.insets);
                let w = ((safe.x + safe.w - x) / self.scale)
                    .clamp(layout::PANEL_MIN, layout::PANEL_MAX);
                if w != self.panel_w {
                    self.panel_w = w;
                    self.geometry();
                }
                return;
            }
            Some(Drag::Split(sp)) => {
                let pos = if sp.dir == Dir::Row { x } else { y };
                let pinned = self.session.pin_strip().panes.clone();
                if let Some(tree) = self.session.drag_tree()
                    && layout::drag_projected_splitter(tree, &pinned, &sp, pos)
                {
                    self.project();
                    self.geometry();
                }
                return;
            }
            Some(Drag::Local) => return,
            Some(Drag::Select(id)) => {
                self.select_drag(id, x, y);
                return;
            }
            Some(Drag::Scrollbar { pane, grab }) => {
                self.scrollbar_drag(pane, y, grab);
                return;
            }
            Some(Drag::Pane(id)) => {
                let l = self.layout();
                let cell = self.pane_cell(&l, id, x, y);
                if let Some(p) = self.panes.get_mut(&id)
                    && cell.is_some()
                    && cell != p.pointer
                {
                    p.pointer = cell;
                    let b = p.button.unwrap_or(MouseButton::Left);
                    self.mouse_to_pane(id, MouseKind::Drag(b), fx);
                }
                return;
            }
            None => {}
        }
        let (h, l) = self.hit(x, y);
        self.set_hover(h);
        if let Hit::Pane(id) = h {
            let cell = self.pane_cell(&l, id, x, y);
            if let Some(p) = self.panes.get_mut(&id)
                && cell != p.pointer
            {
                p.pointer = cell;
                if cell.is_some() {
                    self.mouse_to_pane(id, MouseKind::Move, fx);
                }
                self.update_link_hover(id, cell);
            }
        } else {
            self.clear_link_hover();
        }
    }

    fn on_button(&mut self, button: PointerButton, pressed: bool, fx: &mut Vec<Effect>) {
        let (x, y) = self.pointer;
        if self.pair.is_some() {
            if pressed {
                self.pair_press(button == PointerButton::Left, x, y, fx);
            }
            return;
        }
        if !pressed {
            match self.drag.take() {
                Some(Drag::Pane(id)) => {
                    let b = self.panes.get_mut(&id).and_then(|p| p.button.take());
                    if let Some(b) = b {
                        self.mouse_to_pane(id, MouseKind::Release(b), fx);
                    }
                }
                Some(Drag::Select(id)) => self.select_release(id, fx),
                Some(Drag::Reorder) => self.drag_release(fx),
                Some(Drag::Split(_)) => self.end_split_drag(fx),
                _ => {}
            }
            self.drag = None;
            self.set_pressed(Hit::None);
            let (h, _) = self.hit(x, y);
            self.set_hover(h);
            return;
        }
        if self.notice.take().is_some() {
            self.damage.statusbar = true;
        }
        let (h, l) = self.hit(x, y);
        if button == PointerButton::Left {
            self.set_pressed(h);
        }
        if self.overlay_press(h, button, fx) {
            return;
        }
        if self.surface_press(h, button, fx) {
            return;
        }
        match (h, button) {
            (Hit::PaletteItem(i), PointerButton::Left) => {
                let top = self.palette.as_ref().map_or(0, |p| p.top);
                self.palette_run(Some(top + i), fx);
            }
            (Hit::PaletteOutside, _) => self.dispatch(UiAction::ClosePalette, fx),
            (Hit::PaletteBox, _) => {}
            (Hit::SidebarEdge, PointerButton::Left) => self.drag = Some(Drag::Sidebar),
            (Hit::PanelEdge, PointerButton::Left) => self.drag = Some(Drag::Panel),
            (Hit::Splitter(i), PointerButton::Left) => {
                self.drag = l.splitters.get(i).cloned().map(Drag::Split);
                if self.drag.is_some() {
                    self.begin_split_drag();
                }
            }
            (Hit::SidebarRow(i), PointerButton::Left) => {
                self.focus = Focus::Sidebar;
                self.activate_row(i, false, fx);
                self.drag_arm(i, y);
                self.input_chrome();
            }
            (Hit::SidebarRow(i), PointerButton::Right) => self.open_row_menu(i, (x, y), fx),
            (Hit::SidebarFilterClear, PointerButton::Left) => self.clear_filter(fx),
            (Hit::SidebarHeader, PointerButton::Left) if self.filter_active() => {
                self.start_filter()
            }
            (Hit::SidebarPlus(i), PointerButton::Left) => {
                if let Some(RowKind::Worktree { path, .. }) =
                    self.rows.get(i).map(|r| r.kind.clone())
                {
                    self.open_shell(Some(path), None, fx);
                }
            }
            (Hit::Tab(i), PointerButton::Left) => {
                self.switch_tab(i);
                self.focus_visible_pane(fx);
            }
            (Hit::Tab(i), PointerButton::Middle) | (Hit::TabClose(i), PointerButton::Left) => {
                self.close_tab(i, fx)
            }
            (Hit::NewTab, PointerButton::Left) => self.dispatch(UiAction::NewSession, fx),
            (Hit::PaneHeader(id), PointerButton::Middle) => self.close_pane(id, fx),
            (Hit::MastPalette, PointerButton::Left) => self.dispatch(UiAction::OpenPalette, fx),
            (Hit::MastSidebar, PointerButton::Left) => self.dispatch(UiAction::ToggleSidebar, fx),
            (Hit::MastPanel, PointerButton::Left) => self.dispatch(UiAction::TogglePanel, fx),
            (Hit::MastTerminal, PointerButton::Left) => self.narrow_return(),
            (Hit::MastTui, PointerButton::Left) => self.dispatch(UiAction::EnterTuiMode, fx),
            (Hit::PaneMode(id), PointerButton::Left) => {
                self.focus_pane(id);
                self.dispatch(UiAction::ToggleInteractive, fx);
            }
            (Hit::PinPane(id), PointerButton::Left) => {
                self.session.pin_strip_mut().select(id);
                self.focus_pin(id, fx);
                self.input_chrome();
            }
            (Hit::PaneButton(id, b), PointerButton::Left) => {
                self.focus_pane(id);
                let a = match b {
                    PaneButton::SplitRight => UiAction::SplitRight,
                    PaneButton::SplitDown => UiAction::SplitDown,
                    PaneButton::Close => UiAction::ClosePane,
                    PaneButton::Fit => UiAction::ToggleFit,
                    // A narrow header's collapsed toolbar: the palette lists the pane actions.
                    PaneButton::Overflow => UiAction::OpenPalette,
                };
                self.dispatch(a, fx);
            }
            (Hit::Pane(id) | Hit::PaneHeader(id), _) => {
                let focus_click = self.input_target_id() != Some(id) || self.focus != Focus::Center;
                if self.session.pin_strip().panes.contains(&id) {
                    self.session.pin_strip_mut().select(id);
                    self.focus_pin(id, fx);
                    self.input_chrome();
                } else if focus_click {
                    self.focus_pane(id);
                }
                if matches!(h, Hit::Pane(_)) {
                    self.press_pane(id, button, focus_click, x, y, fx);
                }
            }
            _ => {}
        }
        let want = self.cursor_for(self.hover);
        if want != self.cursor {
            self.cursor = want;
            fx.push(Effect::Cursor(want));
        }
    }

    /// The long press may have opened a menu under the finger, and a button
    /// must not fire because a hold slid off it: only drag targets are pressed.
    fn on_touch_drag_start(&mut self, x: f32, y: f32, fx: &mut Vec<Effect>) {
        self.on_move(x, y, fx);
        if self.pair.is_some() || self.overlay_open() {
            return;
        }
        let (h, _) = self.hit(x, y);
        if matches!(
            h,
            Hit::Pane(_) | Hit::Splitter(_) | Hit::SidebarEdge | Hit::PanelEdge
        ) {
            self.on_button(PointerButton::Left, true, fx);
        }
    }

    fn on_wheel(&mut self, _dx: f32, dy: f32, pixels: bool, fx: &mut Vec<Effect>) {
        self.on_wheel_at(None, _dx, dy, pixels, fx);
    }

    fn on_wheel_at(
        &mut self,
        location: Option<(f32, f32)>,
        _dx: f32,
        dy: f32,
        pixels: bool,
        fx: &mut Vec<Effect>,
    ) {
        if self.pair.is_some() {
            // The pairing text scrolls above its pinned buttons in a short window.
            self.pair_scroll(
                -dy * if pixels {
                    1.0
                } else {
                    self.cell.1.max(1.0) * 3.0
                },
            );
            return;
        }
        if self.overlay_wheel(dy) {
            return;
        }
        if self.surface_wheel(dy, pixels, fx) {
            return;
        }
        let (x, y) = location.unwrap_or(self.pointer);
        let (h, _) = self.hit(x, y);
        let lines = if pixels {
            dy / self.cell.1.max(1.0)
        } else {
            dy * WHEEL_LINES
        };
        match h {
            Hit::SidebarRow(_) | Hit::SidebarPlus(_) | Hit::SidebarEmpty | Hit::SidebarHeader => {
                let max = self.max_scroll();
                if pixels {
                    // Touchpads already deliver smooth deltas: follow them 1:1.
                    self.scroll_target = (self.scroll_target - dy).clamp(0.0, max);
                    self.scroll = self.scroll_target;
                    self.input_sidebar();
                } else {
                    // A wheel notch animates (paced like output, see `step_animation`).
                    let step = layout::row_height(&RowKind::Session {
                        id: String::new(),
                        label: String::new(),
                        state: crate::model::SessionState::Live,
                        worktree: None,
                    }) * self.scale
                        * WHEEL_LINES;
                    self.scroll_target = (self.scroll_target - dy * step).clamp(0.0, max);
                    self.damage.sidebar = true;
                    self.urgent = true;
                }
            }
            Hit::PaletteItem(_) | Hit::PaletteBox => {
                if lines.abs() >= 0.5 {
                    self.palette_move(if lines > 0.0 { -1 } else { 1 });
                }
            }
            Hit::Pane(id) => self.wheel_pane(id, lines, x, y, fx),
            Hit::Panel => self.scroll_panel(if pixels {
                dy
            } else {
                dy * self.cell.1.max(1.0) * WHEEL_LINES
            }),
            Hit::Surface(s) if panel_focus::item_of_hit(s).is_some() => {
                self.scroll_panel(if pixels {
                    dy
                } else {
                    dy * self.cell.1.max(1.0) * WHEEL_LINES
                });
            }
            _ => {}
        }
    }
}

mod bindings_ops;
pub mod blink;
mod calendar_ops;
mod ci_ops;
pub mod dialog;
mod diff_git;
mod diff_keys;
pub mod drawer_ops;
mod git_ops;
mod info_ops;
pub mod input;
mod launch_menu;
pub mod layout_restore;
pub mod links;
mod locala_lifecycle;
pub mod menu;
pub mod motion;
pub mod net_hooks;
pub mod outcome;
pub mod overlay_data;
pub mod pair;
mod pane_search_ops;
pub mod panel_focus;
pub mod panel_git;
pub mod panel_scroll;
pub mod pin_strip;
mod pipeline_ops;
mod registers_ops;
mod replay_ops;
pub mod reqs;
mod review_ops;
pub mod scroll;
pub mod search;
mod search_global;
pub mod selection;
pub mod session;
mod session_actions;
mod session_app;
pub mod sidebar_ops;
mod surfaces_app;
pub mod sync_panes;
pub mod theme_builder_ops;
pub mod tui_mode;
pub mod view_store;

#[cfg(test)]
mod p2_tests;
#[cfg(test)]
mod terminal_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod typing_tests;
