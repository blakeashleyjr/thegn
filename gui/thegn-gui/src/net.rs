//! The network seam: what the app asks for ([`NetCmd`]), what comes back
//! ([`NetEvent`]), and the per-pane terminal state the driver writes into.
//!
//! The app never awaits anything. It hands commands to a [`NetDriver`]
//! (fire-and-forget), and the driver — the live control client
//! (`live.rs`) or the scripted demo (`demo.rs`), running on the net thread
//! natively or on the browser's event loop — answers through a [`NetSink`]:
//! events go on a channel and the UI loop's [`Waker`] is pulsed.
//!
//! Pane bytes do NOT travel as events. The driver feeds them straight into
//! the pane's [`PaneTerm`] (its emulator, behind a mutex) and sets the
//! pane's dirty flag; the waker is pulsed only on a clean→dirty transition,
//! so a burst of deltas is one wake, and the pacer turns pending output into
//! at most one frame per refresh interval. An idle session wakes nothing.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use thegn_client::SessionInfo;
pub use thegn_proto::control_dto::{BindingSetReq, BindingsReply, ConnectionActionReq};
use thegn_proto::control_dto::{
    GitDiffAgainst, GitDiffFileBody, GitDiffReply, GitStageHunk, GitStageTarget, GitSyncOp,
};
use thegn_proto::control_dto::{MAX_PTY_COLS, MAX_PTY_ROWS, WorktreeInfo};
use thegn_term::damage::Damage;
use thegn_term::emulator::{AlacrittyEmulator, PaneEmulator};
use thegn_term::events::TermEvent;
use thegn_term::input::TermModes;
use thegn_term::rich::RichSnapshot;
use thegn_ui_core::Waker;
use thegn_ui_core::predict::{Predictor, ScreenState};

pub use thegn_ui_core::PaneId;

/// Scrollback lines each pane's local emulator keeps.
pub const SCROLLBACK: usize = 5000;

/// A geometry the local emulator may allocate: `1..=MAX_PTY_ROWS` by
/// `1..=MAX_PTY_COLS`. Anything a daemon (or a stale layout) names outside it
/// is clamped, never allocated as asked: the emulator holds `rows x cols`
/// cells, so an unchecked 65535 x 65535 is tens of gigabytes. The stream layer
/// already refuses out-of-range snapshots; this is the allocation site's own
/// guard.
pub fn clamp_geometry(rows: u16, cols: u16) -> (u16, u16) {
    (rows.clamp(1, MAX_PTY_ROWS), cols.clamp(1, MAX_PTY_COLS))
}

pub mod bindings;
mod channel;
pub mod facts;
pub mod fault;
mod keymodes;
pub mod launch;
mod pending;
pub mod review;
pub mod session_actions;
mod sidebar;
mod view;
pub mod views;

pub use channel::{PaneChannel, PaneTx};
pub use fault::{Affects, Fault};
pub use keymodes::KeyModeScan;
pub use pending::{MAX_PENDING_INPUT, Pending, PendingQueue};
pub use sidebar::{RenameTarget, SidebarCmd, SidebarOp};
pub use view::{Meta, PaneView, merge_damage};
pub use views::{
    ConfigData, DaemonTheme, PanelPart, PanelSection, Publisher, StatusSummary, Topic, ViewBody,
};

/// One pane's terminal. The **parser side** (the driver, on the net thread)
/// owns it: it feeds bytes, and after a batch calls [`Self::publish`], which
/// copies the grid once under the emulator lock into a scratch snapshot and
/// swaps it into a shared slot. The **UI side** never parses and never reads
/// the emulator while it builds display lists: it calls [`Self::take_view`]
/// (an O(1) swap under a short lock) and reads its own [`PaneView`].
///
/// The raw emulator stays reachable through [`Self::lock`] for tests and
/// the few UI commands that mutate it (scroll, resize); those go through
/// methods here that republish, so the slot never goes stale.
pub struct PaneTerm {
    emu: Mutex<AlacrittyEmulator>,
    /// Predictive local echo. Lock order: `emu` then `predict`.
    predict: Mutex<Predictor>,
    /// Base of the predictor's millisecond clock.
    predict_clock: web_time::Instant,
    /// Parser-side buffer the next publication is filled into.
    scratch: Mutex<RichSnapshot>,
    shared: Mutex<view::Slot>,
    /// Terminal events drained at publish time, bounded.
    events: Mutex<Vec<TermEvent>>,
    /// `modifyOtherKeys`, which the emulator does not track (see [`KeyModeScan`]).
    key_modes: Mutex<KeyModeScan>,
    /// Bytes were fed since the last publication.
    unpublished: AtomicBool,
    dirty: AtomicBool,
}

impl std::fmt::Debug for PaneTerm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PaneTerm")
            .field("dirty", &self.dirty.load(Ordering::Relaxed))
            .finish()
    }
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl PaneTerm {
    /// A blank `rows × cols` terminal.
    pub fn new(rows: u16, cols: u16) -> Arc<Self> {
        let (rows, cols) = clamp_geometry(rows, cols);
        let term = Arc::new(Self {
            emu: Mutex::new(AlacrittyEmulator::new(rows, cols, SCROLLBACK)),
            predict: Mutex::new(Predictor::new()),
            predict_clock: web_time::Instant::now(),
            scratch: Mutex::new(RichSnapshot::default()),
            shared: Mutex::new(view::Slot::default()),
            events: Mutex::new(Vec::new()),
            key_modes: Mutex::new(KeyModeScan::new()),
            unpublished: AtomicBool::new(false),
            dirty: AtomicBool::new(true),
        });
        term.publish();
        term
    }

    /// Lock the emulator (recovering from a poisoned lock: a panicked driver
    /// task must not take the window down). The UI must not hold this while
    /// building display lists; it reads [`Self::take_view`] instead.
    pub fn lock(&self) -> MutexGuard<'_, AlacrittyEmulator> {
        locked(&self.emu)
    }

    /// Copy the emulator's state into the shared slot (and drain its events).
    /// Returns whether anything changed on screen or any event arrived.
    pub fn publish(&self) -> bool {
        let mut emu = self.lock();
        self.commit(&mut emu, true)
    }

    /// [`Self::publish`] with the emulator lock already held. `events`: drain
    /// the terminal events too (only the parser side does).
    fn commit(&self, emu: &mut AlacrittyEmulator, events: bool) -> bool {
        self.unpublished.store(false, Ordering::Release);
        let mut scratch = locked(&self.scratch);
        let mut damage = Damage::default();
        emu.rich_snapshot_damage_into(&mut scratch, &mut damage);
        let modes = TermModes::from_emulator(&*emu, locked(&self.key_modes).extended_keys());
        let alt = emu.alt_screen();
        let (selection, matches) = (emu.selection_range(), emu.matches_in_viewport());
        let mut news = !damage.is_empty();
        if events {
            let drained = emu.take_events();
            if !drained.is_empty() {
                news = true;
                let mut q = locked(&self.events);
                q.extend(drained);
                let over = q.len().saturating_sub(thegn_term::events::EVENT_QUEUE_CAP);
                q.drain(..over);
            }
        }
        let mut slot = locked(&self.shared);
        if damage.is_empty() {
            slot.set_modes(modes, alt);
        } else {
            slot.publish(&mut scratch, damage, modes, alt);
            slot.set_overlays(selection, matches);
        }
        news
    }

    /// Republish after the UI changed the emulator's selection or search: the
    /// view reads both from the published [`PaneView`], so the change must
    /// reach it (the emulator reports it as damage).
    pub fn republish(&self) {
        let mut emu = self.lock();
        self.commit(&mut emu, false);
    }

    /// The UI's read: swap the pending view into `out`. `false` when nothing
    /// changed since the last take. Holds a lock for a pointer swap only.
    ///
    /// Bytes fed but not yet published (a caller that skipped
    /// [`Self::publish`]) are published here first, so a read is never stale.
    pub fn take_view(&self, out: &mut PaneView) -> bool {
        if self.unpublished.load(Ordering::Acquire) {
            self.publish();
        }
        locked(&self.shared).take(out)
    }

    /// Terminal events (title, bell, notification, clipboard store) published
    /// since the last call, oldest first.
    pub fn take_term_events(&self) -> Vec<TermEvent> {
        std::mem::take(&mut *locked(&self.events))
    }

    /// The first snapshot of an attach replaces the screen: a fresh emulator,
    /// then a replay of `bytes`.
    pub fn reset(&self, rows: u16, cols: u16, bytes: &[u8]) {
        let (rows, cols) = clamp_geometry(rows, cols);
        let mut fresh = AlacrittyEmulator::new(rows, cols, SCROLLBACK);
        fresh.advance(bytes);
        let mut emu = self.lock();
        locked(&self.predict).clear();
        *emu = fresh;
        {
            let mut keys = locked(&self.key_modes);
            keys.reset();
            keys.feed(bytes);
        }
        self.commit(&mut emu, true);
    }

    /// A later snapshot of the same attach (a resync after a gap, a
    /// reconnect) replaces the screen but KEEPS scrollback: the daemon sends
    /// screen-only snapshots on a reconnect, so history is not duplicated.
    pub fn resync(&self, rows: u16, cols: u16, bytes: &[u8]) {
        let (rows, cols) = clamp_geometry(rows, cols);
        let mut emu = self.lock();
        locked(&self.predict).clear();
        emu.apply_snapshot(rows, cols, bytes);
        locked(&self.key_modes).feed(bytes);
        self.commit(&mut emu, true);
    }

    /// Feed output bytes. Does not publish: the driver batches, then calls
    /// [`Self::publish`] (or [`crate::net::NetSink::pane_output`]).
    pub fn feed(&self, bytes: &[u8]) {
        let mut emu = self.lock();
        emu.advance(bytes);
        let emu_ref = &*emu;
        let (r, c) = emu_ref.cursor();
        let cell = |r: usize, c: usize| {
            let (r, c) = (u16::try_from(r).ok()?, u16::try_from(c).ok()?);
            emu_ref.cell(r, c).map(|g| g.text)
        };
        locked(&self.predict).on_server_output(
            self.predict_now_ms(),
            (r as usize, c as usize),
            &cell,
        );
        locked(&self.key_modes).feed(bytes);
        self.unpublished.store(true, Ordering::Release);
    }

    /// Assume the program already runs `modifyOtherKeys` at `level`, until its
    /// own output says otherwise. For a program known to enable it at startup
    /// (thegn's TUI) whose screen snapshot may not replay the mode.
    pub fn assume_modify_other_keys(&self, level: u8) {
        locked(&self.key_modes).assume(level);
    }

    /// Resize the local emulator and republish.
    pub fn resize(&self, rows: u16, cols: u16) {
        let (rows, cols) = clamp_geometry(rows, cols);
        let mut emu = self.lock();
        locked(&self.predict).clear();
        emu.resize(rows, cols);
        self.commit(&mut emu, false);
    }

    /// Scroll the local view by `lines` (positive = back into history),
    /// republish, and return the new offset.
    pub fn scroll_by(&self, lines: i32) -> usize {
        let mut emu = self.lock();
        if lines > 0 {
            emu.scroll_up(lines as usize);
        } else if lines < 0 {
            emu.scroll_down(lines.unsigned_abs() as usize);
        }
        self.commit(&mut emu, false);
        emu.scrollback()
    }

    /// Return the view to the live tail and republish.
    pub fn scroll_reset(&self) {
        let mut emu = self.lock();
        emu.scroll_reset();
        self.commit(&mut emu, false);
    }

    /// The emulator's `(rows, cols)` (a brief lock; never held while drawing).
    pub fn size(&self) -> (u16, u16) {
        self.lock().size()
    }

    fn predict_now_ms(&self) -> u64 {
        self.predict_clock.elapsed().as_millis() as u64
    }

    /// Input bytes were sent: time them and, when the gate is open, extend the
    /// overlay. Printable text predicts each char; a lone DEL/BS pops one;
    /// anything else (Enter, control, escape sequences, non-UTF-8) flushes.
    /// Returns whether the overlay changed (the caller damages the pane).
    pub fn predict_input(&self, bytes: &[u8]) -> bool {
        let now = self.predict_now_ms();
        let emu = self.lock();
        let mut p = locked(&self.predict);
        if bytes == [0x7f] || bytes == [0x08] {
            let had = !p.is_empty();
            p.on_backspace();
            return had;
        }
        if let Ok(text) = std::str::from_utf8(bytes)
            && text.chars().all(|c| !c.is_control())
        {
            let (row, col) = emu.cursor();
            let (_, cols) = emu.size();
            let state = ScreenState {
                alt_screen: emu.alt_screen(),
                app_mode: emu.application_cursor(),
                cursor_row: row as usize,
                cursor_col: col as usize,
                cols: cols as usize,
            };
            let cursor = (state.cursor_row, state.cursor_col);
            let mut changed = false;
            for c in text.chars() {
                if p.should_predict(&state) {
                    p.on_key(c, now, cursor);
                    changed = true;
                } else {
                    p.note_key(now, cursor, c);
                }
            }
            return changed;
        }
        let had = !p.is_empty();
        p.on_enter();
        had
    }

    /// Copy the current predicted characters into `out`, clearing it first.
    pub fn predicted_into(&self, out: &mut Vec<char>) {
        out.clear();
        out.extend_from_slice(locked(&self.predict).pending());
    }

    #[cfg(test)]
    pub(crate) fn predict_seed_slow(&self) {
        self.feed(b"$ a");
        let emu = self.lock();
        let (row, col) = emu.cursor();
        let mut predictor = locked(&self.predict);
        predictor.on_key('a', 0, (row as usize, col as usize - 1));
        predictor.on_server_output(320, (row as usize, col as usize), &|r, c| {
            let (r, c) = (u16::try_from(r).ok()?, u16::try_from(c).ok()?);
            emu.cell(r, c).map(|cell| cell.text)
        });
    }

    /// Rows scrolled back into history (`0` = live tail).
    pub fn display_offset(&self) -> usize {
        self.lock().scrollback()
    }

    /// The input modes the program set (a brief lock).
    pub fn modes(&self) -> TermModes {
        TermModes::from_emulator(&*self.lock(), locked(&self.key_modes).extended_keys())
    }

    /// The alternate screen is showing (a brief lock).
    pub fn alt_screen(&self) -> bool {
        self.lock().alt_screen()
    }

    /// The publication counter, after publishing whatever was fed but not yet
    /// published: it changes exactly when the screen (or the selection, the
    /// scroll position, a resize) did. A consumer that caches something
    /// derived from a [`Self::snapshot_full`] reuses it while this holds still.
    pub fn seq(&self) -> u64 {
        if self.unpublished.load(Ordering::Acquire) {
            self.publish();
        }
        locked(&self.shared).meta.seq
    }

    /// A full copy of the visible grid for a consumer that is not drawing it
    /// (a link scan, `copy-pane`): the one place besides the drawing path that
    /// reads the emulator's cells. Returns the [`Self::seq`] it is a copy of.
    pub fn snapshot_full(&self, out: &mut RichSnapshot) -> u64 {
        let seq = self.seq();
        self.lock().rich_snapshot_into(out);
        seq
    }

    /// Facts of the latest publication, readable without taking the view.
    pub fn meta(&self) -> Meta {
        locked(&self.shared).meta
    }

    /// When the open synchronized update expires (the driver must wake then
    /// and call [`Self::poll_sync_timeout`]); `None` when none is open.
    pub fn sync_deadline(&self) -> Option<web_time::Instant> {
        self.lock().sync_deadline()
    }

    /// End an expired synchronized update and publish what it held back.
    pub fn poll_sync_timeout(&self) -> bool {
        let mut emu = self.lock();
        if !emu.poll_sync_timeout() {
            return false;
        }
        self.commit(&mut emu, true);
        true
    }

    /// Mark dirty; true on the clean→dirty transition (the caller wakes then).
    pub fn mark_dirty(&self) -> bool {
        !self.dirty.swap(true, Ordering::AcqRel)
    }

    /// Clear and return the dirty flag (the UI, once per wake).
    pub fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::AcqRel)
    }
}

/// The connection to the daemon, as the masthead shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnState {
    /// Before the first answer.
    Connecting,
    /// The event feed is up.
    Connected,
    /// The transport dropped; the client is backing off.
    Reconnecting(String),
    /// Could not connect (the driver keeps retrying with backoff).
    Failed(String),
    /// Built-in demo data; no daemon.
    Demo,
    /// Paired, but the daemon holds this browser's token until an operator
    /// approves it. The token is kept and the client is retrying.
    AwaitingApproval,
}

impl ConnState {
    /// Short masthead label.
    pub fn label(&self) -> &str {
        match self {
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::Reconnecting(_) => "reconnecting",
            Self::Failed(_) => "offline",
            Self::Demo => "demo",
            Self::AwaitingApproval => "awaiting approval",
        }
    }
}

/// The optional behaviour a daemon advertised in its `Hello.features`. A
/// daemon that predates a feature simply does not list it, and everything
/// that depends on it must degrade instead of assuming.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DaemonFeatures {
    /// Revisioned view topics (`views.v1`).
    pub views_v1: bool,
    /// The daemon refuses input and resizes from observer attaches
    /// (`observer-readonly`); without it the client's own refusal is the
    /// only guard.
    pub observer_readonly: bool,
    /// The `sidebar` view topic and the sidebar verbs (`sidebar.v1`):
    /// per-worktree badges, folders, pins, reordering, removing and renaming.
    pub sidebar_v1: bool,
    /// Run/job CI controls (`ci-control.v1`).
    pub ci_control_v1: bool,
    /// Rich PR reviews and thread view (`review.v1`).
    pub review_v1: bool,
    /// The staged/unstaged diff controls (`git-index.v1`).
    pub git_index_v1: bool,
    /// Reviewed discard revalidates the reviewed classification and preserves
    /// staged content (`git-discard.v1`).
    pub git_discard_v1: bool,
    /// Daemon notification view and mark-read routes (`notifications.v1`).
    pub notifications_v1: bool,
    /// Workspace search and guarded replacement (`search.v1`).
    pub search_v1: bool,
    /// Read-only pipeline topic (`pipeline.v1`).
    pub pipeline_v1: bool,
    /// Read-only shares topic (`shares.v1`).
    pub shares_v1: bool,
    /// Monthly calendar projections (`calendar.v1`).
    pub calendar_v1: bool,
    /// The plugin runtime's `plugins` topic: counters and status-bar
    /// segments (`plugins.v1`).
    pub plugins_v1: bool,
}

impl DaemonFeatures {
    /// The feature name of [`Self::sidebar_v1`].
    pub const SIDEBAR_V1: &'static str = thegn_proto::features::FEATURE_SIDEBAR_V1;
    /// The feature name of [`Self::views_v1`].
    pub const VIEWS_V1: &'static str = thegn_proto::features::FEATURE_VIEWS_V1;
    /// The feature name of [`Self::observer_readonly`].
    pub const OBSERVER_READONLY: &'static str = thegn_proto::features::FEATURE_OBSERVER_READONLY;
    pub const CI_CONTROL_V1: &'static str = thegn_proto::features::FEATURE_CI_CONTROL_V1;
    pub const REVIEW_V1: &'static str = thegn_proto::features::FEATURE_REVIEW_V1;
    pub const GIT_INDEX_V1: &'static str = thegn_proto::features::FEATURE_GIT_INDEX_V1;
    pub const GIT_DISCARD_V1: &'static str = thegn_proto::features::FEATURE_GIT_DISCARD_V1;
    pub const NOTIFICATIONS_V1: &'static str = thegn_proto::features::FEATURE_NOTIFICATIONS_V1;
    pub const SEARCH_V1: &'static str = thegn_proto::features::FEATURE_SEARCH_V1;
    pub const PIPELINE_V1: &'static str = thegn_proto::features::FEATURE_PIPELINE_V1;
    pub const SHARES_V1: &'static str = thegn_proto::features::FEATURE_SHARES_V1;
    pub const CALENDAR_V1: &'static str = thegn_proto::features::FEATURE_CALENDAR_V1;
    pub const PLUGINS_V1: &'static str = thegn_proto::features::FEATURE_PLUGINS_V1;

    /// Read a greeting's feature list.
    pub fn from_hello(features: &[String]) -> Self {
        let has = |n: &str| features.iter().any(|f| f == n);
        Self {
            views_v1: has(Self::VIEWS_V1),
            observer_readonly: has(Self::OBSERVER_READONLY),
            sidebar_v1: has(Self::SIDEBAR_V1),
            ci_control_v1: has(Self::CI_CONTROL_V1),
            review_v1: has(Self::REVIEW_V1),
            git_index_v1: has(Self::GIT_INDEX_V1),
            git_discard_v1: has(Self::GIT_DISCARD_V1),
            notifications_v1: has(Self::NOTIFICATIONS_V1),
            search_v1: has(Self::SEARCH_V1),
            pipeline_v1: has(Self::PIPELINE_V1),
            shares_v1: has(Self::SHARES_V1),
            calendar_v1: has(Self::CALENDAR_V1),
            plugins_v1: has(Self::PLUGINS_V1),
        }
    }
}

/// One pane's attach state, as its header shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneStatus {
    /// Opening / attaching.
    Connecting,
    /// Attached; the PTY is `cols × rows`.
    Attached { cols: u16, rows: u16 },
    /// Transport lost; resnapshot follows.
    Reconnecting(String),
    /// The session ended.
    Exited(Option<i32>),
    /// The attach failed or ended unexpectedly.
    Error(String),
}

impl PaneStatus {
    /// Short header label.
    pub fn label(&self) -> String {
        match self {
            Self::Connecting => "connecting…".into(),
            Self::Attached { cols, rows } => format!("{cols}×{rows}"),
            Self::Reconnecting(_) => "reconnecting…".into(),
            Self::Exited(Some(c)) => format!("exited {c}"),
            Self::Exited(None) => "exited".into(),
            Self::Error(e) => format!("error: {e}"),
        }
    }
}

/// One changed file (`git.status`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitFile {
    /// Porcelain two-letter code.
    pub code: String,
    /// Path relative to the worktree.
    pub path: String,
    /// The file's worktree blob id as the daemon listed it: what a discard of
    /// this row must echo as `expected_blob`. Empty when the daemon gave none
    /// (a deleted file, a directory, a symlink, a row past its cap, a remote
    /// worktree), in which case the file cannot be discarded from here.
    pub blob: String,
}

/// Git status files and the index tree read with them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GitStatus {
    pub files: Vec<GitFile>,
    pub index_tree: Option<String>,
}

impl GitFile {
    /// Whether the index column of the porcelain code shows a change staged
    /// for the next commit (untracked, ignored and untouched files are not).
    /// A code that is not the two-letter form is not guessed at.
    pub fn is_staged(&self) -> bool {
        let mut c = self.code.chars();
        matches!((c.next(), c.next()), (Some(x), Some(_)) if !matches!(x, ' ' | '?' | '!'))
    }

    /// Whether the worktree column shows a change not yet staged (an
    /// untracked file counts: staging it is what adds it).
    pub fn is_unstaged(&self) -> bool {
        let mut c = self.code.chars();
        matches!((c.next(), c.next()), (Some(_), Some(y)) if !matches!(y, ' ' | '!'))
    }

    /// An untracked file (`??`): a discard of it deletes the file.
    pub fn is_untracked(&self) -> bool {
        self.code == "??"
    }
}

/// A worktree's PR (`pr.status`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrInfo {
    /// PR number.
    pub number: u64,
    /// Title.
    pub title: String,
    /// `OPEN` / `CLOSED` / `MERGED`.
    pub state: String,
    /// Draft.
    pub draft: bool,
}

/// One CI run (`ci.runs`; the run JSON is provider-shaped, read loosely).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CiRun {
    /// Workflow / pipeline name.
    pub name: String,
    /// Status or conclusion word.
    pub state: String,
}

/// Why a panel part has no data, as a short human state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelErrKind {
    /// The daemon has no provider for it (HTTP 412 / 501).
    NotConfigured,
    /// Nothing there (HTTP 404).
    None,
    /// Network or another error.
    Unavailable,
}

impl PanelErrKind {
    /// The panel's word for it.
    pub fn label(self) -> &'static str {
        match self {
            Self::NotConfigured => "not configured",
            Self::None => "none",
            Self::Unavailable => "unavailable",
        }
    }
}

/// A panel part's failure: the state, plus the detail (shown on its own
/// wrapped line only for `Unavailable`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanelErr {
    /// The short state.
    pub kind: PanelErrKind,
    /// The raw detail.
    pub detail: String,
}

impl PanelErr {
    /// Classify a control API failure by HTTP status / error code.
    pub fn classify(status: Option<u16>, code: Option<&str>, detail: impl Into<String>) -> Self {
        let kind = match (status, code) {
            (Some(412 | 501), _)
            | (_, Some("failed_precondition" | "not_implemented" | "unimplemented")) => {
                PanelErrKind::NotConfigured
            }
            (Some(404), _) | (_, Some("not_found")) => PanelErrKind::None,
            _ => PanelErrKind::Unavailable,
        };
        Self {
            kind,
            detail: detail.into(),
        }
    }

    /// From a client error.
    pub fn from_client(e: &thegn_client::ClientError) -> Self {
        match e {
            thegn_client::ClientError::Http {
                status,
                code,
                message,
            } => Self::classify(Some(*status), code.as_deref(), message.clone()),
            other => Self::classify(None, None, other.to_string()),
        }
    }
}

/// The right panel's facts for one worktree; each part degrades on its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanelData {
    /// Changed files, or why they are unavailable.
    pub git: Result<Vec<GitFile>, PanelErr>,
    /// Index tree reported with the staged set; commits use it as a guard.
    pub index_tree: Option<String>,
    /// The PR (None: no PR for this worktree), or why unavailable.
    pub pr: Result<Option<PrInfo>, PanelErr>,
    /// Recent CI runs, or why unavailable.
    pub ci: Result<Vec<CiRun>, PanelErr>,
}

impl PanelData {
    /// Parse `git.status` / `pr.status` / `ci.runs` replies for `worktree`.
    pub fn from_json(
        worktree: &str,
        git: Result<serde_json::Value, PanelErr>,
        pr: Result<serde_json::Value, PanelErr>,
        ci: Result<serde_json::Value, PanelErr>,
    ) -> Self {
        let s = |v: &serde_json::Value, k: &str| {
            v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string()
        };
        let index_tree = git
            .as_ref()
            .ok()
            .and_then(|v| v.get("index_tree"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let git = git.map(|v| {
            v.get("files")
                .and_then(|f| f.as_array())
                .map(|files| {
                    files
                        .iter()
                        .map(|f| GitFile {
                            code: s(f, "code"),
                            path: s(f, "path"),
                            blob: s(f, "blob"),
                        })
                        .collect()
                })
                .unwrap_or_default()
        });
        let pr = pr.map(|v| {
            v.get("prs").and_then(|p| p.as_array()).and_then(|rows| {
                rows.iter()
                    .find(|r| r.get("worktree").and_then(|w| w.as_str()) == Some(worktree))
                    .map(|r| PrInfo {
                        number: r.get("number").and_then(|n| n.as_u64()).unwrap_or(0),
                        title: s(r, "title"),
                        state: s(r, "state"),
                        draft: r.get("is_draft").and_then(|d| d.as_bool()).unwrap_or(false),
                    })
            })
        });
        let ci = ci.map(|v| {
            v.get("runs")
                .and_then(|r| r.as_array())
                .map(|runs| {
                    runs.iter()
                        .map(|r| {
                            let pick = |keys: &[&str]| {
                                keys.iter()
                                    .map(|k| s(r, k))
                                    .find(|x| !x.is_empty())
                                    .unwrap_or_else(|| "?".to_string())
                            };
                            CiRun {
                                name: pick(&["name", "workflow", "workflow_name", "title", "id"]),
                                state: pick(&["conclusion", "status", "state"]),
                            }
                        })
                        .collect()
                })
                .unwrap_or_default()
        });
        Self {
            git,
            index_tree,
            pr,
            ci,
        }
    }
}

/// A tool tab's program: a configured tool the client asks the daemon to run
/// by name (the authority resolves the argv).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolKind {
    /// `lazygit`.
    Lazygit,
    /// The user's `$EDITOR` (`vi` when unset).
    Editor,
    /// The `yazi` file manager (the worktree drawer's files occupant).
    Yazi,
}

impl ToolKind {
    /// The `PaneSlot::tool` name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Lazygit => "lazygit",
            Self::Editor => "editor",
            Self::Yazi => "yazi",
        }
    }

    /// The tool for a `PaneSlot::tool` name.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "lazygit" => Some(Self::Lazygit),
            "editor" => Some(Self::Editor),
            "yazi" => Some(Self::Yazi),
            _ => None,
        }
    }
}

/// What a freshly opened session runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OpenKind {
    /// The user's shell.
    #[default]
    Shell,
    /// thegn's own TUI, for TUI mode (`app::tui_mode`).
    Tui,
    /// A tool tab (lazygit, the editor).
    Tool(ToolKind),
}

/// What the app asks the driver to do. Fire-and-forget; results come back
/// as [`NetEvent`]s.
#[derive(Debug)]
pub enum NetCmd {
    /// Ask for a fresh body of every topic held (a re-list on the poll path,
    /// a resubscribe on the stream).
    Refresh,
    /// Follow `topic` (idempotent). Subscribing to a topic already followed
    /// asks for a fresh body of it: the daemon's own resynchronise rule, and
    /// what the poll path does for a debounced panel refresh.
    Subscribe(Topic),
    /// Stop following `topic`.
    Unsubscribe(Topic),
    /// Attach `session` into `pane` (replacing any attach the pane holds).
    Attach {
        /// The pane.
        pane: PaneId,
        /// Its terminal.
        term: Arc<PaneTerm>,
        /// Session id.
        session: String,
        /// Interactive (types and resizes) or observer (watches only).
        interactive: bool,
        /// Requested size (interactive only; observers get the PTY's own).
        rows: u16,
        /// Requested columns.
        cols: u16,
    },
    /// Open a fresh shell session and attach it interactively into `pane`.
    Open {
        /// The pane.
        pane: PaneId,
        /// Its terminal.
        term: Arc<PaneTerm>,
        /// Worktree hint (also the working directory).
        worktree: Option<String>,
        /// Rows.
        rows: u16,
        /// Columns.
        cols: u16,
        /// What the session runs.
        kind: OpenKind,
    },
    /// Drop `pane`'s attach (the session keeps running).
    Detach {
        /// The pane.
        pane: PaneId,
    },
    /// Input bytes for `pane` (interactive attaches only).
    Input {
        /// The pane.
        pane: PaneId,
        /// Encoded bytes.
        bytes: Vec<u8>,
    },
    /// A one-shot paste frame for `pane`; never replayed after reconnect.
    Paste {
        /// The pane.
        pane: PaneId,
        /// Text from the clipboard.
        text: String,
    },
    /// Resize `pane`'s PTY (interactive attaches only).
    Resize {
        /// The pane.
        pane: PaneId,
        /// Rows.
        rows: u16,
        /// Columns.
        cols: u16,
    },
    /// Kill a session's process.
    Kill {
        /// Session id.
        session: String,
    },
    /// Invoke one of the daemon's existing catalog action routes.
    SessionAction(session_actions::Invoke),
    /// Mark a daemon notification read.
    NotificationRead { id: i64, req: u64 },
    /// Mark all daemon notifications read.
    NotificationReadAll { req: u64 },
    /// A sidebar request: create, remove, file, pin, reorder. The answer is a
    /// [`NetEvent::SidebarResult`] with the same id.
    Sidebar(SidebarOp),
    /// Fetch one page of a worktree's changed-file list. Every git and review
    /// request carries the `req` the app issued it under (see
    /// [`crate::app::reqs`]); the reply echoes it, so a slow answer to an older
    /// request is recognised and dropped instead of overwriting a newer one.
    GitDiffList {
        worktree: String,
        offset: usize,
        req: u64,
    },
    /// Fetch a changed-file list against a selected git tree.
    GitDiffListAgainst {
        worktree: String,
        against: GitDiffAgainst,
        offset: usize,
        req: u64,
    },
    /// Fetch one file's hunks on demand.
    GitDiffFile {
        worktree: String,
        path: String,
        offset: usize,
        req: u64,
    },
    /// Fetch hunks against a selected git tree.
    GitDiffFileAgainst {
        worktree: String,
        path: String,
        against: GitDiffAgainst,
        offset: usize,
        req: u64,
    },
    /// Stage or unstage paths.
    GitStage {
        worktree: String,
        paths: Vec<String>,
        staged: bool,
        req: u64,
    },
    /// Stage or unstage selected hunk/line ranges.
    GitStageLines {
        worktree: String,
        path: String,
        target: GitStageTarget,
        diff_id: String,
        hunks: Vec<GitStageHunk>,
        req: u64,
    },
    /// Unstage selected paths, or the whole index.
    GitUnstage {
        worktree: String,
        paths: Vec<String>,
        all: bool,
        req: u64,
    },
    /// Discard the selected files after explicit confirmation.
    GitDiscard {
        worktree: String,
        files: Vec<thegn_proto::control_dto::GitDiscardFile>,
        req: u64,
    },
    /// Re-run a provider CI run (`POST /v1/ci/rerun`).
    CiRerun {
        worktree: String,
        run_id: String,
        scope: thegn_proto::control_dto::CiRerunScope,
        req: u64,
    },
    /// Cancel a provider CI run (`POST /v1/ci/cancel`).
    CiCancel {
        worktree: String,
        run_id: String,
        req: u64,
    },
    /// Trigger a provider workflow (`POST /v1/ci/trigger`).
    CiTrigger {
        worktree: String,
        workflow: String,
        inputs: Vec<(String, String)>,
        req: u64,
    },
    /// Commit the staged files. The app has already checked the staged set it
    /// shows is live and non-empty.
    GitCommit {
        worktree: String,
        message: String,
        /// Index tree the staged-set preview was derived from.
        expected_index_tree: Option<String>,
        req: u64,
    },
    /// Fetch, pull or push.
    GitSync {
        worktree: String,
        op: GitSyncOp,
        req: u64,
    },
    /// Read PR, CI, merge-queue, or issue data through existing control routes.
    ReviewFetch {
        surface: ReviewSurface,
        worktree: String,
        req: u64,
    },
    /// Read the active worktree's account, bundle and identity bindings.
    BindingsList { worktree: String, req: u64 },
    /// Apply one selected binding.
    BindingsSet { body: BindingSetReq, req: u64 },
    /// Apply one confirmed account or agent-access control (`connections.act`).
    ConnectionAct { body: ConnectionActionReq, req: u64 },
    /// Fetch the selected check's bounded log using the existing CI route.
    ReviewLogs {
        worktree: String,
        run: String,
        job: String,
        req: u64,
    },
    /// Search one selected worktree or all registered worktrees.
    SearchQuery {
        body: thegn_proto::control_dto::SearchQueryReq,
        generation: u64,
    },
    /// Preview or apply one guarded replacement plan.
    SearchReplace {
        body: thegn_proto::control_dto::SearchReplaceReq,
        generation: u64,
    },
    /// Fetch the launch catalog.
    LaunchCatalog { generation: u64 },
    /// Open a daemon catalog entry in the selected worktree.
    LaunchOpen {
        body: thegn_proto::control_dto::LaunchOpenReq,
        generation: u64,
    },
    /// Open the drawer's program in a fresh daemon session. Unlike
    /// [`NetCmd::Open`] it is never abandoned: the driver always finishes the
    /// call and answers [`NetEvent::DrawerOpened`] with the same `token`, so a
    /// launch the app has since forgotten still has its session ended.
    OpenDrawer {
        /// Which launch this is (unique per launch).
        token: u64,
        /// The worktree it runs in (also its working directory).
        worktree: String,
        /// Rows.
        rows: u16,
        /// Columns.
        cols: u16,
        /// The program.
        tool: ToolKind,
    },
    /// Read a worktree's pinned isolation profile (`worktrees.sandbox_profile`).
    ReadSandboxProfile {
        /// Request number echoed in the answer.
        req: u64,
        /// The worktree.
        worktree: String,
    },
    /// Read the Info report for a worktree (`info.get`).
    ReadInfo {
        /// Request number echoed in the answer.
        req: u64,
        /// The worktree.
        worktree: String,
    },
    /// Read the selected worktree's fresh placement plan and recorded trace.
    ReadPlacementInspect { req: u64, worktree: String },
    /// Detach everything and stop.
    Shutdown,
}

/// What the driver reports.
#[derive(Clone, Debug)]
pub enum NetEvent {
    /// Connection state changed.
    Conn(ConnState),
    /// Result of `bindings.list`.
    BindingsList {
        req: u64,
        result: Result<BindingsReply, String>,
    },
    /// Result of `bindings.set`.
    BindingsSet {
        req: u64,
        result: Result<BindingsReply, String>,
    },
    /// Result of `connections.act`: the fresh listing.
    ConnectionAct {
        req: u64,
        result: Result<BindingsReply, String>,
    },
    /// The optional features the daemon advertised in its greeting (sent
    /// with every greeting: a reconnect may land on another daemon).
    Features(DaemonFeatures),
    /// Whether the daemon greeting included `launch.v1`.
    LaunchFeature(bool),
    /// The daemon greeted (`Hello.server`: host + version).
    Hello {
        /// Server identity.
        server: String,
    },
    /// A topic's whole current value. `(epoch, rev)` orders bodies of one
    /// topic: a higher epoch (a new connection or incarnation) or, within an
    /// epoch, a higher revision replaces the one held. Revision `0` marks an
    /// unversioned body (tests, a hand-built snapshot): always applied.
    View {
        /// The topic.
        topic: Topic,
        /// The connection or incarnation the body belongs to.
        epoch: u64,
        /// Its revision within the epoch.
        rev: u64,
        /// `Some(true)` means the body is persisted or retained across a
        /// reconnect; `None` means this daemon did not supply staleness.
        stale: Option<bool>,
        /// When the stale body was first known to be stale, if supplied.
        stale_since_ms: Option<u64>,
        /// The body.
        body: ViewBody,
    },
    /// The topic ended (it is gone, or this client may not read it).
    ViewGone {
        /// The topic.
        topic: Topic,
    },
    /// A session's agent activity state changed (`working`, `blocked`, …).
    Activity {
        /// Session id.
        session: String,
        /// State word.
        state: String,
    },
    /// An `Open` resolved to a session id.
    PaneSession {
        /// The pane.
        pane: PaneId,
        /// The new session.
        session: String,
    },
    /// A pane's attach state changed.
    PaneStatus {
        /// The pane.
        pane: PaneId,
        /// New state.
        status: PaneStatus,
    },
    /// A one-line notice for the status bar (an error the user should see).
    Notice(String),
    /// A mutation's reply was lost: it may have happened. Sent BEFORE the
    /// request's own result event. The app says so, re-reads what the request
    /// touches and keeps everything that could repeat it off until a fresh
    /// body has arrived (see [`crate::app::outcome`]). Never retried.
    OutcomeUnknown {
        /// The surface that must be re-read.
        affects: Affects,
        /// What was being done, for the status line ("git push").
        what: String,
    },
    /// The daemon rate-limited a READ; the driver will repeat it by itself
    /// after `retry_in_ms`. `what` is the read ("search"), `attempt` how many
    /// repeats have been scheduled (1-based).
    Throttled {
        /// The read.
        what: String,
        /// How long until the repeat.
        retry_in_ms: u64,
        /// Which repeat this is.
        attempt: u32,
    },
    /// The program in a pane emitted a terminal event (title, bell,
    /// notification, clipboard store). Terminal output is attacker-influenced:
    /// the app decides what each is allowed to do.
    Term {
        /// The pane.
        pane: PaneId,
        /// What happened.
        event: TermEvent,
    },
    /// A sidebar request finished (see [`NetCmd::Sidebar`]).
    SidebarResult {
        /// The request's id.
        id: u64,
        /// What it was, for the status line ("created worktree x").
        what: String,
        /// The path of the worktree it created, or the reason it failed.
        result: Result<Option<String>, String>,
    },
    /// A file-list page for the diff surface.
    GitDiffList {
        /// The request it answers (`0`: unversioned, always applied).
        req: u64,
        result: Result<GitDiffReply, String>,
    },
    /// One file's lazy hunk page.
    GitDiffFile {
        /// The request it answers.
        req: u64,
        result: Result<GitDiffFileBody, String>,
    },
    /// A path-specific diff page and its matching staging fingerprint.
    GitDiffFileFingerprint {
        req: u64,
        result: Result<(String, GitDiffFileBody), String>,
    },
    /// A git mutation completed, with its human result or error detail.
    GitResult {
        /// The request it answers.
        req: u64,
        operation: String,
        result: Result<String, MutationError>,
    },
    /// The answer to a discard: what was discarded and what the daemon left
    /// alone, with its reason for each file.
    GitDiscardResult {
        /// The request it answers.
        req: u64,
        result: Result<thegn_proto::control_dto::GitDiscardReply, MutationError>,
    },
    /// The answer to a CI rerun or cancel.
    CiResult {
        /// The request it answers.
        req: u64,
        /// What was asked.
        op: CiOp,
        /// The run it was asked of.
        run_id: String,
        result: Result<String, MutationError>,
    },
    /// Result of a review read request (`CheckLogs` answers `ReviewLogs`).
    ReviewData {
        /// The request it answers.
        req: u64,
        surface: ReviewSurface,
        result: Result<serde_json::Value, String>,
    },
    /// A paged workspace-search result.
    SearchQueryResult {
        generation: u64,
        result: Result<thegn_proto::control_dto::SearchQueryReply, MutationError>,
    },
    /// Replacement preview or apply result.
    SearchReplaceResult {
        generation: u64,
        result: Result<thegn_proto::control_dto::SearchReplaceReply, MutationError>,
    },
    /// Launch catalog read result.
    LaunchCatalogResult {
        generation: u64,
        result: Result<thegn_proto::control_dto::LaunchCatalogReply, MutationError>,
    },
    /// The answer to [`NetCmd::OpenDrawer`]: the new session's id, or why the
    /// daemon refused. `token` is the launch's own.
    DrawerOpened {
        token: u64,
        result: Result<String, String>,
    },
    /// The answer to [`NetCmd::ReadSandboxProfile`]: the pinned profile's wire
    /// name (`None` when nothing is pinned), or why it could not be read.
    SandboxProfileRead {
        req: u64,
        worktree: String,
        result: Result<Option<String>, String>,
    },
    /// The answer to [`NetCmd::ReadInfo`]: the daemon's reply (`schema`,
    /// `report`, `redacted`), or why it could not be read.
    InfoRead {
        req: u64,
        worktree: String,
        result: Result<serde_json::Value, String>,
    },
    /// Result of [`NetCmd::ReadPlacementInspect`], bound to its worktree.
    PlacementInspectRead {
        req: u64,
        worktree: String,
        result: Result<thegn_proto::control_dto::PlacementInspectReply, String>,
    },
    /// Launch open result.
    LaunchOpenResult {
        generation: u64,
        result: Result<thegn_proto::control_dto::LaunchOpenReply, MutationError>,
    },
    /// Completion of a catalog action invocation.
    SessionActionResult {
        /// Request generation echoed by the driver.
        req: u64,
        /// Action id.
        id: String,
        /// The route result or error.
        result: Result<serde_json::Value, String>,
    },
    /// Completion of a notification mutation.
    NotificationResult {
        req: u64,
        all: bool,
        id: Option<i64>,
        result: Result<(), String>,
    },
    /// The daemon definitively refused the stored token (revoked, expired or
    /// unknown): discard it. A token merely waiting for approval is
    /// [`NetEvent::AwaitingApproval`], never this.
    Unauthorized,
    /// The token is parked until an operator approves it; the driver keeps it
    /// and retries with backoff.
    AwaitingApproval,
    /// A pairing link names a daemon this browser has not chosen: ask the user
    /// before the code leaves the page. The answer goes back as
    /// `Effect::PairDecision`; the default is to cancel.
    PairConfirm {
        /// The full origin that would be paired with, verbatim.
        origin: String,
        /// Short reasons for care, one per line.
        warnings: Vec<String>,
    },
}

/// A control mutation the daemon (or the transport) refused: its stable error
/// code, when it sent one, and the words to show. Matching on the code, never
/// on the words, is how the app tells a stale diff from a missing provider op.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MutationError {
    /// The daemon's machine-readable code (`failed_precondition`,
    /// `unimplemented`, `forbidden_topic`, …); `None` for a transport failure.
    pub code: Option<String>,
    /// What to tell the user.
    pub message: String,
}

impl MutationError {
    /// From a client error, keeping the daemon's code. A lost mutation reply,
    /// a rate limit, work already running and a vanished thing carry their
    /// own code and words ([`Fault`]), so every caller reads them the same way
    /// whether the daemon or the client library reported them.
    pub fn from_client(e: &thegn_client::ClientError) -> Self {
        let fault = Fault::of(e);
        let (code, detail) = match e {
            thegn_client::ClientError::Http { code, message, .. } => {
                (code.clone(), message.clone())
            }
            other => (None, other.to_string()),
        };
        Self {
            code: code.or_else(|| fault.code().map(Into::into)),
            message: fault.text().unwrap_or(detail),
        }
    }

    /// How this failure changes what the app does next.
    pub fn fault(&self) -> Fault {
        Fault::classify(self.code.as_deref(), None, None)
    }

    /// A mutation whose reply was lost: it may have happened.
    pub fn is_outcome_unknown(&self) -> bool {
        self.fault() == Fault::OutcomeUnknown
    }

    /// The same work is already running.
    pub fn is_in_progress(&self) -> bool {
        self.fault() == Fault::InProgress
    }

    /// The thing the request named no longer exists.
    pub fn is_gone(&self) -> bool {
        self.fault() == Fault::Gone
    }

    /// The daemon asked the caller to come back later.
    pub fn is_rate_limited(&self) -> bool {
        matches!(self.fault(), Fault::RateLimited { .. })
    }

    /// The daemon's `failed_precondition` or `conflict`: the state the request
    /// was built from has moved on.
    pub fn is_precondition(&self) -> bool {
        matches!(
            self.code.as_deref(),
            Some("failed_precondition" | "conflict")
        )
    }

    /// The provider (or the daemon build) has no such operation.
    pub fn is_unimplemented(&self) -> bool {
        matches!(
            self.code.as_deref(),
            Some("unimplemented" | "not_implemented")
        )
    }
}

impl From<&str> for MutationError {
    fn from(message: &str) -> Self {
        Self {
            code: None,
            message: message.into(),
        }
    }
}

impl From<String> for MutationError {
    fn from(message: String) -> Self {
        Self {
            code: None,
            message,
        }
    }
}

impl std::fmt::Display for MutationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// A CI mutation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CiOp {
    /// Re-run every job.
    RerunAll,
    /// Re-run the failed jobs.
    RerunFailed,
    /// Re-run the failed or cancelled jobs.
    RerunFailedOrCancelled,
    /// Cancel the run.
    Cancel,
    /// Trigger a workflow.
    Trigger,
}

impl CiOp {
    /// The operation in words, for a toast.
    pub fn label(self) -> &'static str {
        match self {
            Self::RerunAll => "rerun all jobs",
            Self::RerunFailed => "rerun failed jobs",
            Self::RerunFailedOrCancelled => "rerun failed or cancelled jobs",
            Self::Cancel => "cancel",
            Self::Trigger => "trigger",
        }
    }
}

/// Review surface whose existing control route should be queried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewSurface {
    PullRequest,
    Checks,
    CheckLogs,
    Queues,
}

impl NetEvent {
    /// The worktree list as an unversioned body (tests; the demo and the poll
    /// path number theirs with a [`Publisher`]).
    pub fn worktrees(list: Vec<WorktreeInfo>) -> Self {
        Self::View {
            topic: Topic::Worktrees,
            epoch: 0,
            rev: 0,
            stale: None,
            stale_since_ms: None,
            body: ViewBody::Worktrees(list),
        }
    }

    /// The session roster as an unversioned body.
    pub fn sessions(roster: Vec<SessionInfo>) -> Self {
        Self::View {
            topic: Topic::Sessions,
            epoch: 0,
            rev: 0,
            stale: None,
            stale_since_ms: None,
            body: ViewBody::Sessions(roster),
        }
    }

    /// The sidebar detail as an unversioned body.
    pub fn sidebar(detail: crate::sidebar_state::SidebarDetail) -> Self {
        Self::View {
            topic: Topic::Sidebar,
            epoch: 0,
            rev: 0,
            stale: None,
            stale_since_ms: None,
            body: ViewBody::Sidebar(detail),
        }
    }

    /// `data` as `worktree`'s whole panel, unversioned.
    pub fn panel(worktree: impl Into<String>, data: PanelData) -> Self {
        Self::View {
            topic: Topic::panel(worktree),
            epoch: 0,
            rev: 0,
            stale: None,
            stale_since_ms: None,
            body: ViewBody::Panel(PanelPart::Whole(data)),
        }
    }
}

/// Fire-and-forget command channel into a running driver.
pub trait NetDriver {
    /// Queue `cmd`.
    fn send(&self, cmd: NetCmd);
}

/// The common driver handle: an unbounded channel the driver task drains.
#[derive(Clone)]
pub struct ChannelDriver(pub futures::channel::mpsc::UnboundedSender<NetCmd>);

impl NetDriver for ChannelDriver {
    fn send(&self, cmd: NetCmd) {
        if self.0.unbounded_send(cmd).is_err() {
            log::debug!("net driver gone; command dropped");
        }
    }
}

/// A driver that records commands (tests, and a shell before the net is up).
#[derive(Default)]
pub struct RecordingDriver(pub std::cell::RefCell<Vec<NetCmd>>);

impl NetDriver for RecordingDriver {
    fn send(&self, cmd: NetCmd) {
        self.0.borrow_mut().push(cmd);
    }
}

/// The driver's way back to the UI: an event channel plus the loop waker.
#[derive(Clone)]
pub struct NetSink {
    tx: std::sync::mpsc::Sender<NetEvent>,
    waker: Arc<dyn Waker>,
}

impl NetSink {
    /// A sink and the receiving end the UI drains on every wake.
    pub fn new(waker: Arc<dyn Waker>) -> (Self, std::sync::mpsc::Receiver<NetEvent>) {
        let (tx, rx) = std::sync::mpsc::channel();
        (Self { tx, waker }, rx)
    }

    /// Send an event and wake the loop.
    pub fn send(&self, ev: NetEvent) {
        if self.tx.send(ev).is_ok() {
            self.waker.wake();
        }
    }

    /// `term` has new content: publish it for the UI and wake, but only on
    /// the clean→dirty transition.
    pub fn pane_dirty(&self, term: &PaneTerm) {
        term.publish();
        if term.mark_dirty() {
            self.waker.wake();
        }
    }

    /// [`Self::pane_dirty`] for a pane the driver knows by id: the terminal
    /// events the output produced (title, bell, notification, clipboard
    /// store) go to the app as [`NetEvent::Term`].
    pub fn pane_output(&self, pane: PaneId, term: &PaneTerm) {
        self.pane_dirty(term);
        for event in term.take_term_events() {
            self.send(NetEvent::Term { pane, event });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct Count(AtomicUsize);
    impl Waker for Count {
        fn wake(&self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn a_burst_of_output_is_one_wake() {
        let w = Arc::new(Count(AtomicUsize::new(0)));
        let (sink, _rx) = NetSink::new(w.clone());
        let term = PaneTerm::new(4, 10);
        assert!(term.take_dirty(), "a fresh pane starts dirty (first paint)");
        for _ in 0..100 {
            term.feed(b"x");
            sink.pane_dirty(&term);
        }
        assert_eq!(w.0.load(Ordering::Relaxed), 1);
        assert!(term.take_dirty());
        assert!(!term.take_dirty());
        sink.pane_dirty(&term);
        assert_eq!(w.0.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn geometry_is_clamped_to_the_pty_limits() {
        assert_eq!(clamp_geometry(24, 80), (24, 80));
        assert_eq!(clamp_geometry(0, 0), (1, 1));
        assert_eq!(
            clamp_geometry(MAX_PTY_ROWS, MAX_PTY_COLS),
            (MAX_PTY_ROWS, MAX_PTY_COLS)
        );
        assert_eq!(
            clamp_geometry(u16::MAX, u16::MAX),
            (MAX_PTY_ROWS, MAX_PTY_COLS)
        );
        assert_eq!(clamp_geometry(MAX_PTY_ROWS + 1, 7), (MAX_PTY_ROWS, 7));
    }

    #[test]
    fn a_hostile_snapshot_geometry_allocates_at_most_the_pty_limit() {
        // 65535 x 65535 would be ~4.3e9 cells; it must come out bounded.
        let term = PaneTerm::new(u16::MAX, u16::MAX);
        assert_eq!(term.size(), (MAX_PTY_ROWS, MAX_PTY_COLS));
        term.reset(u16::MAX, 3, b"hi");
        assert_eq!(term.size(), (MAX_PTY_ROWS, 3));
        term.reset(0, 0, b"");
        assert_eq!(term.size(), (1, 1));
        term.resize(u16::MAX, u16::MAX);
        assert_eq!(term.size(), (MAX_PTY_ROWS, MAX_PTY_COLS));
    }

    fn row(view: &PaneView, r: usize) -> String {
        view.snap
            .row(r)
            .iter()
            .map(|c| c.ch)
            .collect::<String>()
            .trim_end()
            .to_string()
    }

    #[test]
    fn the_ui_reads_a_published_view_and_never_the_emulator() {
        let term = PaneTerm::new(4, 10);
        let mut view = PaneView::default();
        assert!(
            term.take_view(&mut view),
            "a new pane publishes its blank screen"
        );
        assert_eq!((view.snap.rows, view.snap.cols), (4, 10));
        assert!(!term.take_view(&mut view), "nothing new");
        term.feed(b"\x1b[3;1Hhi");
        term.publish();
        assert!(term.take_view(&mut view));
        assert_eq!(row(&view, 2), "hi");
        // The cursor's old cell (row 0) is damaged too, by the emulator's contract.
        assert!(
            view.damage.touches_row(2)
                && !view.damage.touches_row(1)
                && !view.damage.touches_row(3),
            "{:?}",
            view.damage
        );
        assert!(!term.take_view(&mut view));
    }

    #[test]
    fn damage_accumulates_across_publishes_until_the_ui_takes_it() {
        let term = PaneTerm::new(6, 10);
        let mut view = PaneView::default();
        term.take_view(&mut view);
        for (r, t) in [(1, "a"), (4, "b")] {
            term.feed(format!("\x1b[{r};1H{t}").as_bytes());
            term.publish();
        }
        assert!(term.take_view(&mut view));
        assert!(
            view.damage.touches_row(0) && view.damage.touches_row(3),
            "both bursts repaint: {:?}",
            view.damage
        );
        assert_eq!((row(&view, 0), row(&view, 3)), ("a".into(), "b".into()));
    }

    #[test]
    fn a_read_after_an_unpublished_feed_is_still_current() {
        let term = PaneTerm::new(3, 8);
        let mut view = PaneView::default();
        term.take_view(&mut view);
        term.feed(b"late");
        assert!(
            term.take_view(&mut view),
            "take_view publishes what the caller forgot to"
        );
        assert_eq!(row(&view, 0), "late");
    }

    #[test]
    fn a_resync_replaces_the_screen_but_keeps_scrollback_and_a_reset_starts_over() {
        let term = PaneTerm::new(3, 8);
        for i in 0..10 {
            term.feed(format!("line{i}\r\n").as_bytes());
        }
        let history = term.lock().history_len();
        assert!(history > 0);
        term.resync(3, 8, b"fresh");
        assert_eq!(
            term.lock().history_len(),
            history,
            "scrollback survives a resnapshot"
        );
        let mut view = PaneView::default();
        term.take_view(&mut view);
        assert!((0..3).any(|r| row(&view, r) == "fresh"));
        assert!(
            !(0..3).any(|r| row(&view, r).starts_with("line")),
            "the old screen is gone"
        );
        term.reset(3, 8, b"new");
        assert_eq!(
            term.lock().history_len(),
            0,
            "the first snapshot of an attach starts clean"
        );
    }

    #[test]
    fn terminal_events_are_published_for_the_driver_and_bounded() {
        let term = PaneTerm::new(3, 20);
        term.feed(b"\x1b]2;my title\x07\x07");
        assert!(
            term.publish(),
            "events are news even with nothing to repaint"
        );
        let evs = term.take_term_events();
        assert!(
            evs.contains(&TermEvent::Title(Some("my title".into())))
                && evs.contains(&TermEvent::Bell),
            "{evs:?}"
        );
        assert!(term.take_term_events().is_empty());
        for _ in 0..(thegn_term::events::EVENT_QUEUE_CAP * 2) {
            term.feed(b"\x07");
            term.publish();
        }
        assert!(term.take_term_events().len() <= thegn_term::events::EVENT_QUEUE_CAP);
    }

    #[test]
    fn scrolling_republishes_with_a_full_repaint_and_the_new_offset() {
        let term = PaneTerm::new(3, 8);
        for i in 0..10 {
            term.feed(format!("l{i}\r\n").as_bytes());
        }
        let mut view = PaneView::default();
        term.take_view(&mut view);
        assert_eq!(term.scroll_by(4), 4);
        assert!(term.take_view(&mut view));
        assert_eq!(view.snap.display_offset, 4);
        assert!(view.damage.touches_row(0) && view.damage.touches_row(2));
        term.scroll_reset();
        assert_eq!(term.display_offset(), 0);
    }

    #[test]
    fn a_synchronized_update_holds_the_screen_and_publishes_when_it_expires() {
        let term = PaneTerm::new(3, 10);
        let mut view = PaneView::default();
        term.take_view(&mut view);
        term.feed(b"\x1b[?2026hheld");
        term.publish();
        let deadline = term.sync_deadline().expect("an open update has a deadline");
        term.take_view(&mut view);
        assert_eq!(row(&view, 0), "", "the held output is not shown");
        assert!(!term.poll_sync_timeout(), "not expired yet");
        std::thread::sleep(
            deadline.saturating_duration_since(web_time::Instant::now())
                + std::time::Duration::from_millis(20),
        );
        assert!(term.poll_sync_timeout());
        assert!(term.take_view(&mut view));
        assert_eq!(row(&view, 0), "held");
        assert_eq!(term.sync_deadline(), None, "no timer once it ended");
    }

    #[test]
    fn features_gate_on_what_the_greeting_lists() {
        let f = DaemonFeatures::from_hello(&["views.v1".into(), "other".into()]);
        assert_eq!(
            f,
            DaemonFeatures {
                views_v1: true,
                observer_readonly: false,
                sidebar_v1: false,
                git_index_v1: false,
                ..Default::default()
            }
        );
        assert!(DaemonFeatures::from_hello(&["sidebar.v1".into()]).sidebar_v1);
        assert!(DaemonFeatures::from_hello(&["calendar.v1".into()]).calendar_v1);
        assert!(DaemonFeatures::from_hello(&["git-discard.v1".into()]).git_discard_v1);
        assert!(!DaemonFeatures::from_hello(&["calendar.v10".into()]).calendar_v1);
        assert_eq!(
            DaemonFeatures::from_hello(&[]),
            DaemonFeatures::default(),
            "an old daemon lists nothing"
        );
        assert!(DaemonFeatures::from_hello(&["observer-readonly".into()]).observer_readonly);
        let controls = DaemonFeatures::from_hello(&[
            "ci-control.v1".into(),
            "review.v1".into(),
            "git-index.v1".into(),
            "notifications.v1".into(),
        ]);
        assert!(controls.ci_control_v1 && controls.review_v1);
        assert!(controls.git_index_v1 && controls.notifications_v1);
        assert!(
            !DaemonFeatures::from_hello(&["ci-control.v10".into(), "review.v10".into()])
                .ci_control_v1
        );
    }

    #[test]
    fn panel_errors_map_to_short_states() {
        assert_eq!(
            PanelErr::classify(Some(501), None, "x").kind,
            PanelErrKind::NotConfigured
        );
        assert_eq!(
            PanelErr::classify(Some(400), Some("failed_precondition"), "x").kind,
            PanelErrKind::NotConfigured
        );
        assert_eq!(
            PanelErr::classify(Some(404), None, "x").kind,
            PanelErrKind::None
        );
        assert_eq!(
            PanelErr::classify(Some(500), None, "x").kind,
            PanelErrKind::Unavailable
        );
        assert_eq!(
            PanelErr::classify(None, None, "socket").kind,
            PanelErrKind::Unavailable
        );
    }

    #[test]
    fn panel_json_degrades_per_part() {
        let git =
            Ok(serde_json::json!({"files":[{"code":" M","path":"a.rs"}],"index_tree":"abc123"}));
        let pr = Ok(serde_json::json!({"prs":[
            {"worktree":"/other","number":1,"title":"x","state":"OPEN","branch":"b","url":"u","fetched_at":0},
            {"worktree":"/w","number":7,"title":"Add GUI","state":"OPEN","is_draft":true,"branch":"b","url":"u","fetched_at":0}]}));
        let ci = Err(PanelErr::classify(
            Some(412),
            Some("failed_precondition"),
            "no forge",
        ));
        let p = PanelData::from_json("/w", git, pr, ci);
        assert_eq!(
            p.git.unwrap(),
            vec![GitFile {
                code: " M".into(),
                path: "a.rs".into(),
                blob: String::new()
            }]
        );
        assert_eq!(p.index_tree.as_deref(), Some("abc123"));
        let pr = p.pr.unwrap().unwrap();
        assert_eq!(
            (pr.number, pr.draft, pr.title.as_str()),
            (7, true, "Add GUI")
        );
        assert_eq!(p.ci.unwrap_err().kind, PanelErrKind::NotConfigured);
    }

    #[test]
    fn predict_input_shows_typed_keys_until_the_echo_lands() {
        let t = PaneTerm::new(3, 20);
        t.predict_seed_slow();
        assert!(t.predict_input(b"ls"));
        let mut predicted = Vec::new();
        t.predicted_into(&mut predicted);
        assert_eq!(predicted, ['l', 's']);
        t.feed(b"ls");
        t.predicted_into(&mut predicted);
        assert!(predicted.is_empty());
    }

    #[test]
    fn no_echo_prompt_never_predicts() {
        let t = PaneTerm::new(3, 20);
        t.feed(b"Password: ");
        assert!(!t.predict_input(b"x"));
        t.feed(b"");
        assert!(!t.predict_input(b"y"));
        let mut predicted = Vec::new();
        t.predicted_into(&mut predicted);
        assert!(predicted.is_empty());
    }

    #[test]
    fn enter_and_control_bytes_flush_backspace_pops() {
        let t = PaneTerm::new(3, 20);
        t.predict_seed_slow();
        assert!(t.predict_input(b"ls"));
        assert!(t.predict_input(b"\x7f"));
        let mut predicted = Vec::new();
        t.predicted_into(&mut predicted);
        assert_eq!(predicted, ['l']);
        assert!(t.predict_input(b"\r"));
        assert!(!t.predict_input(b"\x1b[A"));
    }

    #[test]
    fn alt_screen_never_predicts() {
        let t = PaneTerm::new(3, 20);
        t.predict_seed_slow();
        t.feed(b"\x1b[?1049h");
        assert!(!t.predict_input(b"x"));
    }

    #[test]
    fn reset_clears_the_overlay() {
        let t = PaneTerm::new(3, 20);
        t.predict_seed_slow();
        assert!(t.predict_input(b"x"));
        t.reset(3, 20, b"new");
        let mut predicted = Vec::new();
        t.predicted_into(&mut predicted);
        assert!(predicted.is_empty());
    }
}
