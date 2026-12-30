//! In-process chrome: the four surfaces (tabbar, sidebar, panel, statusbar)
//! drawn natively into the back-buffer `Surface` around the center pane. No
//! WASM, no plugin hop, no broadcast — widgets read state directly and draw cells.
//! This replaces the four zellij plugins.

use std::fmt::Write as _;
use termwiz::cell::AttributeChange;
use termwiz::color::{ColorAttribute, SrgbaTuple};
use termwiz::surface::{Change, Position, Surface};

use crate::compositor::{Rect, compose_pane};
use crate::emulator::PaneEmulator;
use crate::spawn_progress::SpawnBlock;
use finl_unicode::grapheme_clusters::Graphemes;
use thegn_core::theme;
use unicode_width::UnicodeWidthStr;

// The masthead (top bar) layout + hit-test spans live in the `masthead` sibling
// module (seg-layer, mirrors the statusbar); re-exported so callers that reach
// for `chrome::masthead_item_spans` keep resolving.
pub use crate::masthead::masthead_item_spans;

/// The resolved chrome palette. A process-global because every draw helper
/// needs it and threading it through each call would touch every signature;
/// the event loop writes it (startup + config reload), render-time code only
/// reads. Defaults match the built-in storm-blue theme.
static PALETTE: std::sync::LazyLock<std::sync::RwLock<theme::Palette>> =
    std::sync::LazyLock::new(|| std::sync::RwLock::new(theme::Palette::default()));

/// Every slot pre-resolved to a termwiz color, rebuilt on [`set_palette`].
/// [`col`] is called thousands of times per Full frame (per row / per seg
/// across the whole chrome); resolving used to split the live palette's
/// `"r;g;b"` string and run three integer parses on every call.
static RESOLVED: std::sync::LazyLock<std::sync::RwLock<[ColorAttribute; S::COUNT]>> =
    std::sync::LazyLock::new(|| std::sync::RwLock::new(resolve_slots(&theme::Palette::default())));

#[cfg(test)]
thread_local! {
    /// A renderer-test palette isolated to the current thread. Unlike
    /// `set_palette`, this cannot affect parallel tests or live readers.
    static TEST_PALETTE: std::cell::RefCell<
        Option<(theme::Palette, [ColorAttribute; S::COUNT])>
    > = const { std::cell::RefCell::new(None) };
}

/// The shipped network icon is the sentinel for automatic medium selection.
/// Resolve it once so rendering the network widget does not build a full
/// `StatsConfig` on every frame.
static DEFAULT_NET_ICON: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| thegn_core::config::StatsConfig::default().net_icon);

#[cfg(test)]
thread_local! {
    /// Per-thread counts of the two layout passes a frame must run only once:
    /// tab-chip layouts and statusbar right-cluster builds.
    static TAB_CHIP_LAYOUTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static STATUSBAR_ITEM_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn resolve_slots(p: &theme::Palette) -> [ColorAttribute; S::COUNT] {
    S::ALL.map(|s| theme_color(slot_rgb(p, s)))
}

/// Install the resolved palette (startup and live config reload).
pub fn set_palette(p: theme::Palette) {
    let resolved = resolve_slots(&p);
    if let Ok(mut g) = PALETTE.write() {
        *g = p;
    }
    if let Ok(mut g) = RESOLVED.write() {
        *g = resolved;
    }
    PALETTE_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Release);
}

/// Snapshot the palette currently used by chrome.
pub fn palette_snapshot() -> theme::Palette {
    #[cfg(test)]
    if let Some(palette) =
        TEST_PALETTE.with(|slot| slot.borrow().as_ref().map(|(palette, _)| palette.clone()))
    {
        return palette;
    }
    PALETTE.read().expect("palette lock").clone()
}

static PALETTE_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Monotonic version of the palette installed for chrome and embedded apps.
pub fn palette_generation() -> u64 {
    PALETTE_GENERATION.load(std::sync::atomic::Ordering::Acquire)
}

/// Shared slot vocabulary; this frontend keeps the historical short alias.
pub use thegn_core::theme::PaletteSlot as S;

/// The "R;G;B" fragment for a slot within a palette (shared by [`col`] and
/// the seg layer's one-lock-per-line resolution).
pub fn slot_rgb(p: &theme::Palette, s: S) -> &str {
    p.slot(s)
}

/// Resolve a palette slot to a termwiz color — an array index into the
/// pre-resolved cache (rebuilt by [`set_palette`]), not a string parse.
pub fn col(s: S) -> ColorAttribute {
    #[cfg(test)]
    if let Some(color) = TEST_PALETTE.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|(_, resolved)| resolved[s as usize])
    }) {
        return color;
    }
    RESOLVED.read().expect("palette lock")[s as usize]
}

/// Run a renderer test against a palette scoped to this thread.
#[cfg(test)]
pub(crate) fn with_test_palette<R>(palette: theme::Palette, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<(theme::Palette, [ColorAttribute; S::COUNT])>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_PALETTE.with(|slot| {
                slot.replace(self.0.take());
            });
        }
    }

    let resolved = resolve_slots(&palette);
    let previous = TEST_PALETTE.with(|slot| slot.replace(Some((palette, resolved))));
    let _restore = Restore(previous);
    f()
}

/// A palette slot as an sRGB triple, for the callers that must *compute* with
/// a color — swap it, blend it, compare it — rather than just emit it.
/// [`col`]'s `ColorAttribute` is opaque once resolved, so those callers would
/// otherwise have to carry their own literals past the chokepoint.
pub fn col_rgb(s: S) -> (u8, u8, u8) {
    with_palette(|p| {
        let mut it = slot_rgb(p, s)
            .split(';')
            .filter_map(|n| n.trim().parse::<u8>().ok());
        (
            it.next().unwrap_or(0),
            it.next().unwrap_or(0),
            it.next().unwrap_or(0),
        )
    })
}

/// Run `f` with the live palette borrowed (one lock acquisition for a whole
/// line/frame of seg resolution).
pub fn with_palette<R>(f: impl FnOnce(&theme::Palette) -> R) -> R {
    #[cfg(test)]
    if TEST_PALETTE.with(|slot| slot.borrow().is_some()) {
        return TEST_PALETTE.with(|slot| {
            let palette = slot.borrow();
            f(&palette.as_ref().expect("test palette checked").0)
        });
    }
    let p = PALETTE.read().expect("palette lock");
    f(&p)
}

/// The focus color's "R;G;B" fragment (for `theme::blend` tints).
pub fn focus_rgb() -> String {
    #[cfg(test)]
    if let Some(value) = TEST_PALETTE.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|(palette, _)| palette.focus.clone())
    }) {
        return value;
    }
    PALETTE.read().expect("palette lock").focus.clone()
}

/// The panel surface's "R;G;B" fragment (the base for tints on chrome zones).
pub fn panel_rgb() -> String {
    #[cfg(test)]
    if let Some(value) = TEST_PALETTE.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|(palette, _)| palette.panel.clone())
    }) {
        return value;
    }
    PALETTE.read().expect("palette lock").panel.clone()
}

/// Parse a theme `"r;g;b"` triple into a termwiz color.
pub fn theme_color(triple: &str) -> ColorAttribute {
    let mut it = triple
        .split(';')
        .filter_map(|s| s.trim().parse::<u8>().ok());
    match (it.next(), it.next(), it.next()) {
        (Some(r), Some(g), Some(b)) => ColorAttribute::TrueColorWithDefaultFallback(SrgbaTuple(
            r as f32 / 255.0,
            g as f32 / 255.0,
            b as f32 / 255.0,
            1.0,
        )),
        _ => ColorAttribute::Default,
    }
}

/// As [`draw_text`], in bold (section titles, headers).
pub fn draw_text_bold(
    surface: &mut Surface,
    x: usize,
    y: usize,
    text: &str,
    fg: ColorAttribute,
    bg: ColorAttribute,
    max_cols: usize,
) {
    surface.add_change(Change::CursorPosition {
        x: Position::Absolute(x),
        y: Position::Absolute(y),
    });
    surface.add_change(Change::Attribute(AttributeChange::Foreground(fg)));
    surface.add_change(Change::Attribute(AttributeChange::Background(bg)));
    surface.add_change(Change::Attribute(AttributeChange::Intensity(
        termwiz::cell::Intensity::Bold,
    )));
    let safe_text = crate::chrome_text::chrome_safe_text(text);
    let clipped: String = crate::chrome_text::take_painted_cols(&safe_text, max_cols).to_string();
    surface.add_change(Change::Text(clipped));
    surface.add_change(Change::Attribute(AttributeChange::Intensity(
        termwiz::cell::Intensity::Normal,
    )));
}

/// Write `text` at `(x, y)`, clipped to `max_cols`, with the given colors. Does
/// not fill beyond the text — use [`fill`] first for a solid background.
pub fn draw_text(
    surface: &mut Surface,
    x: usize,
    y: usize,
    text: &str,
    fg: ColorAttribute,
    bg: ColorAttribute,
    max_cols: usize,
) {
    surface.add_change(Change::CursorPosition {
        x: Position::Absolute(x),
        y: Position::Absolute(y),
    });
    surface.add_change(Change::Attribute(AttributeChange::Foreground(fg)));
    surface.add_change(Change::Attribute(AttributeChange::Background(bg)));
    let safe_text = crate::chrome_text::chrome_safe_text(text);
    let clipped: String = crate::chrome_text::take_painted_cols(&safe_text, max_cols).to_string();
    surface.add_change(Change::Text(clipped));
}

/// Draw a transport-neutral plugin [`View`](thegn_core::plugin_api::View)
/// into a host-owned surface rect.
/// Plugins supply semantic roles only; this function resolves them against the
/// current thegn theme/accent and clips to the host-owned slot.
///
/// Wired into the live chrome by [`draw_statusbar`], which renders every
/// `StatusBarSegment` view from [`FrameModel::plugin_segments`].
pub fn draw_plugin_view(
    surface: &mut Surface,
    rect: Rect,
    view: &thegn_core::plugin_api::View,
    accent_rgb: &str,
) {
    if rect.rows == 0 || rect.cols == 0 {
        return;
    }
    fill(surface, rect, col(S::Bg1));
    let mut x = rect.x;
    let max_x = rect.x + rect.cols;
    for span in &view.spans {
        if x >= max_x {
            break;
        }
        let fg = plugin_span_color(span, accent_rgb);
        let bg = col(S::Bg1);
        let max_cols = max_x.saturating_sub(x);
        // Measure the text as painted: sanitization replaces zero-width and
        // bidi controls, and the surface reserves one cell for standalone
        // zero-width graphemes. Raw display width can let the next span
        // overwrite this one's tail.
        let safe = crate::chrome_text::chrome_safe_text(&span.text);
        let clipped = crate::chrome_text::take_painted_cols(&safe, max_cols);
        draw_text(surface, x, rect.y, clipped, fg, bg, max_cols);
        x += crate::chrome_text::painted_cells(clipped);
    }
}

/// Map a plugin span slot name (see `SPAN_SLOTS`) to a host foreground slot.
/// Unknown names map to `None`, which the caller treats as the role fallback.
fn plugin_span_slot(name: &str) -> Option<S> {
    if thegn_core::plugin_api::SPAN_SLOTS.contains(&name) {
        S::from_label(name)
    } else {
        None
    }
}

/// Foreground color for one plugin span. A known slot resolves through the
/// live palette, so it follows theme reloads and light/dark switches. A slot
/// that resolves to the surface background would make the text invisible, so
/// it falls back to the role color, as do unknown slots and spans with no slot.
fn plugin_span_color(span: &thegn_core::plugin_api::Span, accent_rgb: &str) -> ColorAttribute {
    let role_color = || plugin_role_color(span.role, accent_rgb);
    let Some(slot) = span.slot.as_deref().and_then(plugin_span_slot) else {
        return role_color();
    };
    let same_as_surface = with_palette(|p| slot_rgb(p, slot) == slot_rgb(p, S::Bg1));
    if same_as_surface {
        return role_color();
    }
    if slot == S::Accent {
        theme_color(accent_rgb)
    } else {
        col(slot)
    }
}

fn plugin_role_color(role: thegn_core::plugin_api::StyleRole, accent_rgb: &str) -> ColorAttribute {
    use thegn_core::plugin_api::StyleRole;
    match role {
        StyleRole::Default => col(S::Text),
        StyleRole::Accent => theme_color(accent_rgb),
        StyleRole::Warning => theme_color(theme::AMBER),
        StyleRole::Error => theme_color(theme::RED),
        StyleRole::Faint => col(S::Faint),
    }
}

/// Clear the logical back-buffer before composing a new frame. This is not a
/// physical terminal clear: `BufferedTerminal` still diffs this logical state
/// against its prior frame and emits only changed cells.
pub fn clear_frame(surface: &mut Surface) {
    surface.add_change(Change::ClearScreen(col(S::Bg0)));
}

/// Fill `rect` with spaces on `bg` (a solid background block).
pub fn fill(surface: &mut Surface, rect: Rect, bg: ColorAttribute) {
    let row = " ".repeat(rect.cols);
    for r in 0..rect.rows {
        surface.add_change(Change::CursorPosition {
            x: Position::Absolute(rect.x),
            y: Position::Absolute(rect.y + r),
        });
        surface.add_change(Change::Attribute(AttributeChange::Background(bg)));
        surface.add_change(Change::Attribute(AttributeChange::Foreground(
            ColorAttribute::Default,
        )));
        surface.add_change(Change::Text(row.clone()));
    }
}

/// The state of the always-on daemon indicator (far-right statusbar chip). One
/// glyph, no word — see `statusbar_badges::push_daemon_chip`. Computed each
/// frame from the cached [`DaemonStatus`] + whether the focused pane is
/// daemon-backed (`handlers::status::daemon_chip_state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DaemonChipState {
    /// The focused pane runs inline; quitting the UI ends it. Plain default.
    #[default]
    NonPersist,
    /// The focused pane is daemon-backed — quit detaches, relaunch reattaches.
    Persist,
    /// This instance's daemon is serving remote thin clients (`thegn serve`).
    Server,
    /// This instance is attached to a *remote* pane daemon (remote backend).
    Client,
    /// The daemon this instance expects is registered but its heartbeat has gone
    /// stale (crashed or wedged) — an error, not an unremarkable stale value.
    /// The sessions view distinguishes an unreachable daemon from a live one.
    Error,
}

/// A cached, render-side view of the pane daemon this instance talks to,
/// refreshed off-loop (never a DB read on the loop) and delivered like any
/// other hydration producer. Feeds the far-right status chip's state and the
/// expanded status modal's identity/health block.
///
/// This is the **registry row**, and nothing more. Session counts deliberately
/// do NOT live here: they were once derived from the lease table, which only
/// records *detached* sessions, so an actively-served daemon reported zero. The
/// daemon's in-memory registry is the source of truth and arrives over the
/// shared sessions view stream.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DaemonStatus {
    /// True once a daemon row has been resolved (else the modal shows a hint).
    pub present: bool,
    /// The daemon process PID.
    pub pid: Option<u32>,
    /// The daemon's reported `CARGO_PKG_VERSION`.
    pub version: String,
    /// Hostname the daemon runs on.
    pub hostname: String,
    /// Unix socket path / named-pipe endpoint the daemon binds.
    pub endpoint: String,
    /// `host:port` when the daemon is serving remote thin clients, else empty.
    pub tcp_addr: String,
    /// Canonical client-facing HTTP(S) origin after advertise overrides.
    pub control_origin: String,
    /// Daemon start time (Unix ms), for the uptime line.
    pub started_at_ms: i64,
    /// Last registry heartbeat (Unix ms). Age against `now` is the daemon's
    /// liveness signal — stale beyond `DAEMON_HEARTBEAT_TTL_MS`.
    pub heartbeat_at: i64,
    /// A daemon row for this scope exists but its heartbeat is past the TTL — a
    /// crashed or wedged daemon. Drives the chip's error state. Distinct from
    /// `present` (a *live* daemon): a stale row sets `stale` with `present` false.
    pub stale: bool,
    /// The daemon's registry id (its own random handle, distinct from the PID).
    pub daemon_id: String,
    /// Scope key: the canonicalized state dir this daemon serves.
    pub scope: String,
    /// True when this instance reaches the daemon over a *remote* transport
    /// (drives the `Client` chip state).
    pub remote: bool,
}

/// Renderer-neutral projection of the selected live frontend preview target.
/// The host supervisor owns lifecycle; chrome and panel code only paint this
/// memory-only snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewView {
    pub worktree: String,
    pub port: u16,
    pub url: String,
    pub source: thegn_core::preview::PortHintSource,
    pub status: thegn_core::preview::PreviewStatus,
}

/// Hydration's typed view of the shared state database. Schema refusal is
/// durable loop-owned state: it is deliberately not a transient status string,
/// because acting on a model produced by an older schema reader is unsafe.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum StateDbAvailability {
    #[default]
    Available,
    SchemaRefused {
        observed: i64,
        build: i64,
    },
    /// An older thegn daemon still holds the database on the old schema, so this
    /// build cannot migrate it until that daemon is stopped.
    OldDaemonRunning,
    Unavailable {
        detail: String,
    },
}

impl StateDbAvailability {
    pub fn schema_refused(&self) -> bool {
        matches!(self, Self::SchemaRefused { .. } | Self::OldDaemonRunning)
    }

    pub fn mutations_allowed(&self) -> bool {
        !self.schema_refused()
    }

    pub fn banner(&self) -> Option<String> {
        let (observed, build) = match self {
            Self::SchemaRefused { observed, build } => (*observed, *build),
            Self::OldDaemonRunning => return Some(crate::stale_daemon::banner()),
            _ => return None,
        };
        Some(format!(
            "DB REFUSED: disk v{observed} > build v{build}; rebuild/reinstall + restart host/daemon"
        ))
    }
}

/// What the chrome needs to paint a frame. Populated from session state + DB +
/// git by the host; kept renderer-agnostic so it's unit-testable.
#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub struct FrameModel {
    /// Typed state-DB availability from the most recent hydration attempt.
    /// A schema refusal remains on the last known-good model until a compatible
    /// hydration succeeds, and drives the persistent status-bar warning.
    pub state_db: StateDbAvailability,
    /// Persistent configuration-admission warning (a failing reload keeping
    /// the last generation display-only, or a host-less generation). Loop
    /// owned: set from `config_startup::banner`, carried across hydration.
    pub config_banner: Option<String>,
    /// The active worktree group's name ("app/feat") — the tabbar's left label.
    pub worktree: String,
    /// App-wide network connectivity (from [`thegn_core::connectivity`]). Drives
    /// the offline statusbar chip; refreshed each hydrate.
    pub connectivity: thegn_core::connectivity::Connectivity,
    /// The active worktree's tab chip titles (tabs live WITHIN a worktree).
    pub tabs: Vec<String>,
    /// Index of the active chip in `tabs`.
    pub active_tab: usize,
    /// The structured workspace tree. Replaces the old flat `Vec<String>`:
    /// rows carry kind/depth/status so the renderer composes glyphs itself.
    pub sidebar_rows: Vec<crate::sidebar::SidebarRow>,
    /// Selection cursor: an index into the *visible* rows of `sidebar_rows`.
    pub sidebar_selected: usize,
    /// True when the sidebar currently owns keyboard focus (drives the
    /// focus indicator in [`crate::sidebar_view::draw_sidebar`]; the
    /// Alt/Ctrl+1..9 quick-jump digits are painted only while focused — the
    /// gutter itself is always reserved so rows don't shift on focus).
    pub sidebar_focused: bool,
    /// Active fuzzy-filter query echoed in the header (empty = none).
    pub sidebar_filter: String,
    /// True while the filter input sub-mode is capturing keystrokes.
    pub sidebar_filtering: bool,
    /// The current sort mode, shown in the header.
    pub sidebar_sort: crate::sidebar::SortMode,
    /// True while the sort keys are held — the order will not move under the
    /// cursor (see `crate::sidebar_freeze`). Renders as the header chip's
    /// `hold` mark. Mirrored from `SidebarState`, so it is loop-owned like
    /// `sidebar_focused` and deliberately outside hydration equality.
    pub sidebar_sort_frozen: bool,
    /// True in the flat cross-workspace layout (`g`). Renders as the header's
    /// clickable layout chip. Mirrored from `SidebarState` like
    /// `sidebar_sort_frozen`, so loop-owned and outside hydration equality.
    pub sidebar_flat: bool,
    /// Row indices (into the visible list) that are multi-selected.
    pub sidebar_marked: std::collections::HashSet<usize>,
    /// When `Some`, an open row context menu: (anchor visible-row index,
    /// entries, menu cursor).
    pub sidebar_menu: Option<crate::sidebar_view::RowMenu>,
    /// Top visible-row index of the scroll window (clamped by `build_sidebar`
    /// so the cursor stays in view). Mirrors `SidebarState::scroll`.
    pub sidebar_scroll: usize,
    /// True when the sidebar is in its slim collapsed rail mode (activity dots
    /// + initials only); false renders the full panel.
    pub sidebar_rail: bool,
    /// The sidebar's display mode (`Full` / `Rail` / `Hidden`). `sidebar_rail`
    /// stays for its many readers; this adds the `Hidden` case the masthead's
    /// hidden-sidebar chip needs. Defaults to `Full`.
    pub sidebar_mode: crate::layout::SidebarMode,
    /// Resolved worktree-row display options (from `[ui]` config): which right-
    /// cluster fields show, the focused-detail policy, and icon overrides.
    pub sidebar_display: crate::sidebar_view::SidebarDisplay,
    /// Live sidebar drag feedback (source lift + drop affordance). Mouse-
    /// gesture-transient: set per drag sample, cleared on release/cancel;
    /// never part of `hydration_eq` (a mid-gesture model swap just clears it
    /// until the next motion sample).
    pub sidebar_drag: Option<crate::sidebar_view::SidebarDragViz>,
    /// Row heights frozen while a sidebar drag gesture is armed or active, so
    /// the rows cannot reflow under a held pointer (see
    /// [`crate::sidebar_view::SidebarLayoutLock`]). Mouse-gesture-transient like
    /// `sidebar_drag`, and re-stamped from `MouseUi` every loop iteration
    /// because a hydration swaps the whole model mid-gesture.
    pub sidebar_drag_lock: Option<crate::sidebar_view::SidebarLayoutLock>,
    /// Live center-pane drag-rearrange feedback: the drop target the pointer is
    /// over and whether it would swap or re-anchor. Mouse-gesture-transient like
    /// `sidebar_drag` (set per motion sample, cleared on release/cancel, never
    /// part of `hydration_eq`); `render_panes` paints the highlight from it.
    /// Border-resize drags carry no viz — the live weight change repaints the
    /// frame on its own.
    pub pane_drag: Option<crate::pane_drag::PaneDropViz>,
    /// Pending `thegn open` focus intents claimed from the DB mailbox by
    /// this hydration pass. Drained by the run-loop model drain BEFORE the
    /// model swap (never rendered, never part of `hydration_eq`).
    pub intents: Vec<thegn_core::store::IntentRow>,
    /// Pending `open --preset` launch intents claimed from the DB mailbox this
    /// pass. Applied right after the focus intent (name only — the preset
    /// resolves from this instance's own config). Same loop-drain contract as
    /// `intents`: never rendered, never part of `hydration_eq`.
    pub preset_intents: Vec<thegn_core::store::IntentRow>,
    /// Pending `adopt_session` intents claimed from the DB mailbox this pass —
    /// "a daemon session exists that no pane is showing; graft it in". Unlike
    /// the two above these are **all** applied, not last-wins: a pipeline that
    /// fans out eight stage agents writes eight rows and expects eight panes.
    /// Same loop-drain contract otherwise (never rendered, never part of
    /// `hydration_eq`).
    pub adopt_intents: Vec<thegn_core::store::IntentRow>,
    /// Pending `editor.open` requests claimed from the control mailbox. All
    /// rows are drained before model swap and revalidated by `ide_handoff`;
    /// this carrier is never rendered or compared by `hydration_eq`.
    pub open_editor_intents: Vec<thegn_core::store::IntentRow>,
    /// A cold worktree switch blanked the panel (switch-cache miss) and its
    /// hydration hasn't landed yet: the panel draws its skeleton placeholder
    /// instead of a void. Loop-transient (set by `WorktreeSlice::clear`,
    /// cleared by the next model swap); never part of `hydration_eq`.
    pub panel_pending: bool,
    /// A cold-switch panel read failed; shown in place of a permanent skeleton.
    pub panel_error: Option<String>,
    /// Data carriers populated by the hydration thread and consumed by the
    /// event loop to (re)derive `sidebar_rows`. The `(slug, display, kind)`
    /// workspace list in display order (`kind` = "repo" | "dir"), and
    /// per-worktree git/agent/activity status.
    pub sidebar_workspaces: Vec<(String, String, String, String)>,
    pub sidebar_status: crate::sidebar::SidebarStatus,
    /// OSC window title per worktree path (the active tab's focused pane).
    /// Collected on the main loop from the live panes table — NOT on the
    /// hydration thread, which has no pane access — and used to compose the
    /// dynamic sidebar row title. Re-filled each frame before rendering.
    pub sidebar_window_titles: std::collections::BTreeMap<String, String>,
    /// Repo path -> non-empty workspace DB default environment. Hydrated off
    /// the UI loop and read by the wizard without opening the database.
    pub workspace_envs: std::collections::BTreeMap<String, String>,
    /// Zone catalog (names + repo path -> zone name), hydrated off the UI loop
    /// in the same pass as `workspace_envs`. Read by the sidebar workspace chip
    /// (via `sidebar_status.zones`) and the zone palette flows.
    pub zone_catalog: ZoneCatalog,
    /// Worktrees from the daemon's complete sidebar view. Rows in workspaces
    /// not loaded in the session switch workspace on activate.
    pub sidebar_db_worktrees: Vec<crate::sidebar::DbWorktree>,
    /// All folders from the daemon's sidebar view, used by the row builder.
    pub sidebar_db_folders: Vec<thegn_core::models::FolderRow>,
    /// All terminals, straight from DB, used by row builder.
    pub sidebar_db_terminals: Vec<thegn_core::models::TerminalRow>,
    /// `[disk].warn_threshold_gb`: the worktree-usage warning threshold (GiB)
    /// used by the `thegn disk` CLI. The statusbar disk badge is now a low
    /// *free-space* alert (`stats.disk_free_pct` vs `[stats]` thresholds), not a
    /// usage-sum trip. Config-derived, set in `build_model`.
    pub disk_warn_threshold_gb: u64,
    /// `[monitor] processes` **inverted** — true when the user turned process
    /// sampling off. Mirrored onto the model because `ProcSnapshot::default()`
    /// has `enabled: false`, so the tab could not tell "the user turned it off"
    /// from "the first sample has not landed yet" and told the user their config
    /// said something it did not.
    ///
    /// Stored inverted (rather than as `procs_enabled`) because `FrameModel`
    /// derives `Default` across ~120 fields: a `bool` defaults to `false`, and
    /// the default here must mean **enabled** to match
    /// `MonitorConfig::default().processes` — otherwise every frame before the
    /// first `build_model` reasserts exactly the lie this field exists to stop.
    /// Read it through [`FrameModel::procs_enabled`], never directly.
    /// Config-derived, set in `build_model` beside `disk_warn_threshold_gb`.
    pub procs_disabled: bool,
    /// `[panel] layout_hints` inverted (default `false` = hint block shown), so
    /// the derived `Default` matches the config default. Set in `build_model`.
    pub layout_hints_off: bool,
    /// `[panel] context_hints` inverted (default `false` = the focused zone's
    /// keys fill the panel's blank rows; see `panel::context_hints`). Set in
    /// `build_model`.
    pub context_hints_off: bool,
    /// Active worktree's total size (bytes), for the bottom `disk` widget next
    /// to LOC. From the off-loop scan cache; `None` until first scanned.
    pub active_worktree_disk: Option<u64>,
    /// Do-not-disturb active (item 426): drives the statusbar DND chip. Set each
    /// frame from the notification runtime.
    pub notify_dnd: bool,
    /// Focused pane is daemon-backed — quitting detaches it (the process keeps
    /// running; the next launch reattaches). One input to `daemon_state`.
    /// Set each frame from the live panes table.
    pub persistent_pane: bool,
    /// How many of this instance's live panes are daemon-backed, and how many
    /// panes there are in total. The status modal's "panes here" row: what share
    /// of what *this* UI shows would survive a quit. Set each frame alongside
    /// `persistent_pane` from the same panes table.
    pub daemon_panes: usize,
    pub pane_count: usize,
    /// Resolved state of the always-on far-right daemon indicator. Computed each
    /// frame from `persistent_pane` + the cached [`DaemonStatus`]. Drives the
    /// glyph the chip shows (`handlers::status::daemon_chip_state`).
    pub daemon_state: DaemonChipState,
    /// Active notification routing mode (item 427; `""` = default). Shown as a
    /// statusbar chip when non-empty.
    pub notify_mode: String,
    /// Loop-readable, in-memory delivery counters for the Monitor view.
    pub notification_delivery: crate::notification_delivery::DeliverySnapshot,
    /// Whether at least one effective named push sink is configured. Kept
    /// separate from the snapshot because an idle sink has all-zero counters.
    pub notification_delivery_configured: bool,
    /// True if the last input was mouse activity.
    pub panel: crate::panel::PanelData,
    /// True when the right panel currently owns keyboard focus.
    pub panel_focused: bool,
    /// True while the masthead / statusbar own the keyboard (Ctrl+Up/Down
    /// from the center) — the bar renders raised so the focus is visible.
    pub masthead_focused: bool,
    pub statusbar_focused: bool,
    /// True while the bottom drawer owns the keyboard (the panel's context-keys
    /// block titles itself for it). Mirrored from the focus state each frame.
    pub drawer_focused: bool,
    /// Index of the selected item in the masthead's navigable cluster (when the
    /// masthead owns focus). Clamped to the visible item count each frame.
    pub masthead_sel: usize,
    /// Index of the selected item in the statusbar's navigable right cluster
    /// (config widgets followed by the always-on badges).
    pub statusbar_sel: usize,
    /// True when the center zone owns keyboard focus (drives the focused
    /// pane's light-blue frame ring; sidebar/panel focus dims every ring).
    pub center_focused: bool,
    /// True while the Ctrl+g keybind lock is on (statusbar indicator).
    pub key_locked: bool,
    /// True while a zone is zoomed fullscreen (statusbar indicator).
    pub zoomed: bool,
    /// True while the shown now-playing snapshot is last-known-good after a
    /// failed provider read (watcher health Degraded); loop-owned and carried
    /// across hydration.
    pub media_stale: bool,
    /// True while the focused pane is maximized within the chrome — the middle
    /// stop of Ctrl+Alt+z (statusbar indicator, distinct from `zoomed`).
    pub maximized: bool,
    /// True while sync-panes broadcast is active (statusbar indicator, item 96).
    pub sync_panes: bool,
    /// Transient message (errors, "Config reloaded", copy confirmations).
    pub status: String,
    /// Warm-spare-pool state for the active workspace as `(ready, target)`, or
    /// `None` to hide the sidebar chip (no provider env / pool disabled). Set by
    /// the loop's pool maintainer, not hydration.
    pub pool: Option<(usize, usize)>,
    /// Context-dependent keybind hints for the bottom bar as (chord, label)
    /// pairs (rebuilt per focus zone — the dynamic replacement for per-panel
    /// help rows). Rendered as key chips + dim labels.
    pub keyhints: Vec<(String, String)>,
    /// The sidebar's NAVIGATE footer rows as (chord, label) pairs. Built by
    /// `sidebar_keytable::footer_hints` — registry-derived jump chords (so they
    /// follow rebinds) plus the sidebar key table's advertised keys. Carried on
    /// the model because the pure row composer has no access to `Config`.
    pub sidebar_hints: Vec<(String, String)>,
    /// The idle splash's keybind block as (chord, label) pairs, derived from
    /// the registry (`logotype::splash_hints`) so a rebind updates the splash
    /// instead of leaving a stale literal on the first screen users ever see.
    pub splash_hints: Vec<crate::logotype::SplashHint>,
    /// Resolved chords for actions the chrome names inline, keyed by action id.
    /// Rebuilt per frame from the effective keymap by `run.rs`, so a draw site
    /// can print the live chord (`model.chord("help")`) instead of a literal
    /// that goes stale on rebind. Use `keyhints`/`sidebar_hints` for whole
    /// hint strips; this is for one-off mentions.
    pub chord_hints: std::collections::BTreeMap<String, String>,
    /// The input-mode chip letter for the statusbar ("N", "V", "I", "E").
    pub mode_chip: String,
    /// Latest system stats reading for the top bar.
    pub stats: thegn_metrics::StatsSnapshot,
    /// Latest per-process reading, for the monitor's Processes tab. Empty
    /// unless that tab is open — enumerating processes is gated, so this is
    /// deliberately absent the rest of the time rather than stale.
    pub procs: thegn_metrics::ProcSnapshot,
    /// Where each pane lives (workspace → worktree → tab → program), for the
    /// `cpu`/`mem` popup's attribution tree. Empty by default; the loop fills it
    /// only while that popup is open (`cpu_attrib_index::pane_owners`).
    pub pane_owners: std::sync::Arc<[thegn_core::cpu_attrib::PaneOwner]>,
    /// Monotonic accepted process publication; preserved across hydration.
    pub process_revision: u64,
    /// Whether the process snapshot is current, awaiting a new visibility
    /// generation, or unavailable because the sampler failed.
    pub process_state: crate::model_eq::ProcessViewState,
    /// Semantic hydrated disk-row inputs; unrelated status fields do not advance it.
    pub monitor_disk_revision: crate::model_eq::ContentRevision,
    /// Latest Prometheus scrape state for the sidebar metrics section.
    pub metrics: crate::metrics::MetricsState,
    /// Latest AI-account usage gather (`[usage]`) — one row per tracked account,
    /// feeding the statusbar badge, the System ▸ Usage panel section, and the
    /// `open-usage` overlay. Empty until the first poll, and while usage is off.
    ///
    /// Loop-owned like `stats` and `metrics`: pushed by the usage poller, never
    /// produced by hydration. It lives here rather than on `PanelData` for the
    /// same reason `stats` does — `PanelData` is the hydration payload and
    /// derives `Eq`, which a percentage-bearing type cannot honestly implement.
    pub usage: Vec<thegn_core::usage::AccountUsage>,
    /// `[usage]` mirrored into the model, so the badge and panel section can
    /// read the statusbar toggle and the warn/crit thresholds at draw time —
    /// the same arrangement as `bars` and `stats_icons`.
    pub usage_cfg: thegn_core::config::UsageConfig,
    /// Latest weather reading (`[weather]`). `None` while disabled, before the
    /// first delivery, or once hard-expired.
    ///
    /// Loop-owned like `stats` and `usage`: pushed by the weather task, never by
    /// hydration, so it survives a model swap.
    pub weather: Option<thegn_core::weather::WeatherSnapshot>,
    /// `[weather]` mirrored into the model, so the widget and the popup row read
    /// thresholds/units without a config handle (the `usage_cfg` precedent).
    pub weather_cfg: thegn_core::config_weather::WeatherConfig,
    /// Latest priced fleet read (the `fleet` widget and its popup). `None`
    /// until the first read, and forever when the slot is not armed.
    /// Loop-owned like `weather`: carried across model swaps.
    pub fleet: Option<std::sync::Arc<crate::fleet_read::FleetSnapshot>>,
    /// Recent per-window history, keyed by `detail::history_key` — the Usage
    /// section's trend sparkline and the exhaustion forecast read it. Empty when
    /// `[usage] history_days = 0`.
    pub usage_history: std::collections::BTreeMap<String, Vec<(i64, f32)>>,
    /// Host-wide transcript token rollup (`[usage] token_rollups`). Refreshed on
    /// its own long cadence, so the loop keeps the last one between scans rather
    /// than blanking the block.
    pub usage_tokens: Option<crate::detail::TokenRollupView>,
    /// Model-proxy spend rollup (`[model_proxy]`), hydrated off-loop from the
    /// audit tables on the usage-refresh cadence. `None` when the proxy is
    /// disabled — the usage panel's proxy-spend block is then absent.
    pub model_proxy_spend: Option<thegn_core::proxy::stats::Rollup>,
    /// tokei per-language report for the active worktree (bottom-bar widget +
    /// detail table).
    pub loc: Option<thegn_core::loc::LocReport>,
    /// Widget-bar layout (`[bars]`) and stat icons (`[stats]`).
    pub bars: thegn_core::config::BarsConfig,
    pub stats_icons: thegn_core::config::StatsConfig,
    pub accent: String,
    /// Pin chips for the tabbar (label + status glyph), in `Alt-N` order.
    pub pins: Vec<crate::pins::PinChip>,
    /// Active ingress shares (`[share]`) for the current worktree — feeds the
    /// statusbar badge + the System ▸ Share panel section. Synced from the
    /// `ShareSupervisor` (loop-local), not from hydration.
    pub shares: Vec<crate::share::ShareView>,
    /// Active auto port forwards (`[forward]`) for the current worktree — feeds
    /// the System ▸ Forward panel section + the `o` open-in-browser action.
    /// Synced from the `ForwardSupervisor` (loop-local), not from hydration.
    pub forwards: Vec<crate::forward::ForwardView>,
    /// Selected frontend preview for the active worktree. Loop-owned and
    /// re-applied after hydration, like shares and forwards.
    pub preview: Option<PreviewView>,
    /// Deterministic container name for the active worktree path. The sandbox
    /// panel uses this to show the sandbox for the selected worktree instead of
    /// the first thegn-owned container on the machine.
    pub active_container_name: String,
    /// DB-stored sandbox backend label for the active worktree (e.g. "bwrap",
    /// "podman-rootless", "host"). Used to show non-OCI sandboxes (bwrap,
    /// systemd) as green even though they have no container entry.
    pub active_sandbox_backend: String,
    /// Explicit worktree isolation override; absent pins add no chrome.
    pub active_sandbox_profile_pin: Option<String>,
    /// Effective profile for the active worktree, including environment and zone floors.
    pub active_sandbox_profile: Option<thegn_core::config::SandboxProfile>,
    /// Terse placement kind for the active worktree (`ssh`, `mosh`, `k8s`, or the
    /// provider id like `sprite`); `None` when it runs locally. Shown as a chip in
    /// the center tab bar's right-aligned env cluster.
    pub active_placement_kind: Option<String>,
    /// Full placement detail for the active worktree (`ssh:host`, `k8s:ns/pod`,
    /// `sprite:<id>`); `None` when it runs locally. Shown in the System → Sandbox
    /// panel section (the terse `active_placement_kind` covers the tab-bar chip).
    pub active_placement_label: Option<String>,
    /// The ssh transport of the active worktree's placement, when it has one:
    /// the input a private browser-preview forward is built from.
    pub active_preview_ssh: Option<thegn_core::placement::SshPlacement>,
    /// The TUI talks to a remote service (`--connect` / `THEGN_CONNECT`). The
    /// System tab then labels the sections that still show this seat's own
    /// data (`Section::system_locality`); set by the view feed.
    pub view_remote: bool,
    /// Running containers (thegn-owned first) for the SANDBOXES section.
    pub containers: Vec<thegn_core::sandbox::ContainerInfo>,
    /// False until the container worker has delivered a first listing. The
    /// listing is demand-gated, so "empty" and "never listed" differ: the
    /// monitor keeps a requested Containers tab while this is false.
    pub containers_listed: bool,
    /// Aggregate thegn container footprint (owned counts + engine disk usage)
    /// for the monitor's Containers-tab header. Populated only while a
    /// per-container-stats surface is visible (the visibility gate); `None`
    /// until then. Kept across cheap ticks — see the container_rx drain.
    pub container_footprint: Option<thegn_core::sandbox_manage::ContainerFootprint>,
    /// The agent-dispatch roster behind the monitor's Pipeline tab, plus the
    /// configured stage order it groups by. LOOP-owned like `containers`:
    /// sampled off-loop only while the board is live (`RefreshKind::Dispatches`)
    /// and carried across the model swap, so hydration never blanks it.
    pub dispatches: crate::monitor_pipeline::DispatchRoster,
    /// Health of the active worktree's container (updated on the container refresh tick).
    pub container_health: ContainerHealth,
    /// Recent audit events for the active worktree's container (last 10, newest first).
    pub container_events: Vec<thegn_core::models::ContainerEvent>,
    /// Unified per-worktree activity timeline: the sandbox audit log and the
    /// LLM-proxy request/spend log merged and time-sorted (newest first). The
    /// cross-backend "what is this worktree doing" view, rendered in System →
    /// sandbox. Built off-loop by [`merge_timeline`](thegn_core::models::merge_timeline).
    pub timeline: Vec<thegn_core::models::TimelineEvent>,
    /// Names of orphan containers removed at startup GC (shown once in System panel).
    pub startup_orphans_removed: Vec<String>,
    /// Top-level app-tab chip labels in masthead order: `work` first, then the
    /// embedded apps (`chat`, …). Empty hides the strip entirely.
    pub app_tabs: Vec<String>,
    /// Index of the active app tab in [`Self::app_tabs`] (0 = `work`).
    pub active_app: usize,
    /// Whether the outer terminal can report `Ctrl+<digit>` distinctly, from
    /// the startup probe. `None` = unknown (no probe / silent terminal) —
    /// which MUST be treated as "assume it works". See THE-70.
    ///
    /// Session-constant: set once from the probe and re-stamped across model
    /// swaps (like [`Self::plugin_segments`]), never recomputed per frame.
    pub ctrl_digits_reportable: Option<bool>,
    /// Ordered launch steps shown in the loading screen while the first pane
    /// is spawning. Empty = no loading screen. Cleared once a live pane exists.
    pub load_steps: Vec<LoadStep>,
    /// Context shown beneath the loading steps: `(key, value)` facts about where
    /// the pane is coming up — env, placement, provider/sandbox, connect, workdir.
    /// Empty hides the block. Only meaningful while [`Self::load_steps`] is set.
    pub load_context: Vec<(String, String)>,
    /// Plugin statusbar segments as `(label, view)`, in stable plugin order.
    /// LOOP-owned (synced from `handlers::plugins`, not hydration — like
    /// `shares`/`forwards` it is re-stamped after every model swap); rendered
    /// by [`draw_statusbar`] in the gap between the left and right clusters.
    pub plugin_segments: Vec<(String, thegn_core::plugin_api::View)>,
    /// Loop-owned state for the removable bottom drawer presence widget.
    /// Keeping this small snapshot on the renderer model makes the widget
    /// pure and keeps it stable across hydration model swaps.
    pub drawer_bar: DrawerBarState,
    /// Spawn-progress cards (THE-213) for the displayed tab, keyed by pane id
    /// (or missing-leaf id before the fork): what each still-silent spawned
    /// pane is doing — phase, sampled `/proc` descendant lines, culprit hint.
    /// LOOP-owned (derived per frame in `run.rs` from `Panes::spawn_progress`/
    /// `Panes::spawn_pending`, re-derived after every model swap like
    /// `plugin_segments`); empty means no card anywhere. Rendered by
    /// [`render_panes`] inside the pane's own frame, clipped to it.
    pub spawn_hints: std::collections::HashMap<u32, crate::spawn_progress::SpawnBlock>,
}

/// The renderer-facing state of the bottom drawer indicator.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DrawerBarState {
    /// Whether a drawer pane is currently visible.
    pub open: bool,
    /// Stable occupant label (`files` or the configured tool name).
    pub occupant: String,
    /// Number of valid occupants available in the active scope, including
    /// the built-in files occupant.
    pub occupant_count: usize,
}

/// Health of the active worktree's container.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ContainerHealth {
    /// No OCI backend in use, or health not yet checked.
    #[default]
    Unknown,
    /// Container is running and all bind-mounts are present.
    Healthy,
    /// Container exists but mounts are stale or the container is paused.
    Degraded(String),
}

/// One step in the pane-launch progress display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadStep {
    pub label: String,
    pub state: StepState,
    /// Optional dim sub-line under the step — a live status for the active step
    /// or the captured error for a failed one. Rendered indented below `label`.
    pub detail: Option<String>,
    /// What the step *is* — a stable identity that survives label refinement
    /// (`"container"` → `"container (podman)"`), used by the loop-side tracker
    /// to carry timing across whole-Vec replacement and by the splash to pick
    /// a slow-step hint. Producers that predate kinds default to `Other`.
    pub kind: StepKind,
    /// When the step last became `Active`. Stamped by the loop-side
    /// `LoadingTracker` at drain time (never by producers), frozen on the
    /// transition out of `Active`, so the splash can render per-step elapsed
    /// time. Changes only on state transitions — an idle wake still compares
    /// equal, keeping the render-plan `Skip` contract.
    pub started_at: Option<std::time::Instant>,
    /// How long the step ran, measured by the tracker at the `Active` →
    /// `Done`/`Failed` transition. The splash's elapsed column shows this for
    /// finished steps (a frozen `started_at` alone would keep counting).
    pub took: Option<std::time::Duration>,
    /// Byte progress `(done, total)` for a network-bound step (image pull);
    /// `total` is `None` until the runtime reports sizes. Drawn as a bar
    /// under the active step.
    pub progress: Option<(u64, Option<u64>)>,
}

/// The step-identity vocabulary for [`LoadStep::kind`] — what phase of a
/// bring-up a step represents, independent of its display label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StepKind {
    /// Backend/chain resolution ("sandbox").
    Resolve,
    /// Remote transport connect (ssh/mosh/provider).
    Connect,
    /// Image probe/pull.
    Image,
    /// Dockerfile/devcontainer image build.
    Build,
    /// Container / namespace create.
    Create,
    /// VPN sidecar bring-up.
    Vpn,
    /// Remote filesystem projection (sshfs/sync).
    Mount,
    /// Environment wrap warm-up (direnv/devenv/devShell).
    Env,
    /// A provider provisioning step (clone/nix/setup/… streams).
    Provision,
    /// The final login-shell attach (the `is_shell_wait` gate).
    Shell,
    /// Unclassified (legacy producers).
    #[default]
    Other,
}

/// Visual state of a [`LoadStep`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepState {
    /// Not started yet.
    Pending,
    /// Currently running.
    Active,
    /// Completed successfully.
    Done,
    /// Failed.
    Failed,
}

impl LoadStep {
    fn new(label: impl Into<String>, state: StepState) -> Self {
        Self {
            label: label.into(),
            state,
            detail: None,
            kind: StepKind::Other,
            started_at: None,
            took: None,
            progress: None,
        }
    }
    pub fn pending(label: impl Into<String>) -> Self {
        Self::new(label, StepState::Pending)
    }
    pub fn active(label: impl Into<String>) -> Self {
        Self::new(label, StepState::Active)
    }
    pub fn done(label: impl Into<String>) -> Self {
        Self::new(label, StepState::Done)
    }
    pub fn failed(label: impl Into<String>) -> Self {
        Self::new(label, StepState::Failed)
    }
    /// Attach a dim sub-line (status / error) under the step.
    #[must_use]
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        let d = detail.into();
        self.detail = (!d.trim().is_empty()).then_some(d);
        self
    }
    /// Tag the step's stable identity (see [`StepKind`]).
    #[must_use]
    pub fn with_kind(mut self, kind: StepKind) -> Self {
        self.kind = kind;
        self
    }
}

/// Action ids whose chords the chrome prints inline, resolved into
/// [`FrameModel::chord_hints`] each frame. Add an id here when a draw site
/// needs to name a key, rather than writing the chord as a literal.
pub const INLINE_CHORD_IDS: &[&str] = &[
    "help",
    "palette",
    "toggle-key-lock",
    "jump-lead",
    "lead-approvals",
    // The panel's "Layout keys" hint block (`panel::layout_hints::ROWS`).
    "split-right",
    "swap-pane-left",
    "resize-left",
    "zoom",
    "move-tab-left",
    "move-tab-right",
    "break-pane-to-tab",
    "move-pane-to-prev-tab",
    "move-pane-to-next-tab",
];

impl FrameModel {
    /// The live chord for an action id, for chrome that names a key inline.
    /// Falls back to `id` so a draw site always has something to print (and a
    /// missing binding reads as the action's name, never as a wrong chord).
    pub fn chord<'a>(&'a self, id: &'a str) -> &'a str {
        self.chord_hints.get(id).map(String::as_str).unwrap_or(id)
    }

    /// Whether `[monitor] processes` leaves process sampling on. See
    /// [`Self::procs_disabled`] for why the stored field is inverted.
    pub fn procs_enabled(&self) -> bool {
        !self.procs_disabled
    }

    pub fn accent_or_default(&self) -> &str {
        if self.accent.is_empty() {
            theme::TEAL
        } else {
            &self.accent
        }
    }

    // NOTE: `hydration_eq` (the idle-guard equality) lives in `model_eq.rs`.
}

use crate::nav::worktree_parts;

/// Where the right-aligned pin chips begin in the tab strip (the tab chips
/// must stop before this column).
fn pin_chips_start(model: &FrameModel, strip: Rect) -> usize {
    let end = strip.x + strip.cols;
    if model.pins.is_empty() {
        return end;
    }
    let total: usize = model
        .pins
        .iter()
        // Measured after sanitizing, as `build_pin_strip`'s segs paint it.
        .map(|c| {
            UnicodeWidthStr::width(
                crate::chrome_text::chrome_safe_text(&format!(" {} {} ", c.glyph, c.label))
                    .as_ref(),
            )
        })
        .sum();
    end.saturating_sub(total).max(strip.x)
}

/// The linked-issue badge painted right after the worktree leaf (` ◈123`), or
/// `None` when no issue is linked. Its width is reserved by `strip_chip_layout`
/// and its text is painted by `draw_center_tabs`, so the first tab chip cannot
/// cover it and leave a bare `◈` with the number invisible.
fn issue_badge(model: &FrameModel) -> Option<String> {
    let issue_id = model.panel.tracker_links.first()?;
    let issue = model
        .panel
        .tracker_issues
        .iter()
        .find(|i| &i.id == issue_id)?;
    // Sanitized here so the reserved width equals the painted width.
    Some(crate::chrome_text::chrome_safe_text(&format!(" \u{25c8}{}", issue.number)).into_owned())
}

/// The column at which the tab chips stop: the pin strip's start, less the env
/// cluster drawn before it. The layout and `center_tab_hit` both use this
/// boundary, so a widened hit span cannot claim a pin's or cluster's cell.
fn strip_chip_end(model: &FrameModel, strip: Rect) -> usize {
    pin_chips_start(model, strip)
        .saturating_sub(crate::tabbar_env::env_cluster_width(model))
        .max(strip.x)
}

const TAB_TITLE_MIN_CELLS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
struct TabStripChip {
    x: usize,
    width: usize,
    text: String,
    tab_index: Option<usize>,
    overflow_target: Option<usize>,
    padded: bool,
}

/// Lay out tab chips within `available` cells. Display strings and widths are
/// kept together so painting and pointer geometry use identical cell math.
fn layout_tab_chips(titles: &[String], active: usize, available: usize) -> Vec<TabStripChip> {
    #[cfg(test)]
    TAB_CHIP_LAYOUTS.with(|n| n.set(n.get() + 1));
    if titles.is_empty() || available == 0 {
        return Vec::new();
    }

    let labels: Vec<String> = titles
        .iter()
        .map(|title| crate::chrome_text::chrome_safe_text(title).into_owned())
        .collect();
    let clusters: Vec<Vec<(String, usize)>> = labels
        .iter()
        .map(|label| {
            Graphemes::new(label.as_str())
                .map(|g| (g.to_owned(), UnicodeWidthStr::width(g)))
                .collect()
        })
        .collect();
    let full_labels = labels.clone();
    let mut labels = labels;
    let mut widths: Vec<usize> = clusters
        .iter()
        .map(|parts| parts.iter().map(|(_, width)| *width).sum())
        .collect();
    let full_widths = widths.clone();
    let total = |widths: &[usize]| {
        widths.iter().sum::<usize>() + widths.len() * 2 + widths.len().saturating_sub(1)
    };
    if total(&widths) > available {
        // Reduce one cell at a time from the currently longest title. Equal
        // lengths rotate by tab order, so long titles share the available room.
        let active_index = active.min(titles.len() - 1);
        let mut reductions = 0usize;
        let reduction_budget = available.saturating_mul(labels.len());
        while total(&widths) > available && reductions < reduction_budget {
            let mut candidates: Vec<usize> = (0..labels.len())
                .filter(|i| widths[*i] > TAB_TITLE_MIN_CELLS)
                .collect();
            if candidates.iter().any(|i| *i != active_index) {
                candidates.retain(|i| *i != active_index);
            }
            candidates.sort_by_key(|i| (std::cmp::Reverse(widths[*i]), *i));
            let Some(index) = candidates.iter().copied().find(|i| {
                let next_width = widths[*i] - 1;
                let shortened = middle_ellipsis_parts(&clusters[*i], full_widths[*i], next_width);
                labels.iter().enumerate().all(|(other, title)| {
                    other == *i
                        || shortened.as_str() != title.as_str()
                            && shortened.as_str() != full_labels[other].as_str()
                })
            }) else {
                // If inactive titles are colliding, shorten the active title
                // by one cell before giving up on otherwise usable space.
                let index = active_index;
                if widths[index] <= TAB_TITLE_MIN_CELLS {
                    break;
                }
                let next_width = widths[index] - 1;
                let shortened =
                    middle_ellipsis_parts(&clusters[index], full_widths[index], next_width);
                if labels.iter().enumerate().any(|(other, label)| {
                    other != index
                        && (label == &shortened
                            || full_labels[other].as_str() == shortened.as_str())
                }) {
                    break;
                }
                widths[index] = UnicodeWidthStr::width(shortened.as_str());
                labels[index] = shortened;
                reductions += 1;
                continue;
            };
            let next_width = widths[index] - 1;
            labels[index] = middle_ellipsis_parts(&clusters[index], full_widths[index], next_width);
            widths[index] = UnicodeWidthStr::width(labels[index].as_str());
            reductions += 1;
        }
    }

    if total(&widths) <= available {
        return position_tab_chips(
            labels,
            widths,
            (0..titles.len()).map(Some).collect(),
            vec![None; titles.len()],
            0,
        );
    }

    // The minimum-width set still does not fit. Search for the largest
    // contiguous window containing the active tab, reserving `‹N` / `N›` for
    // tabs on either side. The active tab is selected first in narrow strips.
    let active = active.min(titles.len() - 1);
    let mut best: Option<(usize, usize, bool, bool)> = None;
    for count in (1..=titles.len()).rev() {
        for start in 0..=titles.len() - count {
            let end = start + count;
            if active < start || active >= end {
                continue;
            }
            let before = start;
            let after = titles.len() - end;
            let separate_controls = (if before > 0 {
                before.to_string().len() + 2 // glyph, count, and the gap before the window
            } else {
                0
            }) + (if after > 0 {
                after.to_string().len() + 2 // count, glyph, and the gap after the window
            } else {
                0
            });
            let base_width =
                widths[start..end].iter().sum::<usize>() + count * 2 + count.saturating_sub(1);
            let full_active_extra = full_widths[active].saturating_sub(widths[active]);
            if base_width + full_active_extra + separate_controls <= available {
                best = Some((start, end, false, true));
                break;
            }
            if base_width + separate_controls <= available {
                best = Some((start, end, false, false));
                break;
            }
            let combined_control = (before + after).to_string().len() + 2;
            if before > 0 && after > 0 && base_width + combined_control <= available {
                best = Some((start, end, true, false));
                break;
            }
        }
        if best.is_some() {
            break;
        }
    }

    let Some((start, end, combined_count, full_active)) = best else {
        let hidden = titles.len().saturating_sub(1);
        let overflow_text = format!("+{hidden}");
        let overflow_width = UnicodeWidthStr::width(overflow_text.as_str());
        // Keep a compact active chip and an aggregate count when both can
        // physically fit. The title may go below the normal multi-tab minimum
        // to preserve the count in very narrow strips.
        if hidden > 0 && available >= overflow_width + 4 {
            let title_width = available - overflow_width - 3;
            let text = middle_ellipsis_parts(&clusters[active], full_widths[active], title_width);
            let width = UnicodeWidthStr::width(text.as_str());
            let overflow_target = if active > 0 {
                active - 1
            } else {
                1.min(titles.len() - 1)
            };
            return position_tab_chips(
                vec![text, overflow_text],
                vec![width, overflow_width],
                vec![Some(active), None],
                vec![None, Some(overflow_target)],
                0,
            );
        }
        let padded = available >= 3;
        let title_width = if padded { available - 2 } else { available };
        let text = middle_ellipsis_parts(&clusters[active], full_widths[active], title_width);
        let width =
            UnicodeWidthStr::width(text.as_str()).min(available) + if padded { 2 } else { 0 };
        return vec![TabStripChip {
            x: 0,
            width,
            text,
            tab_index: Some(active),
            overflow_target: None,
            padded,
        }];
    };
    let mut display = Vec::new();
    let mut display_widths = Vec::new();
    let mut indexes = Vec::new();
    let mut overflow_targets = Vec::new();
    if start > 0 && !combined_count {
        let text = format!("‹{start}");
        display_widths.push(UnicodeWidthStr::width(text.as_str()));
        display.push(text);
        indexes.push(None);
        overflow_targets.push(Some(start - 1));
    }
    for i in start..end {
        let target_width = if i == active && full_active {
            full_widths[i]
        } else {
            widths[i]
        };
        let w = target_width.min(available.saturating_sub(2));
        display.push(if w < target_width {
            middle_ellipsis_parts(&clusters[i], full_widths[i], w)
        } else if i == active && full_active {
            full_labels[i].clone()
        } else {
            labels[i].clone()
        });
        display_widths.push(UnicodeWidthStr::width(
            display.last().map(String::as_str).unwrap_or(""),
        ));
        indexes.push(Some(i));
        overflow_targets.push(None);
    }
    if combined_count {
        let hidden = start + titles.len() - end;
        let text = format!("+{hidden}");
        display_widths.push(UnicodeWidthStr::width(text.as_str()));
        display.push(text);
        indexes.push(None);
        overflow_targets.push(Some(if start > 0 { start - 1 } else { end }));
    }
    if end < titles.len() && !combined_count {
        let hidden = titles.len() - end;
        let text = format!("{hidden}›");
        display_widths.push(UnicodeWidthStr::width(text.as_str()));
        display.push(text);
        indexes.push(None);
        overflow_targets.push(Some(end));
    }

    // Keep the final painted geometry within the same budget used to choose
    // the window. This also accounts for display-width rounding in shortened
    // grapheme sequences and the inter-chip gaps around overflow controls.
    loop {
        let occupied = display_widths
            .iter()
            .enumerate()
            .map(|(i, width)| *width + if indexes[i].is_some() { 2 } else { 0 })
            .sum::<usize>()
            + display.len().saturating_sub(1);
        if occupied <= available {
            break;
        }
        let over = occupied - available;
        let index = (0..display.len())
            .filter(|i| indexes[*i].is_some_and(|tab| tab != active))
            .chain((0..display.len()).filter(|i| indexes[*i] == Some(active)))
            .find(|i| {
                if display_widths[*i] <= TAB_TITLE_MIN_CELLS {
                    return false;
                }
                let tab = indexes[*i].unwrap_or(active);
                let shortened = middle_ellipsis_parts(
                    &clusters[tab],
                    full_widths[tab],
                    display_widths[*i]
                        .saturating_sub(over)
                        .max(TAB_TITLE_MIN_CELLS),
                );
                display.iter().enumerate().all(|(other, label)| {
                    other == *i
                        || indexes[other].is_none()
                        || (shortened.as_str() != label.as_str()
                            && shortened.as_str()
                                != full_labels[indexes[other].unwrap_or(active)].as_str())
                })
            });
        let Some(index) = index else {
            let padded = available >= 3;
            let title_width = if padded { available - 2 } else { available };
            let text = middle_ellipsis_parts(&clusters[active], full_widths[active], title_width);
            let width =
                UnicodeWidthStr::width(text.as_str()).min(available) + if padded { 2 } else { 0 };
            return vec![TabStripChip {
                x: 0,
                width,
                text,
                tab_index: Some(active),
                overflow_target: None,
                padded,
            }];
        };
        let tab = indexes[index].unwrap_or(active);
        let next_width = display_widths[index]
            .saturating_sub(over)
            .max(TAB_TITLE_MIN_CELLS);
        display[index] = middle_ellipsis_parts(&clusters[tab], full_widths[tab], next_width);
        display_widths[index] = UnicodeWidthStr::width(display[index].as_str());
    }
    position_tab_chips(display, display_widths, indexes, overflow_targets, 0)
}

fn position_tab_chips(
    labels: Vec<String>,
    widths: Vec<usize>,
    indexes: Vec<Option<usize>>,
    overflow_targets: Vec<Option<usize>>,
    start_x: usize,
) -> Vec<TabStripChip> {
    let mut x = start_x;
    labels
        .into_iter()
        .zip(widths)
        .zip(indexes)
        .zip(overflow_targets)
        .map(|(((text, title_width), tab_index), overflow_target)| {
            let width = title_width + if tab_index.is_some() { 2 } else { 0 };
            let chip = TabStripChip {
                x,
                width,
                text,
                tab_index,
                overflow_target,
                padded: tab_index.is_some(),
            };
            x += width + 1;
            chip
        })
        .collect()
}

fn middle_ellipsis_parts(parts: &[(String, usize)], full_width: usize, max_cells: usize) -> String {
    if full_width <= max_cells {
        let mut full = String::new();
        for (text, _) in parts {
            full.push_str(text);
        }
        return full;
    }
    if max_cells == 0 {
        return String::new();
    }
    if max_cells == 1 {
        return "…".into();
    }
    let content = max_cells - 1;
    let head_cells = content.div_ceil(2);
    let tail_cells = content / 2;
    let mut head = String::new();
    let mut used = 0;
    for (text, width) in parts {
        if used + width > head_cells {
            break;
        }
        head.push_str(text);
        used += width;
    }
    let mut tail_parts = Vec::new();
    used = 0;
    for (text, width) in parts.iter().rev() {
        if used + width > tail_cells {
            break;
        }
        tail_parts.push(text.as_str());
        used += width;
    }
    let mut result = head;
    result.push('…');
    for part in tail_parts.into_iter().rev() {
        result.push_str(part);
    }
    result
}

fn strip_chip_layout(model: &FrameModel, strip: Rect) -> Vec<TabStripChip> {
    if strip.rows == 0 || strip.cols == 0 {
        return Vec::new();
    }
    let end = strip_chip_end(model, strip);
    let mut x = strip.x + 1;
    if worktree_label_fits_tab_reservation(model, strip, end)
        && let Some((ws, leaf)) = worktree_parts(model)
    {
        if !ws.is_empty() {
            x += crate::chrome_text::painted_cells(ws.as_str()) + 3; // "WS ▸ "
        }
        x += crate::chrome_text::painted_cells(leaf.as_str()); // "leaf"
        if let Some(badge) = issue_badge(model) {
            x += crate::chrome_text::painted_cells(badge.as_str());
        }
        x += 2; // gap
    }
    layout_tab_chips(&model.tabs, model.active_tab, end.saturating_sub(x))
        .into_iter()
        .map(|mut chip| {
            chip.x += x;
            chip
        })
        .collect()
}

/// Leave enough room for a minimal active chip before painting the worktree
/// label. At widths below that, the active chip is still laid out by the
/// narrow-strip fallback when any cells remain.
fn worktree_label_fits_tab_reservation(model: &FrameModel, strip: Rect, end: usize) -> bool {
    let Some((ws, leaf)) = worktree_parts(model) else {
        return true;
    };
    let mut label_width = if ws.is_empty() {
        0
    } else {
        crate::chrome_text::painted_cells(ws.as_str()) + 3
    };
    label_width += crate::chrome_text::painted_cells(leaf.as_str()) + 2;
    if let Some(badge) = issue_badge(model) {
        label_width += crate::chrome_text::painted_cells(badge.as_str());
    }
    let available = end.saturating_sub(strip.x + 1);
    label_width.saturating_add(3) <= available
}

fn build_tab_chip_row(model: &FrameModel, strip: Rect) -> crate::element::ChipRow {
    tab_chip_row(model, strip, &strip_chip_layout(model, strip))
}

/// The chip row for an already computed `strip_chip_layout`, so the painter
/// lays the strip out once per frame instead of once for the origin and again
/// for the row.
fn tab_chip_row(
    model: &FrameModel,
    strip: Rect,
    chips: &[TabStripChip],
) -> crate::element::ChipRow {
    use crate::element::{ChipRow, ElementAction};
    use crate::seg::{Tok, seg};

    let start = chips.first().map(|chip| chip.x).unwrap_or_else(|| {
        let mut x = strip.x + 1;
        if worktree_label_fits_tab_reservation(model, strip, strip_chip_end(model, strip))
            && let Some((ws, leaf)) = worktree_parts(model)
        {
            if !ws.is_empty() {
                x += crate::chrome_text::painted_cells(ws.as_str()) + 3;
            }
            x += crate::chrome_text::painted_cells(leaf.as_str());
            if let Some(badge) = issue_badge(model) {
                x += crate::chrome_text::painted_cells(badge.as_str());
            }
            x += 2;
        }
        x
    });
    let focus = col(S::Focus);
    let pill = theme_color(&theme::blend_over(&focus_rgb(), &panel_rgb(), 0.28));
    let mut row = ChipRow::new(start, strip.y);
    for (position, chip) in chips.iter().enumerate() {
        if position > 0 {
            row.push_plain(seg(Tok::Slot(S::Dim), " "));
        }
        let (text, fg, bg, action) = if let Some(index) = chip.tab_index {
            let (fg, bg) = if index == model.active_tab {
                (Tok::Attr(focus), Tok::Attr(pill))
            } else {
                (Tok::Slot(S::Dim), Tok::Slot(S::Panel))
            };
            (
                if chip.padded {
                    format!(" {} ", chip.text)
                } else {
                    chip.text.clone()
                },
                fg,
                bg,
                ElementAction::SelectTab(index),
            )
        } else {
            (
                chip.text.clone(),
                Tok::Slot(S::Dim),
                Tok::Slot(S::Panel),
                ElementAction::TabOverflow(chip.overflow_target.unwrap_or(model.active_tab)),
            )
        };
        row.push(seg(fg, text).bg(bg), action);
    }
    row
}

/// Resolve a tab or overflow control from the same element build that paints it.
pub fn center_tab_action(
    model: &FrameModel,
    strip: Rect,
    x: usize,
    y: usize,
) -> Option<crate::element::ElementAction> {
    if x >= strip_chip_end(model, strip) {
        return None;
    }
    let row = build_tab_chip_row(model, strip);
    crate::element::hit_at(row.hits(), x, y).cloned()
}

pub(crate) fn center_tab_wheel_target(
    model: &FrameModel,
    strip: Rect,
    x: usize,
    y: usize,
    up: bool,
    ticks: usize,
) -> Option<usize> {
    if !strip.contains(x, y) {
        return None;
    }
    let chips = strip_chip_layout(model, strip);
    let first = chips.first()?;
    if x < first.x || x >= strip_chip_end(model, strip) {
        return None;
    }
    let last = model.tabs.len().checked_sub(1)?;
    Some(if up {
        model.active_tab.saturating_sub(ticks)
    } else {
        model.active_tab.saturating_add(ticks).min(last)
    })
}

/// Full title for an abbreviated tab chip under the pointer.
pub fn center_tab_hover_title(
    model: &FrameModel,
    strip: Rect,
    x: usize,
    _y: usize,
) -> Option<&str> {
    let chip = strip_chip_layout(model, strip).into_iter().find(|chip| {
        chip.tab_index
            .is_some_and(|_| x >= chip.x && x < chip.x + chip.width)
    })?;
    let index = chip.tab_index?;
    let title = model.tabs.get(index)?;
    (crate::chrome_text::chrome_safe_text(title).as_ref() != chip.text.as_str())
        .then_some(title.as_str())
}

#[derive(Default)]
pub(crate) struct TabHoverState {
    previous_status: Option<String>,
    displayed: Option<String>,
}

impl TabHoverState {
    pub(crate) fn update(&mut self, status: &mut String, title: Option<&str>) -> bool {
        let next = title.map(str::to_owned);
        if self.displayed == next {
            return false;
        }
        if let Some(title) = next {
            if self.displayed.as_deref() != Some(status.as_str()) {
                self.previous_status = Some(status.clone());
            }
            *status = title.clone();
            self.displayed = Some(title);
        } else if let Some(displayed) = self.displayed.take() {
            if *status == displayed {
                *status = self.previous_status.take().unwrap_or_default();
            } else {
                self.previous_status = None;
            }
        }
        true
    }
}

fn strip_chip_spans(model: &FrameModel, strip: Rect) -> Vec<(usize, usize, usize)> {
    strip_chip_layout(model, strip)
        .into_iter()
        .filter_map(|chip| chip.tab_index.map(|index| (chip.x, chip.width, index)))
        .collect()
}

/// Which tab chip sits at column `x` of the center tab bar (mouse hit-test).
/// Shares its geometry with the renderer through the tab-strip layout.
///
/// The hit span is one column wider than the painted chip — `[sx, sx + w + 1)`
/// — because chips are laid out with a single spacing column after each one
/// (`x += w + 1`). Claiming it leaves no dead cell between chips: the next chip
/// starts exactly at `sx + w + 1`, so spans stay non-overlapping and the gap
/// resolves to the chip on its left. The widening is clamped at the chip end
/// so it never reaches the env cluster or a pin.
pub fn center_tab_hit(model: &FrameModel, strip: Rect, x: usize) -> Option<usize> {
    let end = strip_chip_end(model, strip);
    strip_chip_spans(model, strip)
        .into_iter()
        .find(|(sx, w, _)| x >= *sx && x < (sx + w + 1).min(end))
        .map(|(_, _, i)| i)
}

/// Return the tab insertion slot under `x`, using each painted chip's midpoint.
/// The result ranges from zero (before the first chip) through the tab count
/// (after the last chip). Columns outside the strip are not drop targets.
pub fn center_tab_insertion_index(model: &FrameModel, strip: Rect, x: usize) -> Option<usize> {
    let strip_end = strip.x.saturating_add(strip.cols);
    if strip.rows == 0 || strip.cols == 0 || x < strip.x || x >= strip_end {
        return None;
    }
    let spans = strip_chip_spans(model, strip);
    if spans.is_empty() {
        return None;
    }
    let visible_slot = spans
        .iter()
        .take_while(|(sx, width, _)| x >= *sx + *width / 2)
        .count();
    Some(if visible_slot == 0 && spans[0].2 > 0 {
        0
    } else if visible_slot >= spans.len()
        && spans
            .last()
            .is_some_and(|(_, _, index)| *index + 1 < model.tabs.len())
    {
        model.tabs.len()
    } else if visible_slot >= spans.len() {
        spans.last().map(|(_, _, index)| index + 1)?
    } else {
        spans[visible_slot].2
    })
}

/// State captured when a tab chip is pressed. The group epoch, tab layout, and
/// focused pane identify its source and invalidate it after tab-set changes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TabLift {
    pub(crate) from: usize,
    pub(crate) press_x: usize,
    pub(crate) press_y: usize,
    pub(crate) moved: bool,
    pub(crate) insertion: Option<usize>,
    pub(crate) last_x: usize,
    pub(crate) last_y: usize,
    group_epoch: u64,
    tab_pane: u32,
    tab_layout: u64,
    pub(crate) last_motion_at: std::time::Instant,
    mouse_left_down: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TabLiftRelease {
    Clicked(usize),
    Moved,
    Cancelled,
}

const TAB_DRAG_STATUS_HINT: &str = "release to move tab · Esc cancels";
const TAB_LIFT_STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(3);

fn tab_layout_fingerprint(group: &crate::session::WorktreeGroup) -> u64 {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for tab in &group.tabs {
        tab.title.hash(&mut hasher);
        tab.focused_pane.hash(&mut hasher);
        tab.center.pane_ids().hash(&mut hasher);
    }
    hasher.finish()
}

pub(crate) fn tab_lift_is_stale(lift: TabLift, now: std::time::Instant) -> bool {
    now.checked_duration_since(lift.last_motion_at)
        .is_some_and(|idle| idle >= TAB_LIFT_STALE_AFTER)
}

pub(crate) fn tab_lift_deadline(lift: TabLift) -> Option<std::time::Instant> {
    lift.last_motion_at.checked_add(TAB_LIFT_STALE_AFTER)
}

pub(crate) fn cancel_tab_lift_on_transition(
    lift: &mut Option<TabLift>,
    status: &mut String,
) -> bool {
    let canceled = lift.take().is_some();
    clear_tab_drag_hint(status);
    canceled
}

pub(crate) fn record_tab_lift_motion(
    lift: &mut TabLift,
    x: usize,
    y: usize,
    now: std::time::Instant,
) -> bool {
    if (x, y) == (lift.last_x, lift.last_y) {
        return false;
    }
    lift.last_x = x;
    lift.last_y = y;
    lift.last_motion_at = now;
    true
}

pub(crate) fn expire_tab_lift(
    lift: &mut Option<TabLift>,
    discard_until_release: &mut bool,
    mouse_left_down: &mut bool,
    status: &mut String,
    now: std::time::Instant,
) -> bool {
    if !lift.is_some_and(|lift| tab_lift_is_stale(lift, now)) {
        return false;
    }
    *lift = None;
    *discard_until_release = false;
    *mouse_left_down = false;
    clear_tab_drag_hint(status);
    true
}

pub(crate) fn clear_tab_drag_hint(status: &mut String) {
    if status == TAB_DRAG_STATUS_HINT {
        status.clear();
    }
}

/// Keep consuming the canceled gesture until its left-button release arrives.
pub(crate) fn discard_cancelled_tab_lift_event(
    discard_until_release: &mut bool,
    mouse_left_down: &mut bool,
    left_is_down: bool,
) -> bool {
    if !*discard_until_release {
        return false;
    }
    if !left_is_down {
        *discard_until_release = false;
        *mouse_left_down = false;
    }
    true
}

/// Arm the same tab gesture consumed by the mouse event handler.
pub(crate) fn begin_tab_lift(
    session: &crate::session::Session,
    model: &FrameModel,
    strip: Rect,
    x: usize,
    y: usize,
    mouse_left_down: bool,
) -> Option<TabLift> {
    if !mouse_left_down {
        return None;
    }
    let from = center_tab_hit(model, strip, x)?;
    let group = session.active_group()?;
    let tab = group.tabs.get(from)?;
    Some(TabLift {
        from,
        press_x: x,
        press_y: y,
        moved: false,
        insertion: center_tab_insertion_index(model, strip, x),
        last_x: x,
        last_y: y,
        group_epoch: group.epoch,
        tab_pane: tab.focused_pane,
        tab_layout: tab_layout_fingerprint(group),
        last_motion_at: std::time::Instant::now(),
        mouse_left_down,
    })
}

pub(crate) fn begin_tab_lift_from_mouse_report(
    session: &crate::session::Session,
    model: &FrameModel,
    strip: Rect,
    x: usize,
    y: usize,
    buttons: &termwiz::input::MouseButtons,
) -> Option<TabLift> {
    use termwiz::input::MouseButtons;

    if !buttons.contains(MouseButtons::LEFT | MouseButtons::PRESS) {
        return None;
    }
    begin_tab_lift(session, model, strip, x, y, true)
}

pub(crate) fn is_tab_lift_release_report(buttons: &termwiz::input::MouseButtons) -> bool {
    buttons.contains(termwiz::input::MouseButtons::LEFT_RELEASE)
}

/// Apply a tab gesture release. Both clicks and drops pass through this helper
/// so tests exercise the production press/release transition.
pub(crate) fn release_tab_lift(
    session: &mut crate::session::Session,
    model: &FrameModel,
    strip: Rect,
    lift: TabLift,
    x: usize,
    y: usize,
    mouse_left_down: bool,
) -> TabLiftRelease {
    let Some(group) = session.active_group() else {
        return TabLiftRelease::Cancelled;
    };
    if group.epoch != lift.group_epoch
        || tab_layout_fingerprint(group) != lift.tab_layout
        || group.tabs.get(lift.from).map(|tab| tab.focused_pane) != Some(lift.tab_pane)
        || !lift.mouse_left_down
        || !mouse_left_down
        || tab_lift_is_stale(lift, std::time::Instant::now())
    {
        return TabLiftRelease::Cancelled;
    }

    let moved = lift.moved || (x, y) != (lift.press_x, lift.press_y);
    if !moved
        && center_tab_hit(model, strip, lift.press_x) == Some(lift.from)
        && center_tab_hit(model, strip, x) == Some(lift.from)
        && center_tab_click_target(lift.from, lift.press_x, lift.press_y, x, y, false).is_some()
    {
        if let Some(group) = session.active_group_mut() {
            group.active_tab = lift.from;
            return TabLiftRelease::Clicked(lift.from);
        }
        return TabLiftRelease::Cancelled;
    }

    if moved
        && strip.contains(x, y)
        && let Some(insertion) = center_tab_insertion_index(model, strip, x)
    {
        let to = if insertion > lift.from {
            insertion - 1
        } else {
            insertion
        };
        if session.move_tab_to(lift.from, to) {
            return TabLiftRelease::Moved;
        }
    }
    TabLiftRelease::Cancelled
}

/// Resolve a release as a tab click only when it lands on the original press
/// cell and no pointer movement was observed.
pub fn center_tab_click_target(
    from: usize,
    press_x: usize,
    press_y: usize,
    release_x: usize,
    release_y: usize,
    moved: bool,
) -> Option<usize> {
    (!moved && (press_x, press_y) == (release_x, release_y)).then_some(from)
}

/// Paint the lifted tab and, for a valid slot, its insertion marker over the
/// ordinary tab strip. The lifted accent remains while the pointer is outside.
pub fn draw_center_tab_drag_feedback(
    surface: &mut Surface,
    strip: Rect,
    model: &FrameModel,
    from: usize,
    insertion: Option<usize>,
) {
    let chips = strip_chip_layout(model, strip);
    let Some(chip) = chips.iter().find(|chip| chip.tab_index == Some(from)) else {
        return;
    };
    let accent = theme_color(model.accent_or_default());
    draw_text(
        surface,
        chip.x,
        strip.y,
        &if chip.padded {
            format!(" {} ", chip.text)
        } else {
            chip.text.clone()
        },
        col(S::Bg0),
        accent,
        chip.width,
    );
    let Some(insertion) = insertion else {
        return;
    };
    let spans: Vec<_> = chips
        .iter()
        .filter_map(|chip| chip.tab_index.map(|index| (chip.x, chip.width, index)))
        .collect();
    if spans.is_empty() {
        return;
    }
    let first_index = spans[0].2;
    let (last_x, last_width, last_index) = spans[spans.len() - 1];
    let marker_x = if insertion <= first_index {
        spans[0].0
    } else if insertion > last_index {
        let end = last_x + last_width;
        if end >= strip_chip_end(model, strip) {
            end.saturating_sub(1)
        } else {
            end
        }
    } else {
        spans
            .iter()
            .find(|(_, _, index)| *index >= insertion)
            .map(|(x, _, _)| *x)
            .unwrap_or(last_x + last_width)
    };
    if marker_x < strip_chip_end(model, strip) && strip.contains(marker_x, strip.y) {
        draw_text(
            surface,
            marker_x,
            strip.y,
            crate::caps::active_glyphs().box_v,
            accent,
            col(S::Bg0),
            1,
        );
    }
}

/// Brand slot widths for the masthead text logo.
/// " ◆ thegn v0.0.0 " — glyph + name + version…
pub(crate) const BRAND_FULL_COLS: usize = 17;
/// …or just " ◆ thegn " on narrower screens…
pub(crate) const BRAND_COMPACT_COLS: usize = 10;
/// …and nothing below this (content wins).
const MASTHEAD_FULL_MIN_COLS: usize = 96;
const MASTHEAD_COMPACT_MIN_COLS: usize = 60;

/// How many masthead columns the brand occupies at a given terminal width.
/// The stats cluster starts after these columns.
pub fn masthead_brand_cols(cols: usize) -> usize {
    if cols >= MASTHEAD_FULL_MIN_COLS {
        BRAND_FULL_COLS
    } else if cols >= MASTHEAD_COMPACT_MIN_COLS {
        BRAND_COMPACT_COLS
    } else {
        0
    }
}

/// The total columns a kept subset of the right cluster occupies
/// (widget widths + " · " separators + 1 right margin).
pub(crate) fn cluster_width(parts: &[(String, usize)], kept: &[usize]) -> usize {
    if kept.is_empty() {
        return 0;
    }
    kept.iter().map(|&i| parts[i].1).sum::<usize>() + 3 * (kept.len() - 1) + 1
}

/// Drop right-cluster widgets in priority order until the cluster fits `avail`
/// columns — softest stats shed first, leaving cpu/mem/net/battery longest —
/// and then, if it *still* does not fit, from the right end inward, so the
/// cluster can always be emptied rather than eat the brand + active chip it
/// was budgeted around. Returns the surviving indices in display order.
///
/// `date` is the softest: the `clock` beside it carries the same information.
/// `weather` is next — the user opted into it, so it outlives `uptime`/`load`/
/// `freq`, but a datum that changes twice an hour is still not `cpu`. `fleet`
/// follows: an estimate re-read every few minutes, with the popup one click
/// away whenever there is room to show it.
pub(crate) fn fit_stats_cluster(parts: &[(String, usize)], avail: usize) -> Vec<usize> {
    let mut kept: Vec<usize> = (0..parts.len()).collect();
    for victim in [
        "date", "weather", "fleet", "uptime", "load", "freq", "swap", "temp", "disk", "gpu",
        "battery", "net", "clock", "mem", "cpu",
    ] {
        if cluster_width(parts, &kept) <= avail {
            break;
        }
        kept.retain(|&i| parts[i].0 != victim);
    }
    while !kept.is_empty() && cluster_width(parts, &kept) > avail {
        kept.pop();
    }
    kept
}

/// The single-row masthead: a regular-font text brand + app-tab chips +
/// `top_left` breadcrumb on the left and the `[bars]`-configured stats cluster
/// on the right. Built on the same seg / [`crate::seg::Line::split`] machinery
/// as the statusbar (see `crate::masthead::masthead_layout`), so it degrades
/// identically at narrow widths — display-width measurement, atomic-unit left
/// fit, a ghost `…` on the breadcrumb, and the stats cluster shedding by
/// priority — with nothing ever clipping mid-glyph or overlapping. (The pixel
/// wordmark survives on the empty-state splash.)
pub fn draw_masthead(
    surface: &mut Surface,
    layout: &crate::layout::ChromeLayout,
    model: &FrameModel,
) {
    use crate::seg::{Line, Tok, draw_line};
    let rect = layout.masthead;
    if rect.rows == 0 || rect.cols == 0 {
        return;
    }
    let bar_bg = if model.masthead_focused {
        S::Raise
    } else {
        S::Panel
    };
    fill(surface, rect, col(bar_bg));

    // Focused selection on the right stats cluster: bright focus fg over a
    // focus-tinted pill, matching the app-chips' active look.
    let sel = model.masthead_focused.then(|| {
        let pill = theme_color(&theme::blend_over(&focus_rgb(), &panel_rgb(), 0.28));
        (model.masthead_sel, pill, col(S::Focus))
    });
    let lay = crate::masthead::masthead_layout(model, rect.cols, sel);
    let row = layout.masthead_stats_row();
    draw_line(
        surface,
        row.x,
        row.y,
        row.cols,
        &Line::split(lay.left, lay.right),
        Tok::Slot(bar_bg),
    );
}

/// The center column's tab bar, directly below the divider: the worktree
/// label, the tab chips in a recessed container, and the pin chips
/// right-aligned. Tabs live WITHIN the active worktree — `model.tabs` is that
/// worktree's chip strip only.
fn draw_center_tabs(surface: &mut Surface, strip: Rect, model: &FrameModel) {
    if strip.rows == 0 || strip.cols == 0 {
        return;
    }
    let accent = theme_color(model.accent_or_default());
    let bg = col(S::Bg0);
    let end = strip.x + strip.cols;
    fill(
        surface,
        Rect {
            x: strip.x,
            y: strip.y,
            cols: strip.cols,
            rows: 1,
        },
        bg,
    );

    draw_pin_chips(surface, strip, end, model);
    // Env cluster (sandbox `(backend)` + remote `[kind]`) right-aligned just
    // left of the pins; its left edge is the boundary the tab chips stop before.
    let pins_start = pin_chips_start(model, strip);
    let chips_end = crate::tabbar_env::draw_env_chips(surface, strip, pins_start, model);

    let mut x = strip.x + 1;
    if worktree_label_fits_tab_reservation(model, strip, chips_end)
        && let Some((ws, leaf)) = worktree_parts(model)
    {
        if !ws.is_empty() {
            draw_text(
                surface,
                x,
                strip.y,
                &ws,
                col(S::Dim),
                bg,
                chips_end.saturating_sub(x),
            );
            x += crate::chrome_text::painted_cells(ws.as_str());
            draw_text(
                surface,
                x,
                strip.y,
                " \u{25b8} ",
                col(S::Ghost),
                bg,
                chips_end.saturating_sub(x).min(3),
            );
            x += 3;
        }
        draw_text(
            surface,
            x,
            strip.y,
            &leaf,
            accent,
            bg,
            chips_end.saturating_sub(x),
        );
        x += crate::chrome_text::painted_cells(leaf.as_str());
        // Issue badge: the first linked issue's number next to the active
        // worktree name. `strip_chip_layout` reserves these cells.
        if let Some(badge) = issue_badge(model) {
            let avail = chips_end.saturating_sub(x);
            if avail >= crate::chrome_text::painted_cells(badge.as_str()) {
                draw_text(surface, x, strip.y, &badge, col(S::Accent), bg, avail);
            }
        }
    }

    // The chips render as padded pills: the active tab in the focus color on
    // a raised focus tint, inactive tabs quiet on a raised surface — easy to
    // scan, clearly grouped, clearly clickable.
    // `chips_end` is `strip_chip_end`: the env cluster's left edge, or the pin
    // strip's start when there is no cluster.
    let chips = strip_chip_layout(model, strip);
    if let Some(first) = chips.first() {
        let (line, _hits) = tab_chip_row(model, strip, &chips).into_parts();
        crate::seg::draw_line(
            surface,
            first.x,
            strip.y,
            chips_end.saturating_sub(first.x),
            &line,
            crate::seg::Tok::Slot(S::Bg1),
        );
    }
}

/// Build the pin-chip strip as a chrome **element**: one pass produces the
/// paintable row and its per-chip hit spans (`Alt-N` summon), so the hit table
/// can never drift from what was painted. Shared by [`draw_pin_chips`]
/// (painting) and [`pin_chip_hit`] (mouse) — this is the element contract's
/// builder rule applied to the strip that was previously click-dead.
///
/// Chips read ` glyph label `, right-aligned; running pins in the accent,
/// stopped/failed dim — the exact look `draw_text` produced, now expressed in
/// tokens so it degrades through the one chokepoint.
fn build_pin_strip(model: &FrameModel, content: Rect) -> crate::element::ChipRow {
    use crate::element::{ChipRow, ElementAction};
    use crate::seg::{Tok, seg};
    let content_end = content.x + content.cols;
    let start = pin_chips_start(model, content);
    let accent = theme_color(model.accent_or_default());
    let running = crate::pins::PinHealth::Running.glyph();
    let mut row = ChipRow::new(start, content.y);
    for pin in &model.pins {
        if start + row.width() >= content_end {
            break;
        }
        // Each chip reads " <glyph> <label> " (the leading index is implicit
        // Alt-N). Running pins read in the accent; stopped/failed read dim.
        let text = format!(" {} {} ", pin.glyph, pin.label);
        let fg = if pin.glyph == running {
            Tok::Attr(accent)
        } else {
            Tok::Slot(S::Dim)
        };
        let chip = seg(fg, text).bg(Tok::Slot(S::Panel));
        row.push(chip, ElementAction::SummonPin(pin.index));
    }
    row
}

/// Render the pin chips right-aligned in the tab-strip area, through the element
/// contract: [`build_pin_strip`] produces the row (and its hit spans) in one
/// pass, and this paints the row into the same cells the spans cover.
fn draw_pin_chips(surface: &mut Surface, content: Rect, content_end: usize, model: &FrameModel) {
    if model.pins.is_empty() {
        return;
    }
    let row = build_pin_strip(model, content);
    let start = pin_chips_start(model, content);
    let width = content_end.saturating_sub(start);
    crate::seg::draw_line(
        surface,
        start,
        content.y,
        width,
        &row.line(),
        crate::seg::Tok::Slot(S::Panel),
    );
}

/// Which pin's 1-based `Alt-N` index sits at column `x` of the tab strip (mouse
/// hit-test), or `None`. Reads the hit spans emitted by [`build_pin_strip`], the
/// same build that paints — so the pins, previously click-dead, resolve a click
/// to exactly the chip drawn at that cell.
pub fn pin_chip_hit(model: &FrameModel, strip: Rect, x: usize) -> Option<usize> {
    if model.pins.is_empty() || strip.rows == 0 || strip.cols == 0 {
        return None;
    }
    let row = build_pin_strip(model, strip);
    match crate::element::hit_at(row.hits(), x, strip.y) {
        Some(crate::element::ElementAction::SummonPin(i)) => Some(*i),
        _ => None,
    }
}

/// A resolved masthead widget: its text plus the color it earned (stats turn
/// amber/red as they cross pressure thresholds; quiet otherwise).
pub struct MastheadWidget {
    pub(crate) text: String,
    pub(crate) fg: ColorAttribute,
}

/// The stable identity of a navigable bar item — what focus selects, what Enter
/// (or a click) opens a detail view for, and the key the popup-content mapping
/// dispatches on. Config widgets carry their `[bars]` id string; the always-on
/// statusbar badges are their own enumerated kinds (they are NOT in `[bars]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BarItemId {
    /// A `[bars]` config widget (e.g. "cpu", "mem", "pr", "tests").
    Widget(String),
    /// One of the hard-coded statusbar badge blocks.
    Badge(BarBadge),
    /// The bottom-left `?` chip: the one always-visible, clickable pointer at
    /// the help system. Opens the F1 overlay rather than a detail popup.
    Help,
}

/// The statusbar's always-on badges, in render order. Each maps to one of the
/// imperative badge blocks in [`draw_statusbar`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarBadge {
    Notifications,
    /// Needs-you rollup: worktrees whose attention tier is T0–T2.
    Attention,
    Ci,
    /// Legacy queue badge id retained for detail/compatibility. The default
    /// statusbar now emits the configured `Widget("mq")` instead.
    #[allow(dead_code)]
    MergeQueue,
    /// PR queue: pull requests being shepherded on a forge.
    PrQueue,
    /// Focused pane is daemon-backed (survives quitting the UI).
    Persist,
    DiskWarn,
    Ingress,
    Media,
    /// AI-account rate-limit usage (`[usage]`).
    Usage,
    /// Network is offline — remote refreshes/MCPs paused.
    Network,
    Zoom,
    Maximized,
    Lock,
    Sync,
}

impl BarItemId {
    /// Whether activating this item (Enter / click) opens a detail view.
    /// `Help` opts out: it opens the help overlay instead of a bar popup.
    pub fn has_detail(&self) -> bool {
        !matches!(self, BarItemId::Help)
    }
}

/// Utilization pressure for threshold coloring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Normal,
    Warn,
    Crit,
}

/// Percent-based pressure: ≥80% warns, ≥92% is critical.
fn stat_level(pct: u8) -> Level {
    if pct >= 92 {
        Level::Crit
    } else if pct >= 80 {
        Level::Warn
    } else {
        Level::Normal
    }
}

/// Ratio-based pressure (memory): ≥85% warns, ≥95% is critical.
/// Level for a *free-space* percentage: low free is bad, so the thresholds are
/// inverted relative to [`stat_level`] (warn ≥ critical).
fn free_level(free: u8, warn: u8, critical: u8) -> Level {
    if free <= critical {
        Level::Crit
    } else if free <= warn {
        Level::Warn
    } else {
        Level::Normal
    }
}

/// Rising-threshold level straight from a configured
/// [`AlertRule`](thegn_core::resource_alert::AlertRule) — the mirror
/// of [`free_level`]'s falling one.
///
/// Takes the rule rather than hardcoding numbers so the widget colour and the
/// alert cannot disagree. `[stats]` already promises exactly that for
/// `disk_free`/`battery` ("each threshold has exactly one place to be set"); the
/// promise simply had no implementation for the rising metrics. A rule at 0 is
/// disabled, and disabled must read as Normal, not as "0 exceeded".
fn rule_level(value: f32, rule: &thegn_core::resource_alert::AlertRule) -> Level {
    if !value.is_finite() {
        return Level::Normal;
    }
    if rule.critical > 0.0 && value >= rule.critical {
        Level::Crit
    } else if rule.warn > 0.0 && value >= rule.warn {
        Level::Warn
    } else {
        Level::Normal
    }
}

fn ratio_level(used: f32, total: f32) -> Level {
    if total <= 0.0 {
        return Level::Normal;
    }
    let r = used / total;
    if r >= 0.95 {
        Level::Crit
    } else if r >= 0.85 {
        Level::Warn
    } else {
        Level::Normal
    }
}

/// Temperature pressure (°C): ≥85 is critical, ≥70 warns.
fn temp_level(c: f32) -> Level {
    if c >= 85.0 {
        Level::Crit
    } else if c >= 70.0 {
        Level::Warn
    } else {
        Level::Normal
    }
}

/// Human uptime: `3d4h`, `4h12m`, or `12m`.
fn fmt_uptime(secs: u64) -> String {
    let (d, h, m) = (secs / 86_400, (secs % 86_400) / 3600, (secs % 3600) / 60);
    if d > 0 {
        format!("{d}d{h}h")
    } else if h > 0 {
        format!("{h}h{m}m")
    } else {
        format!("{m}m")
    }
}

fn level_color(level: Level) -> ColorAttribute {
    match level {
        Level::Normal => col(S::Dim),
        Level::Warn => theme_color(theme::AMBER),
        Level::Crit => theme_color(theme::RED),
    }
}

/// The time the clock/date widgets show — real, unless the e2e freeze pins it.
fn wall_clock() -> chrono::DateTime<chrono::Local> {
    if crate::e2e_freeze::active() {
        crate::e2e_freeze::now()
    } else {
        chrono::Local::now()
    }
}

/// Resolve a masthead widget id to its display text + color; `None` hides the
/// widget (no data yet, GPU absent, unknown id).
fn net_widget_icon<'a>(
    ic: &'a thegn_core::config::StatsConfig,
    medium: thegn_metrics::NetMedium,
    glyphs: &'a thegn_core::termcaps::GlyphSet,
) -> &'a str {
    if ic.net_icon.as_str() != DEFAULT_NET_ICON.as_str() {
        return ic.net_icon.as_str();
    }

    let (configured, builtin) = match medium {
        thegn_metrics::NetMedium::Wifi => (&ic.net_icons.wifi, glyphs.net_wifi),
        thegn_metrics::NetMedium::Ethernet => (&ic.net_icons.ethernet, glyphs.net_wired),
        thegn_metrics::NetMedium::Unknown => (&ic.net_icons.generic, glyphs.net_generic),
    };
    if !configured.trim().is_empty() {
        configured.as_str()
    } else {
        builtin
    }
}

pub(crate) fn masthead_widget(id: &str, model: &FrameModel) -> Option<MastheadWidget> {
    let s = &model.stats;
    let ic = &model.stats_icons;
    let w = |text: String, fg: ColorAttribute| MastheadWidget { text, fg };
    match id {
        "brand" => Some(w(
            format!("thegn {}", crate::e2e_freeze::version_label()),
            theme_color(model.accent_or_default()),
        )),
        "cpu" => s.cpu_pct.map(|p| {
            w(
                format!("{} {p:>2}%", ic.cpu_icon),
                level_color(stat_level(p)),
            )
        }),
        "mem" => s.mem_gib.map(|(u, t)| {
            w(
                format!("{} {u:.1}/{t:.0}G", ic.mem_icon),
                level_color(ratio_level(u, t)),
            )
        }),
        "gpu" => s.gpu_pct.map(|p| {
            w(
                format!("{} {p:>2}%", ic.gpu_icon),
                level_color(stat_level(p)),
            )
        }),
        "temp" => s.cpu_temp_c.map(|c| {
            w(
                format!("{} {c:.0}\u{00b0}C", ic.temp_icon),
                level_color(temp_level(c)),
            )
        }),
        "swap" => s.swap_gib.map(|(u, t)| {
            w(
                format!("{} {u:.1}/{t:.0}G", ic.swap_icon),
                level_color(ratio_level(u, t)),
            )
        }),
        "freq" => s.cpu_freq_mhz.map(|mhz| {
            w(
                format!("{} {:.1}GHz", ic.freq_icon, mhz as f32 / 1000.0),
                col(S::Dim),
            )
        }),
        // Coloured per CORE against the configured rule, not left dim: load is
        // the only widget that shows OVERSUBSCRIPTION, and an always-dim one is
        // why a box at 3.25x per core still looked calm on the bar.
        "load" => s.load_avg.map(|(one, _, _)| {
            let per_core = one / s.cpu_cores.len().max(1) as f32;
            let rule = ic
                .effective_alerts()
                .rule(thegn_core::resource_alert::AlertMetric::Load);
            w(
                format!("{} {one:.2}", ic.load_icon),
                level_color(rule_level(per_core, &rule)),
            )
        }),
        "uptime" => s.uptime_secs.map(|secs| {
            w(
                format!("{} {}", ic.uptime_icon, fmt_uptime(secs)),
                col(S::Dim),
            )
        }),
        // Disk shows *free* space, so the sense is inverted: low free is bad.
        "disk" => s.disk_free_pct.map(|free| {
            w(
                format!("{} {free:>2}%", ic.disk_icon),
                level_color(free_level(free, ic.disk_free_warn, ic.disk_free_critical)),
            )
        }),
        "net" => s.net_bps.map(|(rx, tx)| {
            let glyphs = crate::caps::active_glyphs();
            let icon = net_widget_icon(ic, s.net_medium, glyphs);
            w(
                format!(
                    "{icon} {}{} {}{}",
                    glyphs.arrow_down,
                    thegn_metrics::fmt_rate(rx),
                    glyphs.arrow_up,
                    thegn_metrics::fmt_rate(tx)
                ),
                col(S::Dim),
            )
        }),
        "battery" => s.battery.map(|(p, on_ac)| {
            // On AC wins: bolt glyph + orange text, even when low (this also
            // covers a charge-capped battery, which sits plugged in not
            // charging). Otherwise the battery glyph, red at/below the warn
            // threshold and quiet above.
            let (icon, fg) = if on_ac {
                (&ic.battery_charging_icon, theme_color(theme::HUE_ORANGE))
            } else if p <= ic.battery_warn {
                (&ic.battery_icon, theme_color(theme::RED))
            } else {
                (&ic.battery_icon, col(S::Dim))
            };
            w(format!("{icon} {p:>2}%"), fg)
        }),
        "date" => Some(w(
            wall_clock().format(&model.bars.date_format).to_string(),
            col(S::Dim),
        )),
        "clock" => Some(w(
            wall_clock().format(&model.bars.clock_format).to_string(),
            col(S::Dim),
        )),
        // `[weather]`. Absent — not blank — when disabled, before the first
        // reading, or once the reading is hard-expired: a weather widget
        // showing last Tuesday's sun is worse than no widget at all.
        "weather" => {
            use thegn_core::weather::Freshness;
            let snap = model.weather.as_ref()?;
            let cfg = &model.weather_cfg;
            let glyph = thegn_core::weather::sky_glyph(snap.sky, crate::caps::active_glyphs());
            let temp = thegn_core::weather::fmt_temp(snap.temp, snap.units);
            // `Sky::Unknown` has no glyph; the temperature stands alone rather
            // than behind a leading space.
            let text = if glyph.is_empty() {
                temp
            } else {
                format!("{glyph} {temp}")
            };
            match thegn_core::weather::freshness(
                snap.fetched_at,
                wall_clock().timestamp(),
                cfg.stale_after_secs,
                cfg.hard_expiry_secs,
            ) {
                Freshness::Expired => None,
                Freshness::Fresh => Some(w(text, col(S::Dim))),
                // Dimmer, not coloured: staleness is a quiet caveat, not an
                // alert — nobody needs a red badge because it is three hours
                // since the last forecast.
                Freshness::Stale => Some(w(text, col(S::Ghost))),
            }
        }
        // Provider VM burn (`$/h`, an estimate). Absent before the first
        // read and on a fleet with nothing listed and nothing burning, so the
        // default-listed id is inert on a machine without provider VMs.
        "fleet" => model
            .fleet
            .as_deref()
            .and_then(|snap| fleet_widget(snap, model.bars.fleet_always_show))
            .map(|(text, warn)| {
                let fg = if warn {
                    level_color(Level::Warn)
                } else {
                    col(S::Dim)
                };
                w(text, fg)
            }),
        _ => None,
    }
}

/// The `fleet` widget's text and whether it warrants the amber tone (an orphan
/// VM, a recorded VM the provider no longer lists, or a provider burn at a
/// `[placement.fleet_budget]` limit). `None` hides it.
pub(crate) fn fleet_widget(
    snap: &crate::fleet_read::FleetSnapshot,
    always_show: bool,
) -> Option<(String, bool)> {
    let (view, cost) = (&snap.view, &snap.cost);
    // One combined burn: provider VMs plus metered (pay-per-token) AI spend
    // over the trailing hour. The zero-hide rule applies to the total.
    let burn = cost.total_hourly + snap.ai.burn_hourly.max(0.0);
    let warn = view.orphans > 0 || !view.missing.is_empty() || !cost.budget.is_empty();
    let partial = cost.sprites.is_some_and(|s| s.partial);
    // Sprites billed today from the usage API keeps the meter on the bar even
    // when nothing burns right now (it is real spend, not an estimate).
    // Cloud workers billed today count the same way (THE-2879).
    let workers_billed = snap.workers.today_usd > 0.0 || snap.workers.stale;
    let billed = cost.sprites.is_some_and(|s| s.today_usd > 0.0) || workers_billed;
    if view.rows.is_empty() && burn <= 0.0 && !warn && !billed && !partial {
        return None;
    }
    // A zero burn with nothing to flag (no unpriced VM, no warning) is hidden
    // unless `[bars] fleet_always_show` keeps the meter on the bar.
    if !always_show && burn <= 0.0 && cost.unpriced == 0 && !warn && !billed && !partial {
        return None;
    }
    let mut text = if partial {
        format!("${:.2}/h", (burn.max(0.0) * 100.0).floor() / 100.0)
    } else if burn > 0.0 && burn < 0.01 {
        "<$0.01/h".to_string()
    } else {
        format!("${:.2}/h", burn.max(0.0))
    };
    // An incomplete Sprites usage window makes the figure a lower bound.
    if partial {
        text.insert(0, '≥');
    }
    // Sprites burn is estimated from recent usage at the published rates.
    if cost.sprites.is_some_and(|s| s.burn_usd_per_hour > 0.0) {
        text.push_str(" est.");
    }
    if cost.unpriced > 0 {
        write!(text, " +{}", cost.unpriced).expect("writing to String cannot fail");
    }
    // Worker spend today, a lower bound (`≥`) while a cost report is stale.
    if workers_billed {
        write!(
            text,
            " wk {}",
            thegn_core::worker_budget::spend_label(snap.workers.today_usd, snap.workers.stale)
        )
        .expect("writing to String cannot fail");
    }
    if warn {
        write!(text, " {}", crate::caps::active_glyphs().warn)
            .expect("writing to String cannot fail");
    }
    Some((text, warn))
}

/// The repo path parsed from a forge PR/issue URL
/// (`https://github.com/owner/repo/pull/7` → `owner/repo`,
/// `https://gitlab.com/group/sub/project/-/merge_requests/7` → `group/sub/project`).
fn forge_repo_from_url(url: &str) -> Option<String> {
    if let Some(identity) = thegn_core::forge::model::repo_identity_from_pr_url(url) {
        return Some(identity.path);
    }

    // Keep the permissive display fallback for forge URL forms that the
    // stricter PR suffix parser does not recognize (for example, URLs with
    // additional suffix text after the number).
    let rest = url.split("://").nth(1)?;
    let mut parts = rest.split('/');
    let _host = parts.next()?;
    // The repo path runs up to GitLab's `/-/` route marker or GitHub's
    // `pull`/`issues` segment, so nested GitLab groups (`group/sub/project`)
    // keep their full path instead of being cut to two segments.
    let segments: Vec<&str> = parts
        .take_while(|seg| !matches!(*seg, "-" | "pull" | "pulls" | "issues"))
        .filter(|seg| !seg.is_empty())
        .collect();
    if segments.len() < 2 {
        return None;
    }
    Some(segments.join("/"))
}

/// Resolve a BOTTOM-bar widget id to its display text + color.
pub fn bottombar_widget(id: &str, model: &FrameModel) -> Option<MastheadWidget> {
    let w = |text: String, fg: ColorAttribute| MastheadWidget { text, fg };
    match id {
        // "keyhints" is special-cased by draw_statusbar (chip + label segs).
        "keyhints" => None,
        "drawer" => {
            let glyph = crate::caps::glyph(crate::caps::Glyph::Folder);
            let count = if model.drawer_bar.occupant_count > 1 {
                format!(" ({})", model.drawer_bar.occupant_count)
            } else {
                String::new()
            };
            let text = if model.drawer_bar.open {
                let label = if model.drawer_bar.occupant.is_empty() {
                    "files"
                } else {
                    model.drawer_bar.occupant.as_str()
                };
                format!("{glyph} {label}{count}")
            } else {
                format!("{glyph} drawer{count}")
            };
            Some(w(
                text,
                if model.drawer_bar.open {
                    col(S::Accent)
                } else {
                    col(S::Dim)
                },
            ))
        }
        "loc" => model
            .loc
            .as_ref()
            .map(|r| w(crate::i18n_surface::loc(&r.compact_total()), col(S::Dim))),
        // Active worktree's disk usage (size of its checkout incl. target/),
        // from the off-loop scan; sits next to LOC. Hidden until first scanned.
        "disk" => model
            .active_worktree_disk
            .map(|b| w(thegn_core::disk::human(b), col(S::Dim))),
        // Forge + PR number, colored by state: open green, draft/queued
        // amber, closed and merged purple. Hidden when no PR exists.
        "pr" => model.panel.pr.as_ref().map(|pr| {
            let repo = forge_repo_from_url(&pr.url).unwrap_or_default();
            let fg = if pr.is_draft {
                theme_color(theme::AMBER)
            } else {
                match pr.state.as_str() {
                    "OPEN" => theme_color(theme::GREEN),
                    "CLOSED" | "MERGED" => theme_color(theme::PURPLE),
                    _ => theme_color(theme::AMBER),
                }
            };
            if repo.is_empty() {
                w(format!("#{}", pr.number), fg)
            } else {
                w(format!("{repo} #{}", pr.number), fg)
            }
        }),
        // Test rollup (item 517): ✓passed plus ✗failed when any fail; green
        // when the last run was all-pass, red when anything failed. Hidden
        // until a run has produced counts (mirrors the panel Tests section).
        "tests" => model.panel.tests.as_ref().and_then(|t| {
            if t.passed == 0 && t.failed == 0 {
                return None;
            }
            let fg = if t.failed > 0 {
                theme_color(theme::RED)
            } else {
                theme_color(theme::GREEN)
            };
            let g = crate::caps::active_glyphs();
            let text = if t.failed > 0 {
                format!("{}{} {}{}", g.check, t.passed, g.cross, t.failed)
            } else {
                format!("{}{}", g.check, t.passed)
            };
            Some(w(text, fg))
        }),
        "status" => (!model.status.is_empty()).then(|| w(model.status.clone(), col(S::Dim))),
        _ => None,
    }
}

/// The statusbar's ordered navigable right-cluster items — the `bottom_right`
/// config widgets followed by the always-on badges — each as its stable id plus
/// the segments that render it (WITHOUT the inter-item separator, which the
/// layout adds). The single source of truth shared by [`draw_statusbar`]
/// (placement + highlight), navigation (item count), and
/// [`statusbar_item_spans`] (mouse + popup anchoring), so they can never drift.
pub fn statusbar_items(model: &FrameModel) -> Vec<(BarItemId, Vec<crate::seg::Seg>)> {
    use crate::seg::{Seg, Tok, seg};
    #[cfg(test)]
    STATUSBAR_ITEM_BUILDS.with(|n| n.set(n.get() + 1));
    let mut items: Vec<(BarItemId, Vec<Seg>)> = Vec::new();

    // Config widgets (PR / tests / LOC / disk / transient status). `mq` is a
    // compact, data-backed widget and is rendered by the badge module rather
    // than by the text-only widget resolver below.
    for id in &model.bars.bottom_right {
        if id == "mq" {
            crate::statusbar_badges::push_mq_widget(model, &mut items);
            continue;
        }
        if let Some(p) = bottombar_widget(id, model) {
            items.push((
                BarItemId::Widget(id.clone()),
                vec![seg(Tok::Attr(p.fg), p.text)],
            ));
        }
    }

    // Do-not-disturb (item 426): a muted amber chip while quiet hours / the
    // manual toggle suppress ephemeral delivery. The active routing mode (item
    // 427) rides alongside it when non-default.
    if model.notify_dnd {
        let suffix = if model.notify_mode.is_empty() {
            String::new()
        } else {
            format!(":{}", model.notify_mode)
        };
        items.push((
            BarItemId::Badge(BarBadge::Notifications),
            vec![Seg::chip(
                Tok::Hue(thegn_core::theme::Hue::Amber),
                format!(" \u{25cf} dnd{suffix} "),
            )],
        ));
    } else if !model.notify_mode.is_empty() {
        items.push((
            BarItemId::Badge(BarBadge::Notifications),
            vec![Seg::chip(
                Tok::Hue(thegn_core::theme::Hue::Teal),
                format!(" \u{25c9} {} ", model.notify_mode),
            )],
        ));
    }

    // The attention chip (`✋ N` / quiet `✉ N`) is the ONE inbox/needs-you
    // signal — see `statusbar_badges::push_attention_badge`. (A separate `⚑`
    // alert-count chip used to sit here and double-counted the same events.)
    // Needs-you / CI rollup chips live in `statusbar_badges.rs`
    // (extracted from this ratchet-pinned file).
    crate::statusbar_badges::push_attention_badge(model, &mut items);
    crate::statusbar_badges::push_network_chip(model, &mut items);
    crate::statusbar_badges::push_ci_badge(model, &mut items);
    crate::statusbar_badges::push_prq_badge(model, &mut items);
    crate::statusbar_badges::push_usage_badge(model, &mut items);
    if let Some(notice) = crate::update_notice::current() {
        items.push((
            BarItemId::Widget("update".into()),
            vec![Seg::chip(
                Tok::Hue(thegn_core::theme::Hue::Amber),
                format!(" ↑ thegn {} available × ", notice.version),
            )],
        ));
    }
    // Low-free-space badge: trips when the worktrees' filesystem drops to/below
    // `[stats].disk_free_warn` free — amber at the warn line, red at/below
    // `disk_free_critical`. The badge selects into a detailed modal (free/used/
    // total bytes + worktree usage). Silent above the warn line (clean is quiet)
    // and until the stats sampler has produced a reading.
    if let Some(free) = model.stats.disk_free_pct {
        let ic = &model.stats_icons;
        let hue = match free_level(free, ic.disk_free_warn, ic.disk_free_critical) {
            Level::Crit => Some(thegn_core::theme::Hue::Red),
            Level::Warn => Some(thegn_core::theme::Hue::Amber),
            Level::Normal => None,
        };
        if let Some(hue) = hue {
            items.push((
                BarItemId::Badge(BarBadge::DiskWarn),
                vec![Seg::chip(
                    Tok::Hue(hue),
                    format!(
                        " {} {} ",
                        ic.disk_icon,
                        crate::i18n_surface::disk_free(free)
                    ),
                )],
            ));
        }
    }
    // Ingress-share badge (`[share]`): a ⇅ chip showing how many ports the
    // current worktree exposes. Coloured by reach as a safety affordance — a
    // worktree exposed to the public internet renders AMBER (caution), private
    // team/peer shares render teal. A failed share also shows amber.
    {
        let up = model.shares.iter().filter(|s| s.url.is_some()).count();
        let any_public = model.shares.iter().any(|s| s.public && s.url.is_some());
        let failed = model.shares.iter().filter(|s| s.failed).count();
        if up > 0 {
            let label = if up == 1 {
                match model.shares.iter().find(|s| s.url.is_some()) {
                    Some(s) => format!(" \u{21c5} {} ", s.port),
                    None => " \u{21c5} ".to_string(),
                }
            } else {
                format!(" \u{21c5} {up} ")
            };
            let hue = if any_public {
                thegn_core::theme::Hue::Amber
            } else {
                thegn_core::theme::Hue::Teal
            };
            items.push((
                BarItemId::Badge(BarBadge::Ingress),
                vec![Seg::chip(Tok::Hue(hue), label)],
            ));
        } else if failed > 0 {
            items.push((
                BarItemId::Badge(BarBadge::Ingress),
                vec![Seg::chip(
                    Tok::Hue(thegn_core::theme::Hue::Amber),
                    " \u{21c5} ! ".to_string(),
                )],
            ));
        }
    }
    // Now-playing badge (optional [media] feature): a compact ▶/❚❚ chip with the
    // current track, green while playing and blue while paused. `badge()` returns
    // `None` when nothing is loaded, so the chip is silent when idle.
    if let Some(m) = &model.panel.media
        && let Some(text) = m.badge()
    {
        use thegn_core::media::PlaybackState;
        let hue = if model.media_stale {
            thegn_core::theme::Hue::Amber
        } else {
            match m.state {
                PlaybackState::Playing => thegn_core::theme::Hue::Green,
                _ => thegn_core::theme::Hue::Blue,
            }
        };
        let clipped: String = {
            let max: usize = 30;
            let track_max = if model.media_stale {
                max.saturating_sub(6)
            } else {
                max
            };
            if crate::seg::take_cols(&text, track_max) != text.as_str() {
                let g = crate::caps::active_glyphs();
                let body = crate::seg::take_cols(&text, track_max.saturating_sub(3));
                format!("{}{}", body.trim_end(), g.ellipsis)
            } else {
                text
            }
        };
        items.push((
            BarItemId::Badge(BarBadge::Media),
            vec![Seg::chip(
                Tok::Hue(hue),
                if model.media_stale {
                    format!(" {clipped} stale ")
                } else {
                    format!(" {clipped} ")
                },
            )],
        ));
    }
    if model.zoomed {
        let label = crate::i18n_surface::status(crate::i18n_surface::StatusText::Zoom);
        items.push((
            BarItemId::Badge(BarBadge::Zoom),
            vec![Seg::chip(
                Tok::Hue(thegn_core::theme::Hue::Purple),
                format!(" \u{26f6} {label} "),
            )],
        ));
    }
    // Maximize-in-chrome (mutually exclusive with `zoomed`): a framed square
    // reads as "pane filling its region", distinct from the fullscreen chip.
    if model.maximized {
        let label = crate::i18n_surface::status(crate::i18n_surface::StatusText::Maximized);
        items.push((
            BarItemId::Badge(BarBadge::Maximized),
            vec![Seg::chip(
                Tok::Hue(thegn_core::theme::Hue::Teal),
                format!(" \u{25a3} {label} "),
            )],
        ));
    }
    if model.key_locked {
        let label = crate::i18n_surface::status(crate::i18n_surface::StatusText::Locked);
        items.push((
            BarItemId::Badge(BarBadge::Lock),
            vec![Seg::chip(
                Tok::Hue(thegn_core::theme::Hue::Amber),
                format!(" \u{2301} {label} "),
            )],
        ));
    }
    if model.sync_panes {
        let label = crate::i18n_surface::status(crate::i18n_surface::StatusText::Sync);
        items.push((
            BarItemId::Badge(BarBadge::Sync),
            vec![Seg::chip(
                Tok::Hue(thegn_core::theme::Hue::Red),
                format!(" \u{29c9} {label} "),
            )],
        ));
    }
    // The always-on daemon/status indicator is pushed LAST so it renders at the
    // far right of the bottom bar (the right cluster is right-aligned in order).
    crate::statusbar_badges::push_daemon_chip(model, &mut items);
    items
}

/// Recolor an item's segments as the focused-selection block: bright focus
/// foreground over a focus-tinted pill, matching the masthead app-chips' active
/// look ("reads like a selected tab"). Width is unchanged, so spans are stable.
pub(crate) fn highlight_segs(
    segs: &[crate::seg::Seg],
    pill: ColorAttribute,
    fg: ColorAttribute,
) -> Vec<crate::seg::Seg> {
    use crate::seg::Tok;
    segs.iter()
        .map(|s| {
            let mut h = s.clone();
            h.fg = Tok::Attr(fg);
            h.bg = Some(Tok::Attr(pill));
            h.bold = true;
            h
        })
        .collect()
}

/// Lay out the statusbar right cluster from [`statusbar_items`]: join items with
/// separators (` │ ` between adjacent config widgets, a single space before each
/// badge and before a widget that follows a badge, trailing space) and, when `sel` is `Some`, highlight that item.
/// Returns the seg run for `draw_line` plus each item's `(id, x_offset, width)`
/// WITHIN the cluster (offset 0 = the cluster's left cell). Separators add width
/// but are not items, so offsets account for them.
pub(crate) fn statusbar_right_layout(
    items: &[(BarItemId, Vec<crate::seg::Seg>)],
    sel: Option<(usize, ColorAttribute, ColorAttribute)>,
) -> (Vec<crate::seg::Seg>, Vec<(BarItemId, usize, usize)>) {
    use crate::seg::{Seg, Tok, seg, seg_width};
    let mut r: Vec<Seg> = Vec::new();
    let mut spans: Vec<(BarItemId, usize, usize)> = Vec::new();
    let mut off = 0usize;
    let mut prev_widget = false;
    for (idx, (id, segs)) in items.iter().enumerate() {
        let is_widget = matches!(id, BarItemId::Widget(_));
        // Separator: ` │ ` between two adjacent config widgets, a single space
        // before any badge (reproduces the historical leading-space per badge).
        if is_widget {
            if prev_widget {
                let s = seg(Tok::Slot(S::Ghost3), " \u{2502} ");
                off += seg_width(std::slice::from_ref(&s));
                r.push(s);
            } else if idx > 0 {
                // A widget after a badge (the `update` chip is pushed after
                // the badges) keeps the badges' one-space gap instead of
                // butting against the previous chip.
                r.push(seg(Tok::Slot(S::Text), " "));
                off += 1;
            }
        } else {
            r.push(seg(Tok::Slot(S::Text), " "));
            off += 1;
        }
        let drawn = match sel {
            Some((s, pill, fg)) if s == idx => highlight_segs(segs, pill, fg),
            _ => segs.clone(),
        };
        let w = seg_width(&drawn);
        spans.push((id.clone(), off, w));
        off += w;
        r.extend(drawn);
        prev_widget = is_widget;
    }
    r.push(seg(Tok::Slot(S::Text), " "));
    (r, spans)
}

/// Cells the right cluster must leave for the left cluster's `?` chip (its
/// leading pad + ` ? ` + the `Line::split` gutter) when the help chip is
/// configured — so shedding never paints the badges over the one always-on
/// pointer at the help system.
fn statusbar_left_reserve(model: &FrameModel) -> usize {
    if model
        .bars
        .bottom_left
        .iter()
        .any(|id| id == crate::statusbar_left::HELP_ID)
    {
        5
    } else {
        0
    }
}

/// [`statusbar_items`] after priority shedding for a bar `cols` wide — **the**
/// list every consumer uses (painter, spans, ←/→ count, Enter), so what is
/// painted, what is clickable and what the cursor can reach are one set.
pub fn statusbar_items_fitted(
    model: &FrameModel,
    cols: usize,
) -> Vec<(BarItemId, Vec<crate::seg::Seg>)> {
    // The compact LOCKED chip plus the daemon chip, their separators, and the
    // cluster's trailing pad need nine cells. On a narrower locked bar, let
    // that keeper pair take precedence over the help chip's usual reserve.
    let reserve = if model.key_locked {
        statusbar_left_reserve(model).min(cols.saturating_sub(9))
    } else {
        statusbar_left_reserve(model)
    };
    let avail = cols.saturating_sub(reserve);
    crate::statusbar_fit::fit(statusbar_items(model), avail)
}

/// Whether [`draw_statusbar`] paints a persistent banner (state-DB schema
/// refusal or a degraded configuration) in place of both item clusters. The
/// hit-test span builders consult it so nothing unpainted stays clickable.
pub(crate) fn statusbar_banner_shown(model: &FrameModel) -> bool {
    model.state_db.schema_refused() || model.config_banner.is_some()
}

/// The statusbar right-cluster items' absolute `(id, Rect)` spans for the given
/// statusbar rect — mouse hit-testing and detail-popup anchoring. Mirrors
/// [`draw_statusbar`]'s right-alignment (the cluster hugs the right edge), so a
/// hit/anchor lands exactly where the item is painted.
///
/// Empty while a persistent banner owns the bar: the items are not painted
/// then, so a click on the banner text must not resolve to one of them.
pub fn statusbar_item_spans(model: &FrameModel, rect: Rect) -> Vec<(BarItemId, Rect)> {
    use crate::seg::seg_width;
    if rect.rows == 0 || rect.cols == 0 || statusbar_banner_shown(model) {
        return Vec::new();
    }
    let items = statusbar_items_fitted(model, rect.cols);
    let (r, spans) = statusbar_right_layout(&items, None);
    let rl = seg_width(&r);
    // `Line::Split` right-aligns the right cluster: it begins at `cols - rl`.
    let base = rect.x + rect.cols.saturating_sub(rl);
    spans
        .into_iter()
        .filter(|(_, off, w)| {
            *w > 0 && base + *off >= rect.x && base + *off + *w <= rect.x + rect.cols
        })
        .map(|(id, off, w)| {
            (
                id,
                Rect {
                    x: base + off,
                    y: rect.y,
                    cols: w,
                    rows: 1,
                },
            )
        })
        .collect()
}

/// Cells the left cluster gets once the right cluster wins its space. Mirrors
/// `Line::split`'s math, so the keyhint strip can be trimmed at whole-binding
/// boundaries instead of being cut mid-chord by the generic ellipsis. Shared
/// with `statusbar_left::left_item_spans` so paint and hit-test agree.
pub fn statusbar_left_budget(model: &FrameModel, rect: Rect) -> usize {
    use crate::seg::seg_width;
    let (r, _) = statusbar_right_layout(&statusbar_items_fitted(model, rect.cols), None);
    left_budget_for_right_width(rect.cols, seg_width(&r))
}

/// The left budget for a right cluster already laid out to `right_w` cells.
fn left_budget_for_right_width(cols: usize, right_w: usize) -> usize {
    cols.saturating_sub(right_w + usize::from(right_w > 0))
}

/// The bottom widget bar: the `?` help chip + mode chip + `[bars] bottom_left`
/// (context keybind hints as key chips + dim labels) left-aligned,
/// `bottom_right` (PR / LOC / transient status) right-aligned with `│` rules,
/// and the zoom/lock badges as inverse chips always outermost-right.
pub fn draw_statusbar(surface: &mut Surface, rect: Rect, model: &FrameModel) {
    use crate::seg::{Line, Tok, draw_line};
    if rect.rows == 0 || rect.cols == 0 {
        return;
    }

    // Schema incompatibility outranks every transient status and widget. It is
    // painted at the normal chrome chokepoint on every frame, so a subsequent
    // notification cannot erase the only visible explanation for disabled
    // state mutations.
    if let Some(message) = model.state_db.banner() {
        let bg = col(S::ActivityWaiting);
        fill(surface, rect, bg);
        draw_text_bold(
            surface,
            rect.x + usize::from(rect.cols > 1),
            rect.y,
            &message,
            col(S::Bg0),
            bg,
            rect.cols.saturating_sub(2),
        );
        return;
    }
    // A degraded configuration likewise outranks transient status: launches
    // are being refused and a TTL'd line would hide why.
    if let Some(message) = &model.config_banner {
        let bg = col(S::ActivityWaiting);
        fill(surface, rect, bg);
        draw_text_bold(
            surface,
            rect.x + usize::from(rect.cols > 1),
            rect.y,
            message,
            col(S::Bg0),
            bg,
            rect.cols.saturating_sub(2),
        );
        return;
    }

    // Right side: per-widget colors with `│` rules then the badges, built from
    // the shared enumerator so navigation/highlight/hit-test stay in lock-step.
    // The right cluster wins space — the left fits in what's left.
    let items = statusbar_items_fitted(model, rect.cols);
    let sel = if model.statusbar_focused {
        let pill = theme_color(&theme::blend_over(&focus_rgb(), &panel_rgb(), 0.28));
        Some((
            model.statusbar_sel.min(items.len().saturating_sub(1)),
            pill,
            col(S::Focus),
        ))
    } else {
        None
    };
    let (r, _spans) = statusbar_right_layout(&items, sel);

    // Cells the left cluster gets once the right wins its space — mirrors
    // `Line::split`'s math so keyhints can be trimmed at whole-binding
    // boundaries here instead of being cut mid-chord by the generic ellipsis.
    // Derived from the cluster just laid out (the selection highlight recolors
    // without changing width) rather than `statusbar_left_budget`, which would
    // rebuild and refit every item a second time on each frame.
    let right_w = crate::seg::seg_width(&r);
    let (l, _spans) =
        crate::statusbar_left::left_layout(model, left_budget_for_right_width(rect.cols, right_w));

    // Plugin segments render into the free gap between the two clusters, so
    // remember the cluster widths before `Line::split` consumes the segs.
    let left_w = crate::seg::seg_width(&l);

    draw_line(
        surface,
        rect.x,
        rect.y,
        rect.cols,
        &Line::split(l, r),
        Tok::Slot(if model.statusbar_focused {
            S::Raise
        } else {
            S::Panel
        }),
    );

    // Plugin statusbar segments: painted after the bar so they overlay only
    // the pad gap between the left cluster and the right-aligned cluster,
    // one space apart. A segment that would not fit whole is skipped — narrow
    // widths degrade by dropping segments, never by clipping mid-segment.
    if !model.plugin_segments.is_empty() {
        let mut x = rect.x + left_w + 1;
        let end = (rect.x + rect.cols).saturating_sub(right_w + usize::from(right_w > 0));
        for (_label, view) in &model.plugin_segments {
            let w = crate::plugin_damage::rendered_width(view);
            if w == 0 || x + w > end {
                continue;
            }
            draw_plugin_view(
                surface,
                Rect {
                    x,
                    y: rect.y,
                    cols: w,
                    rows: 1,
                },
                view,
                model.accent_or_default(),
            );
            x += w + 1;
        }
    }
}

fn panel_reference_blocks_allowed(ui: &crate::panel::PanelUi) -> bool {
    ui.tab == crate::panel::PanelTab::Help || ui.visible_section_count() == 0
}

/// Draw the right panel: the accordion frame (branch header zone, the
/// numbered section rows with the open section's content), rendered
/// row-by-row through the seg layer. `build_panel` is the single source of
/// truth for placement; mouse hit-testing reuses the same pass via
/// [`panel_hit_at`], so paint and clicks can never drift apart.
pub fn draw_panel(
    surface: &mut Surface,
    rect: Rect,
    model: &FrameModel,
    ui: &crate::panel::PanelUi,
) {
    fill(surface, rect, col(S::Panel));
    if rect.rows == 0 || rect.cols == 0 {
        return;
    }
    if let Some(text) = crate::remote_mode::placeholder(crate::element::Zone::Panel) {
        crate::remote_mode::draw_placeholder(surface, rect, &text);
        return;
    }
    if model.panel_pending {
        // Cold-switch skeleton: dim placeholder bars while hydration is in
        // flight (static — no animation, so no timer wakes).
        crate::panel::skeleton::draw(surface, rect);
        return;
    }
    if let Some(error) = &model.panel_error {
        let red = theme_color(theme::RED);
        let wrapped = crate::detail::wrap_full_text(error, rect.cols.saturating_sub(4).max(1));
        // Keep the final row for the retry instruction so it cannot overwrite
        // the last visible line of a long panel error.
        let error_rows = rect.rows.saturating_sub(2);
        let shown = wrapped.len().min(error_rows);
        for (i, line) in wrapped.iter().take(shown).enumerate() {
            draw_text(
                surface,
                rect.x + 2,
                rect.y + 1 + i,
                line,
                red,
                col(S::Panel),
                rect.cols.saturating_sub(4),
            );
        }
        let hint = if error.contains("Alt i") {
            "Alt i: retry setup"
        } else {
            "Switch to retry"
        };
        draw_text(
            surface,
            rect.x + 2,
            rect.y + 1 + shown,
            hint,
            col(S::Dim),
            col(S::Panel),
            rect.cols.saturating_sub(4),
        );
        return;
    }
    let foot = lead_foot(model, rect);
    let body = panel_body(rect, &foot);
    let frame =
        crate::panel::frame::build_panel(model, ui, body.cols, body.rows, model.panel_focused);
    for (i, row) in frame.rows.iter().enumerate() {
        crate::seg::draw_line(
            surface,
            rect.x,
            rect.y + i,
            rect.cols,
            &row.line,
            row.bg.unwrap_or(crate::seg::Tok::Slot(S::Panel)),
        );
    }

    // Navigation-hints footer: the same "reveal on focus, only in blank tail
    // space" language as the sidebar (`draw_sidebar_hints`), but sourced from
    // the live `model.keyhints` — the config-resolved, context-sensitive
    // hotkeys the statusbar already shows for the focused panel — so it tracks
    // the real bindings (and any remaps) instead of a static table. Painting
    // only over rows `build_panel` didn't produce means it never overlaps panel
    // content and needs no change to `panel_hits`.
    // "Layout keys" block: the rearranging chords, bottom-aligned just above the
    // Lead footer, only when a one-row gap above it is free. It takes priority
    // over the NAVIGATE footer, which then stacks above it.
    let free = body.rows.saturating_sub(frame.rows.len());
    // Keep the reference blocks out of the way when a tab has real content.
    let reference_blocks_allowed = panel_reference_blocks_allowed(ui);
    let layout_pairs = if reference_blocks_allowed {
        crate::panel::layout_hints::rows(model, rect.cols, free.saturating_sub(1))
    } else {
        Vec::new()
    };
    let layout_h = if layout_pairs.is_empty() {
        0
    } else {
        layout_pairs.len() + 1
    };
    if layout_h > 0 {
        draw_panel_hints(
            surface,
            Rect {
                x: rect.x,
                y: body.y + body.rows - layout_h,
                cols: rect.cols,
                rows: layout_h,
            },
            crate::panel::layout_hints::TITLE,
            &layout_pairs,
        );
    }
    // Context keys: the focused zone's live keys (`model.keyhints`, the same
    // pairs the statusbar shows) fill the rows left above the Layout block —
    // NAVIGATE while the panel has focus, PANE / DRAWER / BAR KEYS otherwise
    // (`[panel] context_hints`). Chords the Layout block already shows are
    // skipped.
    if let Some(title) = crate::panel::context_hints::title(model)
        && (reference_blocks_allowed || title.trim() == "NAVIGATE")
    {
        let avail = body.rows.saturating_sub(frame.rows.len() + layout_h);
        // `avail - 1` keeps a one-row gap between the last panel row and the
        // block, so `hint_h` (title + one row per tip) is always `< avail`.
        let pairs = crate::panel::context_hints::rows(
            model,
            rect.cols,
            avail.saturating_sub(1),
            &layout_pairs,
        );
        let hint_h = pairs.len() + 1;
        if !pairs.is_empty() && avail > hint_h {
            draw_panel_hints(
                surface,
                Rect {
                    x: rect.x,
                    y: body.y + body.rows - layout_h - hint_h,
                    cols: rect.cols,
                    rows: hint_h,
                },
                title,
                &pairs,
            );
        }
    }
    for (i, row) in foot.rows.iter().enumerate() {
        crate::seg::draw_line(
            surface,
            rect.x,
            rect.y + body.rows + i,
            rect.cols,
            &row.line,
            row.bg.unwrap_or(crate::seg::Tok::Slot(S::Panel)),
        );
    }
}

fn lead_foot(model: &FrameModel, rect: Rect) -> crate::panel::lead_bar::LeadFoot {
    model
        .sidebar_status
        .lead
        .as_ref()
        .map(|bar| {
            crate::panel::lead_bar::footer(
                bar,
                rect.cols,
                rect.rows,
                model.chord("jump-lead"),
                model.chord("lead-approvals"),
            )
        })
        .unwrap_or_default()
}

fn panel_body(rect: Rect, foot: &crate::panel::lead_bar::LeadFoot) -> Rect {
    Rect {
        x: rect.x,
        y: rect.y,
        cols: rect.cols,
        rows: rect.rows.saturating_sub(foot.rows.len()),
    }
}

/// The panel rect minus the pinned Lead footer: the area the body (and every
/// scroll/viewport computation on the loop) actually gets.
pub(crate) fn panel_body_rect(model: &FrameModel, rect: Rect) -> Rect {
    panel_body(rect, &lead_foot(model, rect))
}

/// Paint the panel's navigation-hints footer: a rule + " NAVIGATE " title over a
/// column of dim chord / label pairs. Mirrors the sidebar's `draw_sidebar_hints`
/// so the two focus footers read identically; the pairs are the live
/// `model.keyhints`, so the content is dynamic (see [`draw_panel`]).
fn draw_panel_hints(surface: &mut Surface, rect: Rect, title: &str, pairs: &[(String, String)]) {
    if rect.rows < 2 || rect.cols == 0 {
        return;
    }
    let line = crate::caps::active_glyphs().box_h.repeat(rect.cols);
    draw_text(
        surface,
        rect.x,
        rect.y,
        &line,
        col(S::Border),
        col(S::Panel),
        rect.cols,
    );
    draw_text_bold(
        surface,
        rect.x + 1,
        rect.y,
        title,
        col(S::Accent),
        col(S::Panel),
        rect.cols.saturating_sub(1),
    );

    let max_y = rect.y + rect.rows;
    for (i, (chord, label)) in pairs.iter().enumerate() {
        let y = rect.y + 1 + i;
        if y >= max_y {
            break;
        }
        let chord_w = unicode_width::UnicodeWidthStr::width(chord.as_str());
        let action_w = crate::panel::layout_hints::label_budget(rect.cols, chord_w);
        let cap_w = crate::panel::layout_hints::capsule_width(rect.cols, chord_w);
        let cap_x = rect.x + rect.cols.saturating_sub(cap_w);
        let cap = format!(" {chord} ");
        if action_w > 0 {
            draw_text_bold(
                surface,
                rect.x + 1,
                y,
                label,
                col(S::Dim),
                col(S::Panel),
                action_w,
            );
        }
        draw_text_bold(surface, cap_x, y, &cap, col(S::Text), col(S::Raise), cap_w);
    }
}

/// Whether [`draw_panel`] painted the accordion frame (and the Lead footer)
/// rather than the cold-switch skeleton or a panel error. The hit tests below
/// resolve against that frame, so they must miss while it is not on screen.
pub(crate) fn panel_frame_painted(model: &FrameModel) -> bool {
    !model.panel_pending && model.panel_error.is_none()
}

/// What a wheel event over the panel should do, resolved from the painted
/// frame. The event loop dispatches each variant: `Consume` swallows the
/// gesture while the frame shows the skeleton or an error, `Preview` scrolls
/// the open inline file preview, `Git` applies the git-family column route,
/// and `Legacy` falls through to section/row scrolling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PanelWheelRoute {
    Consume,
    Preview,
    Git(crate::panel::gitui::GitWheel),
    Legacy,
}

/// Resolve a wheel event over the panel at `(x, y)`. The frame-painted guard
/// comes first so a hidden frame swallows the wheel instead of letting a
/// missing column fall through to legacy section scrolling.
pub(crate) fn panel_wheel_route(
    model: &FrameModel,
    ui: &crate::panel::PanelUi,
    rect: Rect,
    x: usize,
    y: usize,
) -> PanelWheelRoute {
    if !panel_frame_painted(model) {
        return PanelWheelRoute::Consume;
    }
    if ui.open == crate::panel::Section::Files && ui.file_preview.is_some() {
        return PanelWheelRoute::Preview;
    }
    if ui.open.is_git_family() {
        let col = panel_column_at(model, ui, rect, x, y);
        let body = panel_body_rect(model, rect);
        let has_detail_scroll =
            crate::panel::sections::scroll_extent(ui.open, model, ui, body.cols, body.rows)
                .is_some_and(|ext| !ext.owns_nav);
        return PanelWheelRoute::Git(ui.git.wheel_route(col, has_detail_scroll));
    }
    PanelWheelRoute::Legacy
}

/// The `(absolute row y, hit)` targets of the rendered panel — the exact
/// `build_panel` pass the renderer painted, so a click resolves against what
/// is actually on screen. Pure; the mouse path calls it on demand.
#[cfg(test)]
pub fn panel_hits(
    model: &FrameModel,
    ui: &crate::panel::PanelUi,
    rect: Rect,
) -> Vec<(usize, crate::panel::PanelHit)> {
    let foot = lead_foot(model, rect);
    let body = panel_body(rect, &foot);
    crate::panel::frame::build_panel(model, ui, body.cols, body.rows, model.panel_focused)
        .rows
        .iter()
        .enumerate()
        .filter_map(|(i, r)| r.hit.map(|h| (rect.y + i, h)))
        .collect()
}

/// Resolve a panel click against the frame built by the same `build_panel`
/// pass used for painting. Rows with column spans resolve by x only; other
/// rows use their row hit.
pub fn panel_hit_at(
    model: &FrameModel,
    ui: &crate::panel::PanelUi,
    rect: Rect,
    x: usize,
    y: usize,
) -> Option<crate::panel::PanelHit> {
    if !panel_frame_painted(model) {
        return None;
    }
    let foot = lead_foot(model, rect);
    let body = panel_body(rect, &foot);
    let row = y.checked_sub(rect.y)?;
    let rel_x = x.checked_sub(rect.x)?;
    if row >= body.rows {
        let foot_row = row - body.rows;
        if foot
            .approvals
            .as_ref()
            .is_some_and(|(approval_row, cols)| *approval_row == foot_row && cols.contains(&rel_x))
        {
            return Some(crate::panel::PanelHit::LeadApprovals);
        }
        return foot.rows.get(foot_row).and_then(|panel_row| panel_row.hit);
    }
    let frame =
        crate::panel::frame::build_panel(model, ui, body.cols, body.rows, model.panel_focused);
    if frame.col_hits.iter().any(|span| span.row == row) {
        return frame
            .col_hits
            .iter()
            .find(|span| span.row == row && span.cols.contains(&rel_x))
            .map(|span| span.hit);
    }
    frame.rows.get(row).and_then(|panel_row| panel_row.hit)
}

/// Return the side or main column under a point in the panel's two-column zone.
pub fn panel_column_at(
    model: &FrameModel,
    ui: &crate::panel::PanelUi,
    rect: Rect,
    x: usize,
    y: usize,
) -> Option<crate::panel::frame::PanelColumn> {
    if !panel_frame_painted(model) {
        return None;
    }
    let foot = lead_foot(model, rect);
    let body = panel_body(rect, &foot);
    let frame =
        crate::panel::frame::build_panel(model, ui, body.cols, body.rows, model.panel_focused);
    let zone = frame.col_zone?;
    let row = y.checked_sub(rect.y)?;
    let col = x.checked_sub(rect.x)?;
    if !zone.rows.contains(&row) {
        return None;
    }
    if zone.side.contains(&col) {
        Some(crate::panel::frame::PanelColumn::Side)
    } else if zone.main.contains(&col) {
        Some(crate::panel::frame::PanelColumn::Main)
    } else {
        None
    }
}

/// Resolve a drill row for a drag and report how far it crossed the content zone.
pub fn panel_drill_drag_hit(
    model: &FrameModel,
    ui: &crate::panel::PanelUi,
    rect: Rect,
    x: usize,
    y: usize,
) -> Option<(usize, crate::panel::gitui::DragOverflow)> {
    if !panel_frame_painted(model) {
        return None;
    }
    let foot = lead_foot(model, rect);
    let body = panel_body(rect, &foot);
    let frame =
        crate::panel::frame::build_panel(model, ui, body.cols, body.rows, model.panel_focused);
    if let Some(zone) = frame.col_zone {
        if zone.rows.is_empty() || zone.main.is_empty() {
            return None;
        }
        let top = rect.y.saturating_add(zone.rows.start);
        let bottom = rect.y.saturating_add(zone.rows.end - 1);
        let overflow = if y < top {
            crate::panel::gitui::DragOverflow::Above(top - y)
        } else if y > bottom {
            crate::panel::gitui::DragOverflow::Below(y - bottom)
        } else {
            crate::panel::gitui::DragOverflow::Inside
        };
        if let crate::panel::gitui::DragOverflow::Above(_) = overflow {
            return frame
                .col_hits
                .iter()
                .filter(|span| {
                    zone.rows.contains(&span.row)
                        && span.cols.start < zone.main.end
                        && zone.main.start < span.cols.end
                        && matches!(span.hit, crate::panel::PanelHit::GitDrill(_))
                })
                .min_by_key(|span| span.row)
                .and_then(|span| match span.hit {
                    crate::panel::PanelHit::GitDrill(index) => Some((index, overflow)),
                    _ => None,
                });
        }
        if let crate::panel::gitui::DragOverflow::Below(_) = overflow {
            return frame
                .col_hits
                .iter()
                .filter(|span| {
                    zone.rows.contains(&span.row)
                        && span.cols.start < zone.main.end
                        && zone.main.start < span.cols.end
                        && matches!(span.hit, crate::panel::PanelHit::GitDrill(_))
                })
                .max_by_key(|span| span.row)
                .and_then(|span| match span.hit {
                    crate::panel::PanelHit::GitDrill(index) => Some((index, overflow)),
                    _ => None,
                });
        }
        let row = y
            .saturating_sub(rect.y)
            .clamp(zone.rows.start, zone.rows.end - 1);
        let col = x
            .saturating_sub(rect.x)
            .clamp(zone.main.start, zone.main.end - 1);
        let index = frame
            .col_hits
            .iter()
            .find(|span| span.row == row && span.cols.contains(&col))
            .and_then(|span| match span.hit {
                crate::panel::PanelHit::GitDrill(index) => Some(index),
                _ => None,
            });
        index.map(|index| (index, overflow))
    } else {
        let row = y
            .saturating_sub(rect.y)
            .min(frame.rows.len().saturating_sub(1));
        frame
            .rows
            .get(row)
            .and_then(|panel_row| match panel_row.hit {
                Some(crate::panel::PanelHit::GitDrill(index)) => {
                    Some((index, crate::panel::gitui::DragOverflow::Inside))
                }
                _ => None,
            })
    }
}

/// Resolve a click against the Full view's slim rail (`1 changes · 2 git · …`).
/// `panel_hit_at` resolves rows with `col_hits` by x, while the rail packs
/// several sections onto one row, so the Full view needs this x+y test.
/// Returns the section whose `N label` span the click landed in, if any.
pub fn panel_rail_hit(
    model: &FrameModel,
    ui: &crate::panel::PanelUi,
    rect: Rect,
    x: usize,
    y: usize,
) -> Option<crate::panel::Section> {
    if !panel_frame_painted(model) {
        return None;
    }
    let foot = lead_foot(model, rect);
    let body = panel_body(rect, &foot);
    let frame =
        crate::panel::frame::build_panel(model, ui, body.cols, body.rows, model.panel_focused);
    let rel_x = x.checked_sub(rect.x)?;
    frame
        .rail
        .iter()
        .find(|s| rect.y + s.row == y && s.cols.contains(&rel_x))
        .map(|s| s.section)
}

/// Resolve a click on the tab bar row (row 0 of the panel in Normal/Half/Full
/// modes). The tab bar row fits on a single terminal line but carries three
/// labeled pills; the x position determines which tab was hit.
///
/// Returns `None` when the click is not on row 0, when the frame has no tab
/// bar (git-family full view), or when the x position falls between pills.
pub fn panel_tab_hit(
    model: &FrameModel,
    ui: &crate::panel::PanelUi,
    rect: Rect,
    x: usize,
    y: usize,
) -> Option<crate::panel::PanelTab> {
    // Tab bar is always row 0 of the panel frame.
    if y != rect.y || !panel_frame_painted(model) {
        return None;
    }
    let foot = lead_foot(model, rect);
    let body = panel_body(rect, &foot);
    let frame =
        crate::panel::frame::build_panel(model, ui, body.cols, body.rows, model.panel_focused);
    let rel_x = x.checked_sub(rect.x)?;
    frame
        .tab_spans
        .iter()
        .find(|(cols, _)| cols.contains(&rel_x))
        .map(|(_, tab)| *tab)
}

/// One pin's slot in the top strip: where it sits and how to label it. The
/// emulator is looked up by the caller via `pane`.
pub struct StripCell {
    pub pane: crate::center::PaneId,
    pub rect: Rect,
    pub label: String,
    pub glyph: char,
    pub focused: bool,
}

/// Render the top pinned-program strip: for each cell, a 1-row accent header
/// (`glyph label`) then its live pane below. A 1-col gap between cells reads as a
/// divider. The strip background is painted first so empty slack is themed.
pub fn draw_strip<'a>(
    surface: &mut Surface,
    strip: Rect,
    cells: &[StripCell],
    accent: &str,
    lookup: impl Fn(crate::center::PaneId) -> Option<&'a dyn PaneEmulator>,
) {
    if strip.rows == 0 || strip.cols == 0 {
        return;
    }
    fill(surface, strip, col(S::Bg0));
    let accent_c = theme_color(accent);
    let dim = col(S::Dim);
    for cell in cells {
        if cell.rect.rows == 0 || cell.rect.cols == 0 {
            continue;
        }
        // Header row (chrome furniture — the panel tint).
        let header_bg = col(S::Panel);
        let header_rect = Rect {
            x: cell.rect.x,
            y: cell.rect.y,
            cols: cell.rect.cols,
            rows: 1,
        };
        fill(surface, header_rect, header_bg);
        let fg = if cell.focused { accent_c } else { dim };
        let text = format!(" {} {} ", cell.glyph, cell.label);
        draw_text(
            surface,
            cell.rect.x,
            cell.rect.y,
            &text,
            fg,
            header_bg,
            cell.rect.cols,
        );
        // Pane body below the header.
        if cell.rect.rows > 1
            && let Some(emu) = lookup(cell.pane)
        {
            let body = Rect {
                x: cell.rect.x,
                y: cell.rect.y + 1,
                cols: cell.rect.cols,
                rows: cell.rect.rows - 1,
            };
            compose_pane(surface, emu, body);
        }
    }
}

/// Draw the surrounding chrome (sidebar/panel/masthead/statusbar) — the center
/// is filled separately by [`render_tab`].
pub fn draw_chrome(
    surface: &mut Surface,
    chrome: &crate::layout::ChromeLayout,
    model: &FrameModel,
    panel_ui: &crate::panel::PanelUi,
) {
    if let Some(sb) = chrome.sidebar {
        crate::sidebar_view::draw_sidebar(surface, sb, model);
    }
    if let Some(pn) = chrome.panel {
        draw_panel(surface, pn, model, panel_ui);
    }
    draw_columns_frame(surface, chrome);
    draw_center_tabs(surface, chrome.center_tabs, model);
    crate::chrome::draw_drawer(surface, chrome.drawer, chrome.drawer_divider, model);
    draw_masthead(surface, chrome, model);
    draw_statusbar(surface, chrome.statusbar, model);
}

/// The horizontal rule that caps all three columns directly below the
/// masthead. The columns themselves separate by tint alone: the 1-col gutters
/// either side of the center stay on the dark `bg0`, so the terminal well
/// reads clearly against the tinted sidebar/panel without any vertical bars.
fn draw_columns_frame(surface: &mut Surface, chrome: &crate::layout::ChromeLayout) {
    if chrome.divider.rows > 0 {
        let line = "\u{2500}".repeat(chrome.divider.cols);
        draw_text(
            surface,
            chrome.divider.x,
            chrome.divider.y,
            &line,
            col(S::Border),
            col(S::Panel),
            chrome.divider.cols,
        );
    }
    // The bottom drawer's horizontal rule, matching the top divider — the seam
    // that gives the popped-up drawer a real panel edge.
    #[allow(clippy::collapsible_if)]
    if let Some(div) = chrome.drawer_divider {
        if div.rows > 0 {
            let line = "\u{2500}".repeat(div.cols);
            draw_text(
                surface,
                div.x,
                div.y,
                &line,
                col(S::Border),
                col(S::Panel),
                div.cols,
            );
        }
    }
}

pub fn draw_drawer(
    _surface: &mut Surface,
    _drawer: Option<Rect>,
    _drawer_divider: Option<Rect>,
    _model: &FrameModel,
) {
    // Left empty: the terminal well clears its own background, and the PTY
    // paints the content. The drawer divider is drawn by draw_columns_frame.
}

/// Split a shell-quoted command line as emitted by `PaneCmd::display` into
/// logical words, honoring single quotes, double quotes and backslash escapes
/// so a credential value wrapped in quotes stays one argument for redaction.
fn relaunch_shell_words(cmd: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = cmd.chars();
    while let Some(ch) = chars.next() {
        match ch {
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            '\'' => {
                in_word = true;
                for c in chars.by_ref() {
                    if c == '\'' {
                        break;
                    }
                    word.push(c);
                }
            }
            '"' => {
                in_word = true;
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => {
                            if let Some(escaped) = chars.next() {
                                word.push(escaped);
                            }
                        }
                        other => word.push(other),
                    }
                }
            }
            '\\' => {
                in_word = true;
                if let Some(escaped) = chars.next() {
                    word.push(escaped);
                }
            }
            other => {
                in_word = true;
                word.push(other);
            }
        }
    }
    if in_word {
        words.push(word);
    }
    words
}

/// Redact credential-shaped arguments for the relaunch overlay only; the pane
/// keeps the original shell-ready line so Enter still replays it unchanged.
fn redacted_relaunch_command(cmd: &str) -> String {
    let words = relaunch_shell_words(cmd);
    if words.is_empty() {
        return thegn_core::log_redact::redact_text_line(cmd);
    }
    let redacted: Vec<String> = thegn_core::log_redact::redact_argv(&words)
        .into_iter()
        .map(|word| thegn_core::log_redact::redact_text_line(&word))
        .collect();
    thegn_core::util::sh_join(&redacted)
}

/// Compose a multi-pane tab: lay the `center` tree out within `chrome.center`
/// with every pane's 1-cell frame ring reserved, paint each visible pane's
/// content (resolved via `lookup`), draw the frames (focused ring in the
/// focus color when the center zone owns the keyboard), then the chrome.
#[allow(clippy::too_many_arguments)]
/// Draw the relaunch prompt for a pane along the bottom row of its content rect:
/// `↻ <cmd> — Enter to relaunch · Esc to dismiss`. Painted over live content
/// (a resurrected shell) or a crash husk; cleared once the user acts. The
/// displayed command is redacted; the stored relaunch command is not.
fn draw_relaunch_overlay(surface: &mut Surface, content: Rect, cmd: &str) {
    if content.rows == 0 || content.cols < 4 {
        return;
    }
    let y = content.y + content.rows - 1;
    let cmd = redacted_relaunch_command(cmd);
    let bar = format!(" \u{21bb} {cmd} \u{2014} Enter to relaunch \u{00b7} Esc to dismiss ");
    let row = Rect {
        x: content.x,
        y,
        cols: content.cols,
        rows: 1,
    };
    fill(surface, row, col(S::Raise));
    draw_text(
        surface,
        content.x,
        y,
        &bar,
        col(S::Text),
        col(S::Raise),
        content.cols,
    );
}

/// Draw the spawn-progress card (THE-213) at the top-left of a pane's content
/// rect: what a still-silent spawned pane is doing. The phase line renders
/// dim, the sampled `/proc` descendant lines and the culprit hint faint; each
/// line clips to the pane's width, and the card never draws outside its own
/// frame. `SpawnBlock::lines` arrive redacted (`log_redact::redact_argv` at
/// derivation) — argv can never reach a surface unredacted.
fn draw_spawn_block(surface: &mut Surface, content: Rect, block: &SpawnBlock) {
    if content.rows == 0 || content.cols < 4 {
        return;
    }
    // One column of padding inside the frame ring, on both sides.
    let budget = content.cols.saturating_sub(2);
    if budget == 0 {
        return;
    }
    let x = content.x + 1;
    let mut y = content.y;
    let mut row = |text: &str, fg: ColorAttribute| {
        if y >= content.y + content.rows {
            return;
        }
        draw_text(surface, x, y, text, fg, col(S::Panel), budget);
        y += 1;
    };
    if let Some(phase) = block.lines.first() {
        row(phase, col(S::Dim));
    }
    for line in block.lines.iter().skip(1) {
        row(line, col(S::Faint));
    }
    if let Some(hint) = &block.hint {
        row(hint, col(S::Faint));
    }
}

/// Whether the center band shows the fullscreen loading splash instead of pane
/// content, given the laid-out center leaves (`frames`, from
/// [`crate::center::CenterTree::layout_framed`]) and the model.
///
/// The single source of truth shared by the full-frame path ([`render_panes`])
/// and the incremental pane-output path (the `RenderPlan::Incremental` arm in
/// `run.rs`), so the two agree on what the center shows for a given state.
/// Before this was factored out, only the full path consulted it — so while a
/// live pane streamed output under a still-up splash, incremental pane-output
/// frames painted the pane while full frames painted the splash, flashing the
/// loading screen in and out.
///
/// - `!any_live`: no visible leaf has a live emulator (fresh launch before the
///   first pane materializes, or every pane died) — the splash replaces what
///   would otherwise be a black hole, and disappears the frame a pane shows up.
/// - `!load_steps.is_empty() && frames.len() == 1`: pane-launch steps are in
///   progress. Only a single-leaf center may take the *fullscreen* splash — a
///   split (>= 2 leaves) always has an existing pane to keep rendering, so
///   `load_steps` must never black it out.
pub fn center_shows_splash(
    frames: &[(crate::center::PaneId, Rect, Rect)],
    model: &FrameModel,
    is_live: impl Fn(crate::center::PaneId) -> bool,
) -> bool {
    let any_live = frames.iter().any(|(id, _, _)| is_live(*id));
    !any_live || (!model.load_steps.is_empty() && frames.len() == 1)
}

/// Compose the center band: every visible pane's terminal content + the card
/// border ring (or the loading splash when no pane is live yet). This is the
/// pane half of a frame; [`draw_chrome`] is the chrome half. They write
/// disjoint cells (chrome owns the sidebar/panel/bars; this owns the center
/// interior), so the damage-tracked loop can recompose one without the other.
#[allow(clippy::too_many_arguments)]
pub fn render_panes<'a>(
    surface: &mut Surface,
    chrome: &crate::layout::ChromeLayout,
    center: &crate::center::CenterTree,
    focused: crate::center::PaneId,
    model: &FrameModel,
    lookup: impl Fn(crate::center::PaneId) -> Option<&'a dyn PaneEmulator>,
    title_of: &dyn Fn(crate::center::PaneId) -> String,
    relaunch_of: &dyn Fn(crate::center::PaneId) -> Option<String>,
) {
    let crate::center::FramedLayout { frames, bars } =
        center.layout_framed_with_bars(chrome.center);
    let show_splash = center_shows_splash(&frames, model, |id| lookup(id).is_some());
    if !show_splash {
        // The pane card owns the full center band. Paint the outside/ring
        // background before composing terminal content so no default black halo
        // can remain around the blue/white focus divider.
        fill(surface, chrome.center, col(S::Panel));
        for (id, _, content) in &frames {
            if let Some(emu) = lookup(*id) {
                compose_pane(surface, emu, *content);
            }
            // A pane awaiting relaunch (resurrected with a remembered command,
            // or a crashed husk) shows a one-line prompt over its bottom row.
            if let Some(cmd) = relaunch_of(*id) {
                draw_relaunch_overlay(surface, *content, &cmd);
            }
            // A still-silent spawned pane shows its spawn-progress card here
            // instead of a blank cell (THE-213): phase, sampled descendant
            // lines, culprit hint — keyed by the pane id, or by the missing
            // leaf's id between the materialize kick and the fork (no pane is
            // composed then; the card is the only thing drawn for that leaf).
            if let Some(block) = model.spawn_hints.get(id) {
                draw_spawn_block(surface, *content, block);
            }
        }
        // The focused pane keeps a distinct ring at all times: focus blue
        // while the center owns the keyboard, white while the sidebar/panel
        // does — so the return target stays obvious without reading as live.
        let ring = if model.center_focused {
            col(S::Focus)
        } else {
            col(S::Text)
        };
        let frame_style = crate::borders::FrameStyle {
            border: col(S::Border),
            focus: ring,
            bg: col(S::Panel),
            title: col(S::Dim),
            title_focused: ring,
        };
        crate::borders::draw_pane_frames(surface, &frames, Some(focused), &frame_style, title_of);
        // A stacked (zoomed) tab: every collapsed sibling is a one-row title
        // bar above/below the expanded pane — the "there's more here" cue.
        // Bars sit outside every content rect, so the incremental pane paths
        // never paint over them; any zoom/focus change is a full frame.
        crate::borders::draw_stack_bars(surface, &bars, &frame_style, title_of);
        // Drag-rearrange affordance: light up the pane a drop would land on
        // (whole ring = swap, one edge = re-anchor). Painted last so it reads on
        // top; colours come from the theme role, not a literal.
        if let Some(viz) = model.pane_drag
            && let Some((_, frame, _)) = frames.iter().find(|(id, _, _)| *id == viz.target)
        {
            let kind = match viz.kind {
                crate::pane_drag::DropKind::Swap => crate::borders::DropHighlight::Swap,
                crate::pane_drag::DropKind::Anchor(side) => {
                    crate::borders::DropHighlight::Side(side)
                }
            };
            crate::borders::draw_drop_highlight(
                surface,
                *frame,
                kind,
                col(S::Accent),
                col(S::Panel),
            );
        }
    } else if let Some(text) = crate::remote_mode::placeholder(crate::element::Zone::Center) {
        crate::remote_mode::draw_placeholder(surface, chrome.center, &text);
    } else {
        crate::logotype::draw_splash(surface, chrome.center, model);
    }
}

/// Repaint a single pane's card ring into `surface`, reusing the exact style the
/// full path applies in [`render_panes`]. The partial render paths (scroll /
/// selection drag / incremental pane output) recompose only pane *content*; the
/// card border lives in the 1-cell frame ring *outside* that content, so without
/// this the border can be left stale — or, when a wide glyph composes at the last
/// content column, partially overwritten — producing the gaps reported on the
/// right edge while scrolling. Drawing only the touched pane keeps the bounded
/// diff minimal. No-ops when `pane` has no card (e.g. the drawer, which is a
/// separate reserved rect and never appears in `frames`).
pub fn redraw_pane_card(
    surface: &mut Surface,
    frames: &[(crate::center::PaneId, Rect, Rect)],
    pane: crate::center::PaneId,
    focused: crate::center::PaneId,
    model: &FrameModel,
    title_of: &dyn Fn(crate::center::PaneId) -> String,
) {
    let Some(entry) = frames.iter().find(|(id, _, _)| *id == pane).copied() else {
        return;
    };
    // Same ring rule as render_panes: focus blue while the center owns the
    // keyboard, white otherwise, so the return target stays obvious.
    let ring = if model.center_focused {
        col(S::Focus)
    } else {
        col(S::Text)
    };
    crate::borders::draw_pane_frames(
        surface,
        &[entry],
        Some(focused),
        &crate::borders::FrameStyle {
            border: col(S::Border),
            focus: ring,
            bg: col(S::Panel),
            title: col(S::Dim),
            title_focused: ring,
        },
        title_of,
    );
}

/// Compose a full frame: the center panes ([`render_panes`]) plus the chrome
/// ([`draw_chrome`]). The damage-tracked loop calls the two halves separately
/// for incremental recompose; this wrapper is the full-repaint path + tests.
#[allow(clippy::too_many_arguments)]
pub fn render_tab<'a>(
    surface: &mut Surface,
    chrome: &crate::layout::ChromeLayout,
    center: &crate::center::CenterTree,
    focused: crate::center::PaneId,
    model: &FrameModel,
    panel_ui: &crate::panel::PanelUi,
    lookup: impl Fn(crate::center::PaneId) -> Option<&'a dyn PaneEmulator>,
    title_of: &dyn Fn(crate::center::PaneId) -> String,
    relaunch_of: &dyn Fn(crate::center::PaneId) -> Option<String>,
) {
    let cols = chrome.masthead.cols;
    let rows = chrome.statusbar.y.saturating_add(chrome.statusbar.rows);
    if cols < crate::layout::MIN_TERMINAL_COLS || rows < crate::layout::MIN_TERMINAL_ROWS {
        render_too_small_frame(surface, cols, rows);
        return;
    }
    render_panes(
        surface,
        chrome,
        center,
        focused,
        model,
        lookup,
        title_of,
        relaunch_of,
    );
    draw_chrome(surface, chrome, model, panel_ui);
}

/// Clear and draw the clipped minimum-size fallback in the host's shared frame.
pub(crate) fn render_too_small_frame(surface: &mut Surface, cols: usize, rows: usize) {
    clear_frame(surface);
    let y = rows.saturating_sub(1) / 2;
    draw_text(
        surface,
        0,
        y,
        "Terminal too small",
        col(S::Text),
        col(S::Bg0),
        cols,
    );
}

#[cfg(test)]
#[path = "chrome_tests.rs"]
mod tests;

/// Hydrated zone catalog: every zone name, plus which zone each zoned
/// workspace (keyed by repo path) belongs to. `read_failed` is set when either
/// DB read errored, so the UI can say "unknown" rather than "unzoned".
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ZoneCatalog {
    pub names: Vec<String>,
    pub by_repo: std::collections::BTreeMap<String, String>,
    pub read_failed: bool,
}

impl ZoneCatalog {
    /// Read both halves from one DB handle (two indexed queries, off-loop).
    pub fn read(db: &thegn_core::db::Db) -> Self {
        use thegn_core::store::ZoneStore;
        let names = db.list_zones();
        let pairs = db.workspace_zones();
        match (names, pairs) {
            (Ok(names), Ok(pairs)) => Self {
                names: names.into_iter().map(|z| z.name).collect(),
                by_repo: pairs.into_iter().collect(),
                read_failed: false,
            },
            (n, p) => {
                tracing::debug!(
                    names_err = ?n.err(),
                    pairs_err = ?p.err(),
                    "zone catalog read failed"
                );
                Self {
                    read_failed: true,
                    ..Self::default()
                }
            }
        }
    }
}
