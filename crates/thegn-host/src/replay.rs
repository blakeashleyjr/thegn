//! Per-pane time-travel recording ("replay mode", `Alt+r`).
//!
//! Every byte a pane emits already funnels through the single `PtyPane::feed`
//! (`pane.rs`) call — the natural recording tap. A [`Recording`] is a third sink
//! there, alongside the emulator and the ANSI-stripped history ring: it appends
//! each output chunk as a timestamped `Event` into a bounded ring, plus a
//! periodic `Keyframe` marker into the byte log so the scrubber has a timeline.
//!
//! Seeking to a time T reconstructs the pane's grid by spinning up a **fresh**
//! [`AlacrittyEmulator`] and re-feeding the retained byte slice up to T — the
//! same bytes through the same parser. Exact reconstruction is only claimed
//! while retained history has not crossed an eviction or chunk-truncation
//! boundary; otherwise the reconstructed state is explicitly marked partial.
//! The ring is bounded by both a logical byte and duration
//! budget; eviction drops oldest events and any keyframe whose byte range no
//! longer exists. The retained front is a fidelity boundary: replay does not
//! preserve parser/grid context from before it, including when a chunk is cut.
//!
//! When `[replay] enabled = false` no [`Recording`] is allocated and `feed` does
//! a single null check — recording is free when off. This is distinct from the
//! whole-session asciinema `Recorder` (`Ctrl+Alt+r`), which
//! writes a `.cast` file for external playback.

use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thegn_core::config::ReplayConfig;

use crate::emulator::{AlacrittyEmulator, PaneEmulator};

/// Scrollback the reconstruction emulator is built with. Replay re-feeds from the
/// retained front, so this only affects how far a paused scrub can scroll up.
const REPLAY_SCROLLBACK: usize = 10_000;

/// Conservative logical charge for each retained event or keyframe slot,
/// including fixed allocation overhead. This enforces a logical replay budget;
/// it is not a measured RSS guarantee and does not account for Vec capacity.
const REPLAY_ENTRY_OVERHEAD_BYTES: u64 = 64;
/// Maximum live terminal geometry allocated by one replay search, including
/// scrollback columns. Recorded pane geometry must not make the search worker
/// allocate an unbounded emulator grid.
const SEARCH_MAX_GRID_CELLS: usize = 4_000_000;
/// Deterministic worker-side cell ceiling. This covers a default-sized retained
/// ring at ordinary pane geometries while still bounding resize floods.
const SEARCH_SCAN_MAX_CELLS: usize = 2_000_000_000;
/// Disk representation ceiling, including JSON's byte-array expansion.
const REPLAY_STORE_MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
const REPLAY_SNAPSHOT_VERSION: u32 = 1;
static NEXT_RECORDING_ID: AtomicU64 = AtomicU64::new(1);

fn replay_snapshot_size_bound(payload_bytes: u64, events: usize, keyframes: usize) -> u64 {
    payload_bytes
        .saturating_mul(4)
        .saturating_add((events as u64).saturating_mul(128))
        .saturating_add((keyframes as u64).saturating_mul(96))
        .saturating_add(1024)
}

fn replay_grid_cells(rows: u16, cols: u16) -> usize {
    usize::from(rows)
        .saturating_add(REPLAY_SCROLLBACK)
        .saturating_mul(usize::from(cols))
}

/// The two ways the recorder bounds a pane's ring, plus the keyframe cadence.
#[derive(Debug, Clone, Copy)]
struct Budget {
    max_bytes: u64,
    max_duration_ms: u64,
    keyframe_interval_ms: u64,
    keyframe_interval_bytes: u64,
}

/// One recorded pane event, stamped with ms since the recording epoch.
#[derive(Debug, Clone)]
struct Event {
    /// Stable position in the recording, independent of timestamp resolution.
    seq: u64,
    at_ms: u64,
    kind: EventKind,
}

#[derive(Debug, Clone)]
enum EventKind {
    /// Raw PTY output bytes fed to the emulator.
    Bytes(Box<[u8]>),
    /// A resize, replayed so the scratch emulator matches the pane's geometry.
    Resize { rows: u16, cols: u16 },
}

/// A bounded, versioned copy of a pane's retained replay window.
#[allow(dead_code)] // Persistence callers are wired in THE-2248-S2-S2.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplaySnapshot {
    version: u32,
    /// Wall-clock time at which this snapshot was captured, in Unix ms.
    pub captured_at_unix_ms: u64,
    /// Wall-clock start of the recording epoch, in Unix ms.
    pub started_at_unix_ms: u64,
    base_rows: u16,
    base_cols: u16,
    events: Vec<SnapshotEvent>,
    keyframes: Vec<SnapshotKeyframe>,
    history_truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SnapshotEvent {
    at_ms: u64,
    kind: SnapshotEventKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum SnapshotEventKind {
    Bytes(Vec<u8>),
    Resize { rows: u16, cols: u16 },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct SnapshotKeyframe {
    at_ms: u64,
    event_index: usize,
}

/// Owner-only persistent replay data under `<profile state root>/thegn/replay`.
/// The root is the active profile's state directory, so roots never mix profiles.
#[allow(dead_code)] // Persistence callers are wired in THE-2248-S2-S2.
#[derive(Debug, Clone)]
pub struct ReplayStore {
    root: PathBuf,
}

/// A validated single-component key used for durable replay paths.
#[allow(dead_code)] // Persistence callers are wired in THE-2248-S2-S2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayKey(String);

impl ReplayKey {
    /// Validate a durable session or pane path component.
    #[allow(dead_code)] // Persistence callers are wired in THE-2248-S2-S2.
    pub fn new(value: impl Into<String>) -> io::Result<Self> {
        let value = value.into();
        if value.is_empty()
            || value.len() > 128
            || value == "."
            || value == ".."
            || !value.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid replay key",
            ));
        }
        Ok(Self(value))
    }
}

impl ReplaySnapshot {
    /// Copy the retained recording into a portable snapshot.
    #[allow(dead_code)] // Persistence callers are wired in THE-2248-S2-S2.
    pub fn capture(recording: &Recording, captured_at: SystemTime) -> io::Result<Self> {
        Self::capture_at(recording, captured_at)
    }

    fn capture_at(recording: &Recording, captured_at: SystemTime) -> io::Result<Self> {
        if replay_snapshot_size_bound(
            recording.payload_bytes_used,
            recording.events.len(),
            recording.keyframes.len(),
        ) > REPLAY_STORE_MAX_FILE_BYTES
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "replay snapshot exceeds file bound",
            ));
        }
        if !replay_geometry_valid(recording.base_rows, recording.base_cols)
            || recording.events.iter().any(|event| match &event.kind {
                EventKind::Resize { rows, cols } => !replay_geometry_valid(*rows, *cols),
                EventKind::Bytes(_) => false,
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid replay geometry",
            ));
        }
        let captured_at_unix_ms: u64 = captured_at
            .duration_since(UNIX_EPOCH)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?
            .as_millis()
            .try_into()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "timestamp is too large"))?;
        let started_at_unix_ms = recording.started_at_unix_ms;
        let events: Vec<_> = recording
            .events
            .iter()
            .map(|event| SnapshotEvent {
                at_ms: event.at_ms,
                kind: match &event.kind {
                    EventKind::Bytes(bytes) => SnapshotEventKind::Bytes(bytes.to_vec()),
                    EventKind::Resize { rows, cols } => SnapshotEventKind::Resize {
                        rows: *rows,
                        cols: *cols,
                    },
                },
            })
            .collect();
        let first_seq = recording
            .events
            .front()
            .map_or(recording.next_seq, |event| event.seq);
        let keyframes = recording
            .keyframes
            .iter()
            .filter_map(|frame| {
                let event_index = usize::try_from(frame.event_seq.checked_sub(first_seq)?).ok()?;
                recording
                    .events
                    .get(event_index)
                    .filter(|event| event.seq == frame.event_seq)
                    .map(|_| SnapshotKeyframe {
                        at_ms: frame.at_ms,
                        event_index,
                    })
            })
            .collect();
        Ok(Self {
            version: REPLAY_SNAPSHOT_VERSION,
            captured_at_unix_ms,
            started_at_unix_ms,
            base_rows: recording.base_rows,
            base_cols: recording.base_cols,
            events,
            keyframes,
            history_truncated: recording.history_truncated,
        })
    }

    fn validate(&self, cfg: &ReplayConfig) -> io::Result<()> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid replay snapshot");
        if self.version != REPLAY_SNAPSHOT_VERSION
            || self.started_at_unix_ms > self.captured_at_unix_ms
            || !replay_geometry_valid(self.base_rows, self.base_cols)
        {
            return Err(invalid());
        }
        let max_events = usize::try_from(cfg.max_bytes_per_pane / REPLAY_ENTRY_OVERHEAD_BYTES)
            .unwrap_or(usize::MAX);
        if self.events.len() > max_events {
            return Err(invalid());
        }
        let mut logical_bytes = 0u64;
        let mut previous_ms = 0;
        for (index, event) in self.events.iter().enumerate() {
            if index > 0 && event.at_ms < previous_ms {
                return Err(invalid());
            }
            previous_ms = event.at_ms;
            logical_bytes = logical_bytes.saturating_add(REPLAY_ENTRY_OVERHEAD_BYTES);
            match &event.kind {
                SnapshotEventKind::Bytes(bytes) if !bytes.is_empty() => {
                    logical_bytes = logical_bytes.saturating_add(bytes.len() as u64);
                }
                SnapshotEventKind::Bytes(_) => return Err(invalid()),
                SnapshotEventKind::Resize { rows, cols } if replay_geometry_valid(*rows, *cols) => {
                }
                SnapshotEventKind::Resize { .. } => return Err(invalid()),
            }
        }
        if cfg.max_duration_secs > 0
            && previous_ms.saturating_sub(self.events.first().map_or(0, |event| event.at_ms))
                > cfg.max_duration_secs.saturating_mul(1000)
        {
            return Err(invalid());
        }
        if previous_ms
            > self
                .captured_at_unix_ms
                .saturating_sub(self.started_at_unix_ms)
                .saturating_add(1_000)
        {
            return Err(invalid());
        }
        if self.keyframes.len() > max_events {
            return Err(invalid());
        }
        let mut previous_index = None;
        for keyframe in &self.keyframes {
            if keyframe.event_index >= self.events.len()
                || self.events[keyframe.event_index].at_ms != keyframe.at_ms
                || previous_index.is_some_and(|index| keyframe.event_index <= index)
            {
                return Err(invalid());
            }
            previous_index = Some(keyframe.event_index);
            logical_bytes = logical_bytes.saturating_add(REPLAY_ENTRY_OVERHEAD_BYTES);
        }
        if logical_bytes > cfg.max_bytes_per_pane {
            return Err(invalid());
        }
        Ok(())
    }

    /// Rebuild an in-memory recording after validating it against the active budget.
    #[allow(dead_code)] // Persistence callers are wired in THE-2248-S2-S2.
    pub fn into_recording(self, cfg: &ReplayConfig) -> io::Result<Recording> {
        self.into_recording_at(cfg, Instant::now())
    }

    fn into_recording_at(
        self,
        cfg: &ReplayConfig,
        monotonic_now: Instant,
    ) -> io::Result<Recording> {
        self.validate(cfg)?;
        let events: VecDeque<_> = self
            .events
            .into_iter()
            .enumerate()
            .map(|(seq, event)| Event {
                seq: seq as u64,
                at_ms: event.at_ms,
                kind: match event.kind {
                    SnapshotEventKind::Bytes(bytes) => EventKind::Bytes(bytes.into_boxed_slice()),
                    SnapshotEventKind::Resize { rows, cols } => EventKind::Resize { rows, cols },
                },
            })
            .collect();
        let keyframes: Vec<Keyframe> = self
            .keyframes
            .into_iter()
            .map(|frame| Keyframe {
                at_ms: frame.at_ms,
                event_seq: frame.event_index as u64,
            })
            .collect();
        let last_keyframe_ms = keyframes.last().map_or(0, |frame| frame.at_ms);
        let payload_bytes_used: u64 = events
            .iter()
            .map(|event| match &event.kind {
                EventKind::Bytes(bytes) => bytes.len() as u64,
                EventKind::Resize { .. } => 0,
            })
            .sum();
        let bytes_used = payload_bytes_used.saturating_add(
            (events.len() as u64 + keyframes.len() as u64) * REPLAY_ENTRY_OVERHEAD_BYTES,
        );
        let bytes_since_keyframe = events
            .iter()
            .rev()
            .take_while(|event| {
                keyframes
                    .last()
                    .is_none_or(|frame| event.seq > frame.event_seq)
            })
            .filter_map(|event| match &event.kind {
                EventKind::Bytes(bytes) => Some(bytes.len() as u64),
                EventKind::Resize { .. } => None,
            })
            .sum();
        Ok(Recording {
            identity: NEXT_RECORDING_ID.fetch_add(1, Ordering::Relaxed),
            revision: 0,
            started_at_unix_ms: self.started_at_unix_ms,
            epoch: monotonic_now
                .checked_sub(Duration::from_millis(
                    events.back().map_or(0, |event| event.at_ms),
                ))
                .unwrap_or(monotonic_now),
            next_seq: events.len() as u64,
            evicted: 0,
            events,
            keyframes,
            budget: Budget {
                max_bytes: cfg.max_bytes_per_pane,
                max_duration_ms: cfg.max_duration_secs.saturating_mul(1000),
                keyframe_interval_ms: cfg.keyframe_interval_ms.max(1),
                keyframe_interval_bytes: cfg.keyframe_interval_bytes.max(1),
            },
            payload_bytes_used,
            bytes_used,
            bytes_since_keyframe,
            last_keyframe_ms,
            base_rows: self.base_rows,
            base_cols: self.base_cols,
            history_truncated: self.history_truncated,
        })
    }
}

impl ReplayStore {
    /// Resolve the replay directory beneath the active profile's state root.
    #[allow(dead_code)] // Persistence callers are wired in THE-2248-S2-S2.
    pub fn for_active_profile() -> Self {
        Self::for_profile(&thegn_core::profile::active())
    }

    fn for_profile(profile: &thegn_core::profile::ProfilePaths) -> Self {
        let state_root = if profile.is_default() {
            thegn_core::util::xdg_state_home()
        } else {
            profile.root.join("state")
        };
        Self::new(state_root)
    }

    /// Use the active profile's state directory as the replay store anchor.
    #[allow(dead_code)] // Persistence callers are wired in THE-2248-S2-S2.
    pub fn new(profile_state_root: impl Into<PathBuf>) -> Self {
        Self {
            root: profile_state_root.into(),
        }
    }

    /// Persist a snapshot with an atomic owner-only write.
    #[allow(dead_code)] // Persistence callers are wired in THE-2248-S2-S2.
    pub fn save(
        &self,
        session: &ReplayKey,
        pane: &ReplayKey,
        snapshot: &ReplaySnapshot,
    ) -> io::Result<()> {
        snapshot.validate(&ReplayConfig {
            max_bytes_per_pane: REPLAY_STORE_MAX_FILE_BYTES,
            max_duration_secs: 0,
            ..ReplayConfig::default()
        })?;
        let payload_bytes = snapshot
            .events
            .iter()
            .map(|event| match &event.kind {
                SnapshotEventKind::Bytes(bytes) => bytes.len() as u64,
                SnapshotEventKind::Resize { .. } => 0,
            })
            .sum::<u64>();
        if replay_snapshot_size_bound(
            payload_bytes,
            snapshot.events.len(),
            snapshot.keyframes.len(),
        ) > REPLAY_STORE_MAX_FILE_BYTES
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "replay snapshot exceeds file bound",
            ));
        }
        let bytes = serde_json::to_vec(snapshot)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if bytes.len() as u64 > REPLAY_STORE_MAX_FILE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "replay snapshot exceeds file bound",
            ));
        }
        thegn_core::fsperm::ensure_private_dir(&self.root)?;
        let state = thegn_core::fsperm::open_private_dir(&self.root)?;
        let thegn = state.ensure_private_child_dir("thegn")?;
        let replay = thegn.ensure_private_child_dir("replay")?;
        let session_dir = replay.ensure_private_child_dir(&session.0)?;
        session_dir.write_owner_only_atomic(&format!("{}.tgr", pane.0), &bytes)?;
        Ok(())
    }

    /// Load a bounded owner-owned snapshot, returning `None` when no file exists.
    #[allow(dead_code)] // Persistence callers are wired in THE-2248-S2-S2.
    pub fn load(
        &self,
        session: &ReplayKey,
        pane: &ReplayKey,
        cfg: &ReplayConfig,
    ) -> io::Result<Option<ReplaySnapshot>> {
        let state = match thegn_core::fsperm::open_private_dir(&self.root) {
            Ok(root) => root,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let Some(thegn) = state.open_child_nofollow("thegn")? else {
            return Ok(None);
        };
        let Some(replay) = thegn.open_child_nofollow("replay")? else {
            return Ok(None);
        };
        let Some(session_dir) = replay.open_child_nofollow(&session.0)? else {
            return Ok(None);
        };
        let file_name = format!("{}.tgr", pane.0);
        let max_entries = usize::try_from(cfg.max_bytes_per_pane / REPLAY_ENTRY_OVERHEAD_BYTES)
            .unwrap_or(usize::MAX);
        let read_limit =
            replay_snapshot_size_bound(cfg.max_bytes_per_pane, max_entries, max_entries)
                .min(REPLAY_STORE_MAX_FILE_BYTES);
        let Some(bytes) = session_dir.read_regular(&file_name, read_limit)? else {
            return Ok(None);
        };
        let snapshot: ReplaySnapshot = serde_json::from_slice(&bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        snapshot.validate(cfg)?;
        Ok(Some(snapshot))
    }
}

fn replay_geometry_valid(rows: u16, cols: u16) -> bool {
    rows > 0 && cols > 0 && replay_grid_cells(rows, cols) <= SEARCH_MAX_GRID_CELLS
}

/// A byte-log marker (not a grid dump): "at `at_ms`, the ring was at `event_seq`".
/// `event_seq` lets eviction drop keyframes whose byte range is gone; `at_ms`
/// drives the scrubber-timeline tick marks. Reconstruction itself re-feeds from
/// the retained front, so a keyframe is purely an index, never a state dump.
#[derive(Debug, Clone, Copy)]
struct Keyframe {
    at_ms: u64,
    event_seq: u64,
}

/// One recorded pane session — a bounded ring of timestamped byte/resize events
/// with periodic keyframe markers. Lives beside the `PtyPane` as
/// `record: Option<Recording>`.
#[derive(Clone)]
pub struct Recording {
    identity: u64,
    revision: u64,
    /// Wall-clock origin sampled alongside `epoch`, preserved across restores.
    started_at_unix_ms: u64,
    epoch: Instant,
    events: VecDeque<Event>,
    keyframes: Vec<Keyframe>,
    budget: Budget,
    /// Number of events dropped off the front (so `seq - evicted` is the deque
    /// index). Also the next sequence number to assign.
    evicted: u64,
    next_seq: u64,
    /// Payload portion of the logical budget, tracked separately for clarity.
    payload_bytes_used: u64,
    /// Total logical charge: payload bytes plus event and keyframe overhead.
    bytes_used: u64,
    bytes_since_keyframe: u64,
    last_keyframe_ms: u64,
    /// Geometry at the retained front — the dims a reconstruction starts from,
    /// updated when a `Resize` event is evicted so it stays the true baseline.
    base_rows: u16,
    base_cols: u16,
    /// Sticky notice that output or preceding parser/grid context was dropped.
    history_truncated: bool,
}

/// Immutable, capped input owned by one replay-search job.
pub(crate) struct SearchSnapshot {
    events: Vec<Event>,
    base_rows: u16,
    base_cols: u16,
    max_events: usize,
    incomplete: bool,
    history_truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SearchResult {
    Match(u64),
    PartialMatch(u64),
    NoMatch,
    PartialNoMatch,
    Incomplete,
    Cancelled,
}

impl SearchSnapshot {
    /// Search with deterministic event, cell, and cancellation bounds.
    /// Sampling remains once per complete timestamp, preserving replay search's
    /// visible-frame and strict directional-boundary semantics.
    pub(crate) fn search(
        &self,
        needle: &str,
        from_ms: u64,
        reverse: bool,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> SearchResult {
        let needle = needle.trim().to_lowercase();
        if needle.is_empty() {
            return SearchResult::NoMatch;
        }
        let mut rows = self.base_rows;
        let mut cols = self.base_cols;
        let mut cells = replay_grid_cells(rows, cols);
        if cells > SEARCH_MAX_GRID_CELLS {
            return SearchResult::Incomplete;
        }
        let mut emu = AlacrittyEmulator::new(rows, cols, REPLAY_SCROLLBACK);
        let mut events = self.events.iter().peekable();
        let mut best_before = None;
        let mut scanned = 0usize;
        while let Some(first) = events.next() {
            if cancelled.load(Ordering::Relaxed) {
                return SearchResult::Cancelled;
            }
            if scanned >= self.max_events {
                return SearchResult::Incomplete;
            }
            let at_ms = first.at_ms;
            for ev in std::iter::once(first).chain(std::iter::from_fn(|| {
                (events.peek().is_some_and(|ev| ev.at_ms == at_ms))
                    .then(|| events.next())
                    .flatten()
            })) {
                scanned += 1;
                match &ev.kind {
                    EventKind::Bytes(payload) => emu.advance(payload),
                    EventKind::Resize { rows: r, cols: c } => {
                        let resize_cells = replay_grid_cells(*r, *c);
                        if resize_cells > SEARCH_MAX_GRID_CELLS {
                            return SearchResult::Incomplete;
                        }
                        cells = cells.saturating_add(resize_cells);
                        if cells > SEARCH_SCAN_MAX_CELLS {
                            return SearchResult::Incomplete;
                        }
                        rows = *r;
                        cols = *c;
                        emu.resize(rows, cols);
                    }
                }
            }
            // A timestamp is one visible frame: sample only after all events at
            // that millisecond have been applied.
            let candidate = if reverse {
                at_ms < from_ms
            } else {
                at_ms > from_ms
            };
            if candidate {
                let frame_cells = replay_grid_cells(rows, cols);
                cells = cells.saturating_add(frame_cells);
                if cells > SEARCH_SCAN_MAX_CELLS {
                    return SearchResult::Incomplete;
                }
            }
            let found = candidate && grid_text(&emu).to_lowercase().contains(&needle);
            if cancelled.load(Ordering::Relaxed) {
                return SearchResult::Cancelled;
            }
            if found {
                if reverse {
                    if at_ms < from_ms {
                        best_before = Some(at_ms);
                    }
                } else if at_ms > from_ms {
                    return if self.history_truncated {
                        SearchResult::PartialMatch(at_ms)
                    } else {
                        SearchResult::Match(at_ms)
                    };
                }
            }
        }
        if cancelled.load(Ordering::Relaxed) {
            SearchResult::Cancelled
        } else if self.incomplete {
            SearchResult::Incomplete
        } else if reverse {
            best_before.map_or_else(
                || {
                    if self.history_truncated {
                        SearchResult::PartialNoMatch
                    } else {
                        SearchResult::NoMatch
                    }
                },
                |at| {
                    if self.history_truncated {
                        SearchResult::PartialMatch(at)
                    } else {
                        SearchResult::Match(at)
                    }
                },
            )
        } else if self.history_truncated {
            SearchResult::PartialNoMatch
        } else {
            SearchResult::NoMatch
        }
    }
}

impl Recording {
    /// A recording sized from `[replay]` config, starting at the given geometry.
    pub fn from_config(cfg: &ReplayConfig, rows: u16, cols: u16) -> Self {
        let wall_now = SystemTime::now();
        let epoch = Instant::now();
        let started_at_unix_ms = wall_now
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis().try_into().unwrap_or(u64::MAX))
            .unwrap_or(0);
        Self::from_config_at(cfg, rows, cols, started_at_unix_ms, epoch)
    }

    fn from_config_at(
        cfg: &ReplayConfig,
        rows: u16,
        cols: u16,
        started_at_unix_ms: u64,
        epoch: Instant,
    ) -> Self {
        Self {
            identity: NEXT_RECORDING_ID.fetch_add(1, Ordering::Relaxed),
            revision: 0,
            started_at_unix_ms,
            epoch,
            events: VecDeque::new(),
            keyframes: Vec::new(),
            budget: Budget {
                max_bytes: cfg.max_bytes_per_pane,
                max_duration_ms: cfg.max_duration_secs.saturating_mul(1000),
                keyframe_interval_ms: cfg.keyframe_interval_ms.max(1),
                keyframe_interval_bytes: cfg.keyframe_interval_bytes.max(1),
            },
            evicted: 0,
            next_seq: 0,
            payload_bytes_used: 0,
            bytes_used: 0,
            bytes_since_keyframe: 0,
            last_keyframe_ms: 0,
            base_rows: rows.max(1),
            base_cols: cols.max(1),
            history_truncated: false,
        }
    }

    /// Stable identity and retained-ring revision for search result validation.
    pub fn version(&self) -> (u64, u64) {
        (self.identity, self.revision)
    }

    /// Clone the retained ring for off-loop search. THE-553's logical recording
    /// budget bounds this deterministic copy: each event consumes at least its
    /// fixed entry charge, and payload bytes also count toward that budget.
    pub(crate) fn search_snapshot(&self) -> SearchSnapshot {
        let max_events = usize::try_from(self.budget.max_bytes / REPLAY_ENTRY_OVERHEAD_BYTES)
            .unwrap_or(usize::MAX);
        let mut events: Vec<Event> = self.events.iter().take(max_events).cloned().collect();
        let incomplete = self.events.len() > max_events;
        if incomplete {
            let truncated_at_ms = events.last().map(|event| event.at_ms);
            while events
                .last()
                .is_some_and(|event| Some(event.at_ms) == truncated_at_ms)
            {
                events.pop();
            }
        }
        SearchSnapshot {
            events,
            base_rows: self.base_rows,
            base_cols: self.base_cols,
            max_events,
            incomplete,
            history_truncated: self.history_truncated,
        }
    }

    fn elapsed_ms(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.epoch).as_millis() as u64
    }

    /// The recording epoch, so a test in a sibling module can build timestamps
    /// relative to it without a sleep. `epoch` itself stays private — this is a
    /// read-only accessor and exists only for tests.
    #[cfg(test)]
    pub(crate) fn epoch(&self) -> Instant {
        self.epoch
    }

    /// Append a chunk of PTY output. `now` is read once by the caller (a vDSO
    /// read on the loop — no syscall, no wakeup).
    pub fn push_bytes(&mut self, bytes: &[u8], now: Instant) {
        if bytes.is_empty() {
            return;
        }
        // A truncated incoming chunk is the same fidelity boundary as evicting
        // older output: reconstruction starts mid-stream and cannot restore
        // parser/grid context from before it. Keep the newest suffix that can
        // fit beside this event and any due keyframe marker's logical overhead.
        let at_ms = self.elapsed_ms(now);
        let incoming_len = bytes.len() as u64;
        let marker_due = self.keyframes.is_empty()
            || at_ms.saturating_sub(self.last_keyframe_ms) >= self.budget.keyframe_interval_ms
            || self.bytes_since_keyframe.saturating_add(incoming_len)
                >= self.budget.keyframe_interval_bytes;
        let overhead = REPLAY_ENTRY_OVERHEAD_BYTES.saturating_mul(if marker_due { 2 } else { 1 });
        let max_payload = self
            .budget
            .max_bytes
            .saturating_sub(overhead)
            .min(usize::MAX as u64) as usize;
        let retained_len = bytes.len().min(max_payload);
        if retained_len < bytes.len() {
            self.history_truncated = true;
            self.revision = self.revision.wrapping_add(1);
        }
        let bytes = &bytes[bytes.len().saturating_sub(max_payload)..];
        if bytes.is_empty() {
            return;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        let payload_len = bytes.len() as u64;
        self.payload_bytes_used = self.payload_bytes_used.saturating_add(payload_len);
        self.bytes_used = self
            .bytes_used
            .saturating_add(REPLAY_ENTRY_OVERHEAD_BYTES)
            .saturating_add(payload_len);
        self.bytes_since_keyframe = self.bytes_since_keyframe.saturating_add(payload_len);
        self.events.push_back(Event {
            seq,
            at_ms,
            kind: EventKind::Bytes(bytes.into()),
        });
        self.maybe_keyframe(at_ms, seq, marker_due);
        self.evict(at_ms);
    }

    /// Record a resize so replay re-`resize()`s the scratch emulator at the right
    /// moment.
    pub fn record_resize(&mut self, rows: u16, cols: u16, now: Instant) {
        let at_ms = self.elapsed_ms(now);
        let seq = self.next_seq;
        self.next_seq += 1;
        self.events.push_back(Event {
            seq,
            at_ms,
            kind: EventKind::Resize { rows, cols },
        });
        self.bytes_used = self.bytes_used.saturating_add(REPLAY_ENTRY_OVERHEAD_BYTES);
        self.evict(at_ms);
    }

    fn maybe_keyframe(&mut self, at_ms: u64, seq: u64, due: bool) {
        if due {
            self.keyframes.push(Keyframe {
                at_ms,
                event_seq: seq,
            });
            self.bytes_used = self.bytes_used.saturating_add(REPLAY_ENTRY_OVERHEAD_BYTES);
            self.last_keyframe_ms = at_ms;
            self.bytes_since_keyframe = 0;
        }
    }

    /// Evict oldest events until both budgets are satisfied, then drop any
    /// keyframe whose event fell off the front (its byte range no longer exists).
    fn evict(&mut self, now_ms: u64) {
        let mut evicted_any = false;
        loop {
            // A keyframe whose event is already popped is orphaned and about to
            // be dropped below, so its marker no longer counts against the
            // budget — otherwise eviction over-shoots and eats the newest suffix.
            let orphaned = self
                .keyframes
                .partition_point(|k| k.event_seq < self.evicted) as u64;
            let live_bytes = self
                .bytes_used
                .saturating_sub(orphaned.saturating_mul(REPLAY_ENTRY_OVERHEAD_BYTES));
            let over_bytes = live_bytes > self.budget.max_bytes;
            let Some(front_ms) = self.events.front().map(|e| e.at_ms) else {
                break;
            };
            let over_time = self.budget.max_duration_ms > 0
                && now_ms.saturating_sub(front_ms) > self.budget.max_duration_ms;
            if !over_bytes && !over_time {
                break;
            }
            if let Some(ev) = self.events.pop_front() {
                match ev.kind {
                    EventKind::Bytes(b) => {
                        let payload_len = b.len() as u64;
                        self.payload_bytes_used =
                            self.payload_bytes_used.saturating_sub(payload_len);
                        self.bytes_used = self
                            .bytes_used
                            .saturating_sub(REPLAY_ENTRY_OVERHEAD_BYTES)
                            .saturating_sub(payload_len);
                    }
                    // The evicted resize is now the baseline geometry a
                    // reconstruction starts from.
                    EventKind::Resize { rows, cols } => {
                        self.bytes_used =
                            self.bytes_used.saturating_sub(REPLAY_ENTRY_OVERHEAD_BYTES);
                        self.base_rows = rows.max(1);
                        self.base_cols = cols.max(1);
                    }
                }
                self.evicted += 1;
                evicted_any = true;
            }
        }
        // Drop keyframes orphaned by eviction (their event is gone).
        if self.evicted > 0 {
            let floor = self.evicted;
            let keyframes_before = self.keyframes.len();
            self.keyframes.retain(|k| k.event_seq >= floor);
            let removed = keyframes_before - self.keyframes.len();
            self.bytes_used = self
                .bytes_used
                .saturating_sub((removed as u64).saturating_mul(REPLAY_ENTRY_OVERHEAD_BYTES));
        }
        if evicted_any {
            self.history_truncated = true;
            self.revision = self.revision.wrapping_add(1);
        }
    }

    /// The earliest retained timestamp (0 when empty).
    pub fn start_ms(&self) -> u64 {
        self.events.front().map(|e| e.at_ms).unwrap_or(0)
    }

    /// The latest retained timestamp — the "live tail" of the recording.
    pub fn end_ms(&self) -> u64 {
        self.events.back().map(|e| e.at_ms).unwrap_or(0)
    }

    /// Whether anything has been recorded yet.
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Whether the newest retained event is beyond the configured age budget.
    /// The zero-duration setting preserves its existing unlimited-age meaning.
    pub fn is_expired_at(&self, now: Instant) -> bool {
        if self.budget.max_duration_ms == 0 {
            return false;
        }
        let Some(last_event) = self.events.back() else {
            return false;
        };
        self.elapsed_ms(now).saturating_sub(last_event.at_ms) > self.budget.max_duration_ms
    }

    /// Whether replay begins after dropped output or lost parser/grid context.
    /// Once true, this remains true for the lifetime of the recording.
    pub fn history_truncated(&self) -> bool {
        self.history_truncated
    }

    /// Reconstruct the pane's grid at time `at_ms` into a fresh emulator by
    /// re-feeding the retained byte slice. Exactness is unavailable after
    /// [`history_truncated`](Self::history_truncated) becomes true.
    ///
    /// Production callers want the cursor too and use
    /// `reconstruct_with_cursor`; this
    /// timestamp-only form is what the tests assert against.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "timestamp-only reconstruction is asserted by the replay tests; production uses reconstruct_with_cursor"
        )
    )]
    pub fn reconstruct(&self, at_ms: u64) -> AlacrittyEmulator {
        self.reconstruct_with_cursor(at_ms).0
    }

    /// Rebuild inclusively and return the absolute sequence of the next event
    /// that has not been applied. The sequence cursor preserves position inside
    /// a timestamp group, which a millisecond cursor cannot represent.
    pub(crate) fn reconstruct_with_cursor(&self, at_ms: u64) -> (AlacrittyEmulator, u64) {
        let mut emu = AlacrittyEmulator::new(self.base_rows, self.base_cols, REPLAY_SCROLLBACK);
        let cursor = self.feed_from_sequence(&mut emu, self.evicted, at_ms);
        (emu, cursor)
    }

    // The timestamp-keyed `feed_into(from_exclusive, to_inclusive)` that used to
    // sit here is gone: a millisecond cursor cannot express a position inside a
    // same-millisecond group, which is the defect this change fixes, so every
    // caller now holds a sequence and calls `feed_from_sequence` directly. It was
    // left unused by that move — restoring a timestamp entry point means mapping
    // the timestamp to the first event with `at_ms > from_exclusive`, and doing it
    // at the call site where the ambiguity is visible.

    /// Feed the retained suffix beginning at an absolute event sequence through
    /// `to_inclusive`, returning the next sequence to apply. Callers rebuild if
    /// their cursor is older than `first_sequence()` after eviction.
    pub(crate) fn feed_from_sequence(
        &self,
        emu: &mut AlacrittyEmulator,
        from_seq: u64,
        to_inclusive: u64,
    ) -> u64 {
        let mut next_seq = from_seq.max(self.evicted);
        for ev in &self.events {
            if ev.seq < next_seq {
                continue;
            }
            if ev.at_ms > to_inclusive {
                break;
            }
            match &ev.kind {
                EventKind::Bytes(b) => emu.advance(b),
                EventKind::Resize { rows, cols } => emu.resize(*rows, *cols),
            }
            next_seq = ev.seq + 1;
        }
        next_seq
    }

    pub(crate) fn first_sequence(&self) -> u64 {
        self.evicted
    }

    /// The next event timestamp strictly after `at_ms` (for single-step scrubbing).
    pub fn next_event_ms(&self, at_ms: u64) -> Option<u64> {
        self.events
            .iter()
            .find(|e| e.at_ms > at_ms)
            .map(|e| e.at_ms)
    }

    /// The previous event timestamp strictly before `at_ms`.
    pub fn prev_event_ms(&self, at_ms: u64) -> Option<u64> {
        self.events
            .iter()
            .rev()
            .find(|e| e.at_ms < at_ms)
            .map(|e| e.at_ms)
    }

    /// If the gap from `at_ms` to the next recorded event exceeds `threshold_ms`,
    /// return that next event's time so playback can skip the idle stretch. `None`
    /// when the gap is small (normal pacing) or there is no later event.
    pub fn skip_target(&self, at_ms: u64, threshold_ms: u64) -> Option<u64> {
        let next = self.next_event_ms(at_ms)?;
        (next.saturating_sub(at_ms) > threshold_ms).then_some(next)
    }

    /// Search across time: the timestamp of the first frame (in the given
    /// direction from `from_ms`) whose reconstructed grid contains `needle`
    /// (case-insensitive). Reconstructs incrementally from the retained front and
    /// tests the styling-agnostic [`grid_text`], so it finds strings that only
    /// ever appeared inside full-screen apps (never in scrollback). Bounded by the
    /// recording budget; `None` if no frame matches.
    #[cfg(test)]
    pub fn search_next(&self, needle: &str, from_ms: u64, reverse: bool) -> Option<u64> {
        let needle = needle.trim();
        if needle.is_empty() {
            return None;
        }
        let needle = needle.to_lowercase();
        let mut best_before: Option<u64> = None;
        let mut emu = AlacrittyEmulator::new(self.base_rows, self.base_cols, REPLAY_SCROLLBACK);
        let mut events = self.events.iter().peekable();
        while let Some(first) = events.next() {
            let at_ms = first.at_ms;
            for ev in std::iter::once(first).chain(std::iter::from_fn(|| {
                (events.peek().is_some_and(|ev| ev.at_ms == at_ms))
                    .then(|| events.next())
                    .flatten()
            })) {
                match &ev.kind {
                    EventKind::Bytes(b) => emu.advance(b),
                    EventKind::Resize { rows, cols } => emu.resize(*rows, *cols),
                }
            }
            // A timestamp is one visible frame: sample only after all events at
            // that millisecond have been applied.
            if grid_text(&emu).to_lowercase().contains(&needle) {
                if reverse {
                    if at_ms < from_ms {
                        best_before = Some(at_ms);
                    }
                } else if at_ms > from_ms {
                    return Some(at_ms);
                }
            }
        }
        best_before
    }

    /// Timestamps of the retained keyframes — the scrubber draws a tick at each,
    /// so the timeline shows where activity clustered.
    pub fn keyframe_times(&self) -> impl Iterator<Item = u64> + '_ {
        self.keyframes.iter().map(|k| k.at_ms)
    }

    /// Export the retained window as an asciicast v2 stream into `out`. The
    /// header geometry is the pane's size at the earliest retained event; event
    /// times are rebased so the first retained event sits at t=0. Returns the
    /// covered span in milliseconds (`end - start`). This is honestly a *tail*:
    /// it exports only what the `[replay]` budget still holds, so the caller
    /// should report the span to the user.
    pub fn export_cast<W: std::io::Write>(&self, out: W) -> std::io::Result<u64> {
        use thegn_core::asciicast::{CastWriter, Header, Utf8Carry};
        let base = self.start_ms();
        let mut header = Header::new(self.base_cols, self.base_rows);
        header.term = Some("thegn".to_string());
        let mut writer = CastWriter::new(out, &header)?;
        if self.history_truncated {
            writer.marker(
                0.0,
                "Replay history is partial; earlier parser or grid state is unavailable",
            )?;
        }
        let mut carry = Utf8Carry::default();
        for ev in &self.events {
            let t = (ev.at_ms.saturating_sub(base)) as f64 / 1000.0;
            match &ev.kind {
                EventKind::Bytes(b) => {
                    let text = carry.push(b);
                    if !text.is_empty() {
                        writer.output(t, &text)?;
                    }
                }
                EventKind::Resize { rows, cols } => {
                    writer.resize(t, *cols, *rows)?;
                }
            }
        }
        let tail = carry.flush();
        if !tail.is_empty() {
            let t = (self.end_ms().saturating_sub(base)) as f64 / 1000.0;
            writer.output(t, &tail)?;
        }
        writer.flush()?;
        Ok(self.end_ms().saturating_sub(base))
    }
}

/// Flatten an emulator's visible grid to plain text, one row per line, trailing
/// spaces trimmed. Iterates [`PaneEmulator::cell`] directly (reading `.text`
/// regardless of styling) rather than [`PaneEmulator::row_text`], which returns
/// `None` for any styled row — exactly the alt-screen (vim/htop) case that
/// time-search exists to reach.
pub fn grid_text(emu: &dyn PaneEmulator) -> String {
    let (rows, cols) = emu.size();
    let mut out = String::new();
    for row in 0..rows {
        let mut line = String::new();
        for col in 0..cols {
            match emu.cell(row, col) {
                Some(c) if !c.text.is_empty() => line.push_str(&c.text),
                _ => line.push(' '),
            }
        }
        while line.ends_with(' ') {
            line.pop();
        }
        out.push_str(&line);
        if row + 1 < rows {
            out.push('\n');
        }
    }
    out
}

/// Parse a cy-style time expression — a run of `<n><unit>` segments where unit is
/// `d`/`h`/`m`/`s` (e.g. `1h30s`, `3d`, `90s`, `5m`) — into a [`Duration`]. A bare
/// number is treated as seconds. Returns `None` for empty or malformed input, so
/// the search bar can fall back to a literal/regex query.
pub fn parse_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    // Bare integer ⇒ seconds.
    if let Ok(secs) = s.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let mut total: u64 = 0;
    let mut num: u64 = 0;
    let mut saw_digit = false;
    let mut saw_unit = false;
    for ch in s.chars() {
        if let Some(d) = ch.to_digit(10) {
            num = num.checked_mul(10)?.checked_add(d as u64)?;
            saw_digit = true;
        } else {
            let mult = match ch {
                'd' => 86_400,
                'h' => 3_600,
                'm' => 60,
                's' => 1,
                _ => return None,
            };
            if !saw_digit {
                return None; // unit with no preceding number
            }
            total = total.checked_add(num.checked_mul(mult)?)?;
            num = 0;
            saw_digit = false;
            saw_unit = true;
        }
    }
    // Trailing number with no unit is invalid in a mixed expression.
    if saw_digit || !saw_unit {
        return None;
    }
    Some(Duration::from_secs(total))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> ReplayConfig {
        ReplayConfig::default()
    }

    fn small_budget_cfg() -> ReplayConfig {
        ReplayConfig {
            max_bytes_per_pane: 256,
            keyframe_interval_bytes: 16,
            ..ReplayConfig::default()
        }
    }

    fn replay_cfg(max_bytes_per_pane: u64) -> ReplayConfig {
        ReplayConfig {
            max_bytes_per_pane,
            max_duration_secs: 0,
            keyframe_interval_ms: u64::MAX,
            keyframe_interval_bytes: u64::MAX,
            ..ReplayConfig::default()
        }
    }

    fn expected_logical_charge(rec: &Recording) -> u64 {
        rec.payload_bytes_used
            + (rec.events.len() as u64 + rec.keyframes.len() as u64) * REPLAY_ENTRY_OVERHEAD_BYTES
    }

    #[test]
    fn seek_reconstructs_exact_grid() {
        // Feed a script into a recording and, in lockstep, into a reference
        // emulator; the reconstructed grid at the final time must match.
        let mut rec = Recording::from_config(&cfg(), 24, 80);
        let mut reference = AlacrittyEmulator::new(24, 80, REPLAY_SCROLLBACK);
        let epoch = rec.epoch;
        let script: &[&[u8]] = &[b"hello ", b"world\r\n", b"second line\r\n"];
        for (i, chunk) in script.iter().enumerate() {
            let now = epoch + Duration::from_millis(10 * (i as u64 + 1));
            rec.push_bytes(chunk, now);
            reference.advance(chunk);
        }
        let replayed = rec.reconstruct(rec.end_ms());
        assert_eq!(grid_text(&replayed), grid_text(&reference));
        assert!(grid_text(&replayed).contains("hello world"));
        assert!(grid_text(&replayed).contains("second line"));
    }

    #[test]
    fn eviction_and_oversized_chunks_mark_history_partial() {
        let mut evicted = Recording::from_config(&replay_cfg(140), 24, 80);
        let epoch = evicted.epoch();
        assert!(!evicted.history_truncated());
        evicted.push_bytes(b"\x1b[2;3H  ", epoch);
        evicted.push_bytes(b"X", epoch + Duration::from_millis(1));
        assert!(evicted.history_truncated());
        assert!(evicted.search_snapshot().history_truncated);

        let mut oversized = Recording::from_config(&replay_cfg(140), 24, 80);
        let oversized_epoch = oversized.epoch();
        oversized.push_bytes(&[b'x'; 200], oversized_epoch);
        assert!(oversized.history_truncated());

        let mut retained = Recording::from_config(&replay_cfg(256), 24, 80);
        let retained_epoch = retained.epoch();
        retained.push_bytes(b"small", retained_epoch);
        assert!(!retained.history_truncated());
    }

    #[test]
    fn search_results_disclose_a_partial_retained_window() {
        let mut rec = Recording::from_config(&replay_cfg(140), 24, 80);
        let epoch = rec.epoch();
        rec.push_bytes(b"discarded", epoch);
        rec.push_bytes(b"needle", epoch + Duration::from_millis(1));
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        assert_eq!(
            rec.search_snapshot().search("needle", 0, false, &cancelled),
            SearchResult::PartialMatch(1)
        );
    }

    #[test]
    fn truncated_cast_has_partial_marker_and_fresh_cast_does_not() {
        let mut truncated = Recording::from_config(&replay_cfg(140), 24, 80);
        let epoch = truncated.epoch();
        truncated.push_bytes(b"\x1b[2;3H  ", epoch);
        truncated.push_bytes(b"X", epoch + Duration::from_millis(1));
        let mut cast = Vec::new();
        truncated.export_cast(&mut cast).unwrap();
        let cast = String::from_utf8(cast).unwrap();
        assert!(cast.contains("Replay history is partial"));

        let mut fresh = Recording::from_config(&replay_cfg(256), 24, 80);
        let fresh_epoch = fresh.epoch();
        fresh.push_bytes(b"X", fresh_epoch);
        let mut cast = Vec::new();
        fresh.export_cast(&mut cast).unwrap();
        let cast = String::from_utf8(cast).unwrap();
        assert!(!cast.contains("Replay history is partial"));
    }

    #[test]
    fn seek_to_midpoint_omits_later_output() {
        let mut rec = Recording::from_config(&cfg(), 24, 80);
        let epoch = rec.epoch;
        rec.push_bytes(b"early\r\n", epoch + Duration::from_millis(10));
        rec.push_bytes(b"late\r\n", epoch + Duration::from_millis(1000));
        let mid = rec.reconstruct(500);
        let text = grid_text(&mid);
        assert!(text.contains("early"));
        assert!(!text.contains("late"));
    }

    #[test]
    fn reconstruct_zero_includes_all_zero_time_bytes_and_resize() {
        let mut rec = Recording::from_config(&cfg(), 24, 80);
        let epoch = rec.epoch;
        rec.push_bytes(b"first\r\n", epoch);
        rec.record_resize(10, 40, epoch);
        rec.push_bytes(b"second\r\n", epoch);

        let emu = rec.reconstruct(0);
        assert!(grid_text(&emu).contains("first"));
        assert!(grid_text(&emu).contains("second"));
        assert_eq!(emu.size(), (10, 40));
    }

    #[test]
    fn repeated_sequence_feed_and_backward_rebuild_preserve_same_ms_events_once() {
        let mut rec = Recording::from_config(&cfg(), 24, 80);
        let epoch = rec.epoch;
        rec.push_bytes(b"zero-a\r\n", epoch);
        rec.push_bytes(b"zero-b\r\n", epoch);
        rec.push_bytes(b"later\r\n", epoch + Duration::from_millis(10));

        let (mut emu, cursor) = rec.reconstruct_with_cursor(0);
        let initial = grid_text(&emu);
        assert!(initial.contains("zero-a"));
        assert!(initial.contains("zero-b"));
        let cursor = rec.feed_from_sequence(&mut emu, cursor, 0);
        assert_eq!(
            grid_text(&emu),
            initial,
            "repeating the same interval adds nothing"
        );
        // Feeding through 10ms consumes the later event and advances past it.
        let advanced = rec.feed_from_sequence(&mut emu, cursor, 10);
        assert!(grid_text(&emu).contains("later"));
        assert!(advanced > cursor, "consuming an event advances the cursor");
        let (rebuilt, rebuilt_cursor) = rec.reconstruct_with_cursor(0);
        assert_eq!(
            grid_text(&rebuilt),
            initial,
            "backward seek rebuilds inclusively"
        );
        let mut rebuilt = rebuilt;
        rec.feed_from_sequence(&mut rebuilt, rebuilt_cursor, 10);
        assert_eq!(grid_text(&rebuilt), grid_text(&emu));
    }

    #[test]
    fn search_samples_after_timestamp_group_and_matches_reconstruction() {
        let mut rec = Recording::from_config(&cfg(), 24, 80);
        let epoch = rec.epoch;
        rec.push_bytes(b"transient", epoch);
        rec.push_bytes(b"\r\x1b[2Kfinal", epoch);

        assert!(!grid_text(&rec.reconstruct(0)).contains("transient"));
        assert!(grid_text(&rec.reconstruct(0)).contains("final"));
        assert_eq!(rec.search_next("transient", 1, true), None);
        assert_eq!(rec.search_next("final", 1, true), Some(0));
    }

    #[test]
    fn default_budget_snapshot_searches_past_two_megabytes_and_1100_frames() {
        let mut rec = Recording::from_config(&ReplayConfig::default(), 24, 80);
        let epoch = rec.epoch;
        for i in 0..1_200u64 {
            rec.push_bytes(&[b'x'; 1_800], epoch + Duration::from_millis(i + 1));
        }
        rec.push_bytes(b"\r\nneedle", epoch + Duration::from_millis(1_201));
        rec.push_bytes(b"\r\n", epoch + Duration::from_millis(1_202));
        let retained_payload: usize = rec
            .events
            .iter()
            .map(|event| match &event.kind {
                EventKind::Bytes(bytes) => bytes.len(),
                EventKind::Resize { .. } => 0,
            })
            .sum();
        assert!(retained_payload > 2 * 1024 * 1024);
        assert!(rec.events.len() > 1_100);

        let snapshot = rec.search_snapshot();
        assert_eq!(snapshot.events.len(), rec.events.len());
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        assert_eq!(
            snapshot.search("needle", rec.end_ms(), true, &cancelled),
            SearchResult::Match(1_201),
            "a complete default-budget ring must find a near-tail reverse match"
        );
    }

    #[test]
    fn snapshot_keeps_a_retained_flood_of_tiny_resize_events_complete() {
        let mut rec = Recording::from_config(&replay_cfg(2 * 1024 * 1024), 24, 80);
        let epoch = rec.epoch;
        for _ in 0..20_001 {
            rec.record_resize(1, 1, epoch);
        }
        let snapshot = rec.search_snapshot();
        assert_eq!(snapshot.events.len(), rec.events.len());
        assert_eq!(
            snapshot.search(
                "never-present",
                0,
                false,
                &std::sync::atomic::AtomicBool::new(false),
            ),
            SearchResult::NoMatch,
            "a complete retained event flood must not hit an arbitrary snapshot cap"
        );
    }

    #[test]
    fn search_rejects_large_grids_before_emulator_allocation() {
        let rec = Recording::from_config(&cfg(), u16::MAX, u16::MAX);
        let snapshot = rec.search_snapshot();
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        assert_eq!(
            snapshot.search("anything", 0, false, &cancelled),
            SearchResult::Incomplete,
            "a grid above the cell ceiling must be reported incomplete"
        );
    }

    #[test]
    fn search_rejects_oversized_resize_before_emulator_allocation() {
        let mut rec = Recording::from_config(&cfg(), 24, 80);
        let epoch = rec.epoch();
        rec.record_resize(6_000, 6_000, epoch);
        let snapshot = rec.search_snapshot();

        assert_eq!(
            snapshot.search(
                "anything",
                0,
                false,
                &std::sync::atomic::AtomicBool::new(false),
            ),
            SearchResult::Incomplete,
            "a single resize must not allocate an oversized scratch grid"
        );
    }

    #[test]
    fn search_observes_cancellation_before_scanning() {
        let mut rec = Recording::from_config(&cfg(), 24, 80);
        let epoch = rec.epoch;
        rec.push_bytes(b"payload", epoch);
        let snapshot = rec.search_snapshot();
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        assert_eq!(
            snapshot.search("payload", 0, false, &cancelled),
            SearchResult::Cancelled
        );
    }

    #[test]
    fn budget_eviction_drops_oldest_and_orphaned_keyframes() {
        let mut rec = Recording::from_config(&small_budget_cfg(), 24, 80);
        let epoch = rec.epoch;
        // Push well past the 256-byte budget in 16-byte chunks.
        for i in 0..20u64 {
            let chunk = [b'x'; 16];
            rec.push_bytes(&chunk, epoch + Duration::from_millis(i + 1));
        }
        assert!(
            rec.bytes_used <= rec.budget.max_bytes,
            "byte budget enforced"
        );
        assert_eq!(rec.bytes_used, expected_logical_charge(&rec));
        assert!(rec.evicted > 0, "some events evicted");
        // Every surviving keyframe must still point at a retained event.
        for k in &rec.keyframes {
            assert!(
                k.event_seq >= rec.evicted,
                "orphaned keyframe survived eviction"
            );
        }
    }

    #[test]
    fn resize_flood_is_charged_even_at_one_timestamp() {
        let mut rec = Recording::from_config(&replay_cfg(512), 24, 80);
        let epoch = rec.epoch;
        for i in 0..1000 {
            rec.record_resize(10 + (i % 10) as u16, 40, epoch);
            assert!(rec.bytes_used <= rec.budget.max_bytes);
            assert_eq!(rec.bytes_used, expected_logical_charge(&rec));
        }
        assert!(rec.evicted > 0, "resize-only events consume the budget");
        assert!(rec.events.len() <= 512 / REPLAY_ENTRY_OVERHEAD_BYTES as usize);
        assert_eq!(rec.payload_bytes_used, 0);
    }

    #[test]
    fn oversized_chunk_keeps_its_newest_suffix_within_budget() {
        let mut rec = Recording::from_config(&replay_cfg(256), 24, 80);
        let epoch = rec.epoch;
        let chunk: Vec<u8> = (0..600).map(|n| (n % 251) as u8).collect();
        rec.push_bytes(&chunk, epoch);

        let retained = rec.events.back().expect("suffix retained");
        let EventKind::Bytes(retained) = &retained.kind else {
            panic!("byte event retained");
        };
        let payload_budget = 256 - 2 * REPLAY_ENTRY_OVERHEAD_BYTES as usize;
        assert_eq!(retained.as_ref(), &chunk[chunk.len() - payload_budget..]);
        assert_eq!(rec.payload_bytes_used, payload_budget as u64);
        assert!(rec.bytes_used <= rec.budget.max_bytes);
        assert_eq!(rec.bytes_used, expected_logical_charge(&rec));
    }

    #[test]
    fn oversized_chunk_after_small_one_keeps_newest_suffix() {
        // The first chunk's keyframe marker is refunded as its event is popped,
        // so evicting "a" alone must satisfy the budget; the freshly admitted
        // (truncated) suffix must not be evicted with it.
        let mut rec = Recording::from_config(&replay_cfg(256), 24, 80);
        let epoch = rec.epoch;
        rec.push_bytes(b"a", epoch);
        rec.push_bytes(&[0u8; 600], epoch);

        assert_eq!(rec.events.len(), 1, "newest suffix retained");
        let Some(Event {
            kind: EventKind::Bytes(b),
            ..
        }) = rec.events.back()
        else {
            panic!("byte event retained");
        };
        assert_eq!(b.len(), 192);
        assert!(rec.bytes_used <= rec.budget.max_bytes);
        assert_eq!(rec.bytes_used, expected_logical_charge(&rec));
    }

    #[test]
    fn keyframe_markers_are_charged_and_released_with_their_events() {
        let mut rec = Recording::from_config(
            &ReplayConfig {
                keyframe_interval_bytes: 1,
                ..replay_cfg(512)
            },
            24,
            80,
        );
        let epoch = rec.epoch;
        rec.push_bytes(b"x", epoch);
        assert_eq!(rec.keyframes.len(), 1);
        assert_eq!(
            rec.bytes_used,
            1 + 2 * REPLAY_ENTRY_OVERHEAD_BYTES,
            "one event and its marker each carry overhead"
        );

        rec.budget.max_bytes = 0;
        rec.evict(0);
        assert!(rec.events.is_empty());
        assert!(rec.keyframes.is_empty());
        assert_eq!(rec.payload_bytes_used, 0);
        assert_eq!(rec.bytes_used, 0);
    }

    #[test]
    fn event_is_evicted_when_even_its_overhead_cannot_fit() {
        let mut rec = Recording::from_config(&replay_cfg(0), 24, 80);
        let epoch = rec.epoch;
        rec.record_resize(10, 40, epoch);
        assert!(rec.is_empty(), "zero-byte budget may retain no event");
        assert_eq!(rec.bytes_used, 0);
        assert_eq!(rec.evicted, 1);
    }

    #[test]
    fn zero_duration_disables_time_eviction_but_not_byte_accounting() {
        let mut rec = Recording::from_config(
            &ReplayConfig {
                max_duration_secs: 0,
                ..replay_cfg(1024)
            },
            24,
            80,
        );
        let epoch = rec.epoch;
        rec.record_resize(10, 40, epoch);
        rec.record_resize(20, 80, epoch + Duration::from_secs(10_000));
        assert_eq!(rec.evicted, 0);
        assert_eq!(rec.events.len(), 2);
        assert_eq!(rec.bytes_used, 2 * REPLAY_ENTRY_OVERHEAD_BYTES);
    }

    #[test]
    fn idle_recording_expires_without_another_event_but_zero_duration_does_not() {
        let mut rec = Recording::from_config(
            &ReplayConfig {
                max_duration_secs: 1,
                ..replay_cfg(1024)
            },
            24,
            80,
        );
        let epoch = rec.epoch();
        rec.push_bytes(b"retained", epoch);
        assert!(!rec.is_expired_at(epoch + Duration::from_secs(1)));
        assert!(rec.is_expired_at(epoch + Duration::from_secs(2)));

        rec.budget.max_duration_ms = 0;
        assert!(!rec.is_expired_at(epoch + Duration::from_secs(10_000)));
    }

    #[test]
    fn duration_budget_evicts_old_events() {
        let c = ReplayConfig {
            max_duration_secs: 1,
            ..ReplayConfig::default()
        };
        let mut rec = Recording::from_config(&c, 24, 80);
        let epoch = rec.epoch;
        rec.push_bytes(b"old\r\n", epoch + Duration::from_millis(1));
        // 3s later — the 1s window should have evicted the first event.
        rec.push_bytes(b"new\r\n", epoch + Duration::from_millis(3000));
        assert!(rec.evicted >= 1, "stale event evicted by duration budget");
        assert!(rec.start_ms() >= 3000, "front advanced past the window");
    }

    #[test]
    fn resize_replays_at_the_right_time() {
        let mut rec = Recording::from_config(&cfg(), 24, 80);
        let epoch = rec.epoch;
        rec.push_bytes(b"before\r\n", epoch + Duration::from_millis(10));
        rec.record_resize(10, 40, epoch + Duration::from_millis(20));
        rec.push_bytes(b"after\r\n", epoch + Duration::from_millis(30));
        let (rows, cols) = rec.reconstruct(rec.end_ms()).size();
        assert_eq!((rows, cols), (10, 40));
    }

    #[test]
    fn search_finds_alt_screen_string_never_in_scrollback() {
        // Simulate a full-screen app: enter the alternate screen, cursor-address
        // and paint a line, then LEAVE the alt screen — so the string is
        // overwritten and never lands in the main-screen scrollback. Scrollback
        // search (row_text) can't find it; time-search must.
        let mut rec = Recording::from_config(&cfg(), 24, 80);
        let epoch = rec.epoch;
        rec.push_bytes(b"$ vim\r\n", epoch + Duration::from_millis(10));
        // Enter alt screen (DECSET 1049), home cursor, paint the transient text.
        rec.push_bytes(
            b"\x1b[?1049h\x1b[H-- COMPILE ERROR: needle_xyz --",
            epoch + Duration::from_millis(20),
        );
        // Leave the alt screen (DECRST 1049) — the transient frame is gone.
        rec.push_bytes(b"\x1b[?1049l$ \r\n", epoch + Duration::from_millis(30));

        // The final live grid must NOT contain the string …
        let live = rec.reconstruct(rec.end_ms());
        assert!(
            !grid_text(&live).contains("needle_xyz"),
            "string should be gone from the live grid"
        );
        // … but time-search finds the frame where it appeared.
        let hit = rec.search_next("needle_xyz", 0, false);
        assert_eq!(hit, Some(20), "time-search locates the alt-screen frame");

        // Seeking there reconstructs a grid that shows it.
        let at = rec.reconstruct(hit.unwrap());
        assert!(grid_text(&at).contains("needle_xyz"));
    }

    #[test]
    fn search_reverse_finds_earlier_match() {
        let mut rec = Recording::from_config(&cfg(), 24, 80);
        let epoch = rec.epoch;
        rec.push_bytes(b"alpha\r\n", epoch + Duration::from_millis(10));
        rec.push_bytes(b"beta\r\n", epoch + Duration::from_millis(20));
        // Reverse search from *between* the two events finds the latest prior
        // match — the frame at t=10 (the t=20 frame is after the cursor).
        assert_eq!(rec.search_next("alpha", 15, true), Some(10));
        // Forward search from 0 finds the first frame containing "beta".
        assert_eq!(rec.search_next("beta", 0, false), Some(20));
        // Reverse from the end returns the most recent matching frame.
        assert_eq!(rec.search_next("beta", 1000, true), Some(20));
        // Missing needle ⇒ None.
        assert_eq!(rec.search_next("gamma", 0, false), None);
    }

    #[test]
    fn skip_target_collapses_only_large_gaps() {
        let mut rec = Recording::from_config(&cfg(), 24, 80);
        let epoch = rec.epoch;
        rec.push_bytes(b"a", epoch + Duration::from_millis(100));
        rec.push_bytes(b"b", epoch + Duration::from_millis(5000)); // 4.9s idle gap
        // A 1s threshold ⇒ the gap after t=100 collapses to the next event (5000).
        assert_eq!(rec.skip_target(100, 1000), Some(5000));
        // From t=5000 there's no later event.
        assert_eq!(rec.skip_target(5000, 1000), None);
    }

    #[test]
    fn export_cast_rebases_times_and_records_geometry() {
        let mut rec = Recording::from_config(&cfg(), 24, 80);
        let epoch = rec.epoch;
        rec.push_bytes(b"hello ", epoch + Duration::from_millis(500));
        rec.record_resize(40, 120, epoch + Duration::from_millis(700));
        rec.push_bytes("wörld\r\n".as_bytes(), epoch + Duration::from_millis(900));
        let mut buf: Vec<u8> = Vec::new();
        let span = rec.export_cast(&mut buf).unwrap();
        assert_eq!(span, 400); // 900 - 500
        let text = String::from_utf8(buf).unwrap();
        let mut lines = text.lines();
        // Header carries the geometry at the earliest retained event.
        let header: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(header["version"], 2);
        assert_eq!(header["width"], 80);
        assert_eq!(header["height"], 24);
        // First output event is rebased to t=0.
        let first: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(first[0], 0.0);
        assert_eq!(first[1], "o");
        assert_eq!(first[2], "hello ");
        // A resize event at t=0.2, then the second output carrying the glyph.
        let resize: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(resize[1], "r");
        assert_eq!(resize[2], "120x40");
        let second: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(second[1], "o");
        assert!(second[2].as_str().unwrap().contains("wörld"));
    }

    #[test]
    fn parse_duration_table() {
        assert_eq!(parse_duration("90s"), Some(Duration::from_secs(90)));
        assert_eq!(parse_duration("5m"), Some(Duration::from_secs(300)));
        assert_eq!(parse_duration("1h30s"), Some(Duration::from_secs(3630)));
        assert_eq!(parse_duration("3d"), Some(Duration::from_secs(259_200)));
        assert_eq!(parse_duration("2h15m"), Some(Duration::from_secs(8100)));
        assert_eq!(parse_duration("42"), Some(Duration::from_secs(42)));
        assert_eq!(parse_duration(""), None);
        assert_eq!(parse_duration("abc"), None);
        assert_eq!(parse_duration("10x"), None);
        assert_eq!(parse_duration("h"), None);
        assert_eq!(parse_duration("1h30"), None); // trailing unitless number
    }

    #[test]
    fn disabled_config_is_the_callers_null_check() {
        // Documents the contract: when disabled the caller holds `None` and never
        // constructs a Recording. Here we just assert the default is enabled.
        assert!(ReplayConfig::default().enabled);
    }

    #[test]
    fn replay_store_round_trips_output_resize_timestamps_and_truncation() {
        let temp = tempfile::tempdir().unwrap();
        let store = ReplayStore::new(temp.path());
        let session = ReplayKey::new("session-1").unwrap();
        let pane = ReplayKey::new("42").unwrap();
        let epoch = Instant::now();
        let mut recording = Recording::from_config_at(&cfg(), 24, 80, 1_799_999_999_950, epoch);
        recording.push_bytes(b"before\r\n", epoch + Duration::from_millis(10));
        recording.record_resize(10, 40, epoch + Duration::from_millis(20));
        recording.push_bytes(b"after\r\n", epoch + Duration::from_millis(35));
        let snapshot = ReplaySnapshot::capture_at(
            &recording,
            UNIX_EPOCH + Duration::from_millis(1_800_000_000_000),
        )
        .unwrap();
        assert_eq!(snapshot.captured_at_unix_ms, 1_800_000_000_000);
        assert_eq!(snapshot.started_at_unix_ms, 1_799_999_999_950);
        store.save(&session, &pane, &snapshot).unwrap();

        let loaded = store.load(&session, &pane, &cfg()).unwrap().unwrap();
        assert_eq!(loaded.captured_at_unix_ms, 1_800_000_000_000);
        assert_eq!(loaded.started_at_unix_ms, 1_799_999_999_950);
        let restored = loaded.into_recording(&cfg()).unwrap();
        assert_eq!(restored.start_ms(), 10);
        assert_eq!(restored.end_ms(), 35);
        assert_eq!(restored.reconstruct(35).size(), (10, 40));
        let grid = grid_text(&restored.reconstruct(35));
        assert!(grid.contains("before"));
        assert!(grid.contains("after"));

        let truncated_epoch = Instant::now();
        let mut truncated =
            Recording::from_config_at(&replay_cfg(140), 24, 80, 1_800_000_000_000, truncated_epoch);
        truncated.push_bytes(b"discarded", truncated_epoch);
        truncated.push_bytes(b"retained", truncated_epoch + Duration::from_millis(1));
        let truncated_snapshot = ReplaySnapshot::capture(
            &truncated,
            UNIX_EPOCH + Duration::from_millis(1_800_000_000_001),
        )
        .unwrap();
        store
            .save(
                &session,
                &ReplayKey::new("43").unwrap(),
                &truncated_snapshot,
            )
            .unwrap();
        let loaded = store
            .load(&session, &ReplayKey::new("43").unwrap(), &replay_cfg(140))
            .unwrap()
            .unwrap();
        assert!(loaded.history_truncated);
        assert!(
            loaded
                .into_recording(&replay_cfg(140))
                .unwrap()
                .history_truncated()
        );
    }

    #[test]
    fn replay_store_rejects_bad_keys_oversized_and_malformed_files() {
        let temp = tempfile::tempdir().unwrap();
        let store = ReplayStore::new(temp.path());
        assert!(ReplayKey::new("../escape").is_err());
        assert!(ReplayKey::new(".").is_err());

        let session = ReplayKey::new("session").unwrap();
        let pane = ReplayKey::new("1").unwrap();
        let mut recording = Recording::from_config_at(
            &ReplayConfig {
                max_bytes_per_pane: 128,
                ..ReplayConfig::default()
            },
            24,
            80,
            0,
            Instant::now(),
        );
        let epoch = recording.epoch();
        recording.push_bytes(b"x", epoch);
        let mut snapshot = ReplaySnapshot::capture(&recording, UNIX_EPOCH).unwrap();
        snapshot.events.push(SnapshotEvent {
            at_ms: 1,
            kind: SnapshotEventKind::Bytes(vec![b'x'; 128]),
        });
        store.save(&session, &pane, &snapshot).unwrap();
        assert!(
            store
                .load(
                    &session,
                    &pane,
                    &ReplayConfig {
                        max_bytes_per_pane: 128,
                        ..ReplayConfig::default()
                    }
                )
                .is_err()
        );

        let session_dir = temp.path().join("thegn/replay/session");
        std::fs::write(session_dir.join("2.tgr"), b"not-json").unwrap();
        assert!(
            store
                .load(&session, &ReplayKey::new("2").unwrap(), &cfg())
                .is_err()
        );
    }

    #[test]
    fn replay_store_is_private_and_profile_roots_are_independent() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let key = ReplayKey::new("same-session").unwrap();
        let pane = ReplayKey::new("1").unwrap();
        let mut recording = Recording::from_config(&cfg(), 24, 80);
        let epoch = recording.epoch();
        recording.push_bytes(b"first profile", epoch);
        let snapshot = ReplaySnapshot::capture(&recording, SystemTime::now()).unwrap();

        let first_store = ReplayStore::new(first.path());
        let second_store = ReplayStore::new(second.path());
        first_store.save(&key, &pane, &snapshot).unwrap();
        let mut other_recording = Recording::from_config(&cfg(), 24, 80);
        let other_epoch = other_recording.epoch();
        other_recording.push_bytes(b"second profile", other_epoch);
        let other_snapshot = ReplaySnapshot::capture(&other_recording, SystemTime::now()).unwrap();
        second_store.save(&key, &pane, &other_snapshot).unwrap();
        let first_loaded = first_store
            .load(&key, &pane, &cfg())
            .unwrap()
            .unwrap()
            .into_recording(&cfg())
            .unwrap();
        let second_loaded = second_store
            .load(&key, &pane, &cfg())
            .unwrap()
            .unwrap()
            .into_recording(&cfg())
            .unwrap();
        assert!(
            grid_text(&first_loaded.reconstruct(first_loaded.end_ms())).contains("first profile")
        );
        assert!(
            grid_text(&second_loaded.reconstruct(second_loaded.end_ms()))
                .contains("second profile")
        );

        let file = first.path().join("thegn/replay/same-session/1.tgr");
        crate::platform::test_assert_owner_only_permissions(
            &file,
            &first.path().join("thegn/replay/same-session"),
        );
    }

    #[test]
    fn replay_store_rejects_case_colliding_keys_and_zero_geometry() {
        assert!(ReplayKey::new("PaneA").is_err());
        assert!(ReplayKey::new("sessionA").is_err());

        let temp = tempfile::tempdir().unwrap();
        let store = ReplayStore::new(temp.path());
        let session = ReplayKey::new("session").unwrap();
        let pane = ReplayKey::new("pane").unwrap();
        let valid = ReplaySnapshot::capture(
            &Recording::from_config_at(&cfg(), 24, 80, 0, Instant::now()),
            UNIX_EPOCH,
        )
        .unwrap();
        store.save(&session, &pane, &valid).unwrap();
        let mut invalid = valid.clone();
        invalid.events.push(SnapshotEvent {
            at_ms: 0,
            kind: SnapshotEventKind::Resize { rows: 0, cols: 80 },
        });
        assert!(store.save(&session, &pane, &invalid).is_err());
        assert!(store.load(&session, &pane, &cfg()).unwrap().is_some());

        let mut recording = Recording::from_config(&cfg(), 24, 80);
        let epoch = recording.epoch();
        recording.record_resize(0, 80, epoch);
        let snapshot = ReplaySnapshot::capture(&recording, UNIX_EPOCH);
        assert!(snapshot.is_err());

        for (rows, cols) in [(0, 80), (24, 0)] {
            let mut snapshot =
                ReplaySnapshot::capture(&Recording::from_config(&cfg(), 24, 80), UNIX_EPOCH)
                    .unwrap();
            snapshot.events.push(SnapshotEvent {
                at_ms: 0,
                kind: SnapshotEventKind::Resize { rows, cols },
            });
            assert!(snapshot.validate(&cfg()).is_err());
        }
    }

    #[test]
    fn replay_store_bounds_file_read_before_json_decode() {
        let temp = tempfile::tempdir().unwrap();
        let store = ReplayStore::new(temp.path());
        let session = ReplayKey::new("session").unwrap();
        let pane = ReplayKey::new("pane").unwrap();
        // Let the store create its private directory chain (a plain
        // `create_dir_all` leaves group/other bits, which the store refuses).
        let mut recording = Recording::from_config(&cfg(), 24, 80);
        let epoch = recording.epoch();
        recording.push_bytes(b"x", epoch);
        let snapshot = ReplaySnapshot::capture(&recording, SystemTime::now()).unwrap();
        store
            .save(&session, &ReplayKey::new("other").unwrap(), &snapshot)
            .unwrap();
        let session_dir = temp.path().join("thegn/replay/session");
        // This is deliberately not JSON. A generic decode error would prove
        // parsing ran; the derived 128-byte-budget read cap rejects it first.
        std::fs::write(session_dir.join("pane.tgr"), vec![b'{'; 4_096]).unwrap();
        let error = store
            .load(
                &session,
                &pane,
                &ReplayConfig {
                    max_bytes_per_pane: 128,
                    ..ReplayConfig::default()
                },
            )
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("exceeds"));
    }

    #[test]
    fn replay_store_rejects_symlinked_profile_intermediate_for_reads_and_writes() {
        let profile = tempfile::tempdir().unwrap();
        let other_profile = tempfile::tempdir().unwrap();
        let session = ReplayKey::new("same-session").unwrap();
        let pane = ReplayKey::new("pane").unwrap();
        let store = ReplayStore::new(profile.path());
        let other_store = ReplayStore::new(other_profile.path());
        let mut recording = Recording::from_config(&cfg(), 24, 80);
        recording.push_bytes(b"other profile secret", recording.epoch());
        let snapshot = ReplaySnapshot::capture(&recording, SystemTime::now()).unwrap();
        other_store.save(&session, &pane, &snapshot).unwrap();

        std::fs::create_dir(profile.path().join("thegn")).unwrap();
        std::fs::remove_dir(profile.path().join("thegn")).unwrap();
        crate::platform::symlink_dir_for_test(
            &other_profile.path().join("thegn"),
            &profile.path().join("thegn"),
        )
        .unwrap();
        assert!(store.load(&session, &pane, &cfg()).is_err());
        assert!(store.save(&session, &pane, &snapshot).is_err());
        let loaded = other_store.load(&session, &pane, &cfg()).unwrap().unwrap();
        assert!(
            grid_text(&loaded.into_recording(&cfg()).unwrap().reconstruct(0))
                .contains("other profile secret")
        );
    }

    #[test]
    fn named_profile_store_roots_are_distinct_on_every_host_os() {
        let base = PathBuf::from("profiles-base");
        let first = thegn_core::profile::ProfilePaths {
            name: "work".to_string(),
            root: base.join("profiles/work"),
        };
        let second = thegn_core::profile::ProfilePaths {
            name: "personal".to_string(),
            root: base.join("profiles/personal"),
        };
        let first_store = ReplayStore::for_profile(&first);
        let second_store = ReplayStore::for_profile(&second);
        assert_ne!(first_store.root, second_store.root);
        assert_eq!(first_store.root, base.join("profiles/work/state"));
        assert_eq!(second_store.root, base.join("profiles/personal/state"));
    }

    #[test]
    fn restored_recording_appends_after_retained_tail() {
        let source_epoch = Instant::now();
        let mut source = Recording::from_config_at(&cfg(), 24, 80, 970, source_epoch);
        source.push_bytes(b"tail\r\n", source_epoch + Duration::from_millis(20));
        let snapshot =
            ReplaySnapshot::capture_at(&source, UNIX_EPOCH + Duration::from_millis(1_000)).unwrap();
        let mut restored = snapshot
            .into_recording_at(&cfg(), source_epoch + Duration::from_secs(10))
            .unwrap();
        let restore_now = source_epoch + Duration::from_secs(10);
        restored.push_bytes(b" appended", restore_now);
        assert!(restored.end_ms() >= 20);
        let appended =
            ReplaySnapshot::capture_at(&restored, UNIX_EPOCH + Duration::from_millis(1_010))
                .unwrap();
        assert_eq!(appended.started_at_unix_ms, 970);
        assert_eq!(appended.captured_at_unix_ms, 1_010);
        assert!(appended.validate(&cfg()).is_ok());
    }
}
