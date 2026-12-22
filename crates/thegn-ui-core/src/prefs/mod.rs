//! Client preferences: presentation state that belongs to one *seat*, not to a
//! workspace.
//!
//! Panel and sidebar width, sidebar mode and sort, which rows are collapsed or
//! pinned, the keymap preset, command-palette usage, yank registers and the
//! monitor's toggles are properties of the person at this keyboard and screen.
//! A second client attached to the same workspace has its own. They therefore
//! live in a client-local document, never in the service's workspace state, and
//! any frontend can keep one: the terminal UI in a file, a browser in
//! `localStorage`. This module is the pure half of that: the typed document,
//! its bounds and merge rules, a [`PrefsStore`] seam to persist it behind, and
//! the debounce policy ([`schedule::WriteSchedule`]). It does no I/O and no
//! timing, so it compiles for `wasm32-unknown-unknown`.
//!
//! # Compatibility
//!
//! The document is versioned ([`SCHEMA_VERSION`]) and every struct is
//! `#[serde(default)]`, so a field added later is absent-means-default for an
//! older file. Every struct also keeps the keys it does not know in an `extra`
//! map and writes them back, so a client older than the document does not
//! destroy a newer client's keys when it saves. A document written by a newer
//! schema keeps its higher `version` on save for the same reason.
//!
//! # Bounds
//!
//! Every collection is capped (see the group modules) and the cap is enforced
//! both on mutation and on load, so a hand-edited or runaway file cannot grow
//! the document without limit or make the first-frame read expensive.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

pub mod monitor;
pub mod palette;
pub mod panel;
pub mod registers;
pub mod schedule;
pub mod sidebar;

pub use monitor::MonitorPrefs;
pub use palette::PalettePrefs;
pub use panel::PanelPrefs;
pub use registers::RegisterPrefs;
pub use schedule::WriteSchedule;
pub use sidebar::{SidebarPrefs, pin_order};

/// The schema this build writes.
pub const SCHEMA_VERSION: u32 = 1;

/// The largest document [`ClientPrefs::from_json`] will parse. The per-group
/// caps keep a document written by this crate far below it; it exists so a
/// corrupt or hostile file cannot make the pre-first-frame read allocate
/// without limit.
pub const MAX_DOCUMENT_BYTES: usize = 16 * 1024 * 1024;

/// The most row keys any one set or map in a group holds.
pub const MAX_KEYS: usize = 2048;
/// The longest row key, in bytes.
pub const MAX_KEY_LEN: usize = 512;

/// Keys this build does not know, kept so they round-trip.
pub type Extra = BTreeMap<String, serde_json::Value>;

pub(crate) fn key_ok(key: &str) -> bool {
    !key.is_empty() && key.len() <= MAX_KEY_LEN
}

/// The keymap preset a user chose (or dismissed the first-launch picker for).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeymapPrefs {
    /// `None` = never asked; `Some("default")` = asked and declined.
    pub preset: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// The whole client-preferences document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClientPrefs {
    /// Schema version; never lowered on save.
    pub version: u32,
    pub sidebar: SidebarPrefs,
    pub panel: PanelPrefs,
    pub palette: PalettePrefs,
    pub monitor: MonitorPrefs,
    pub keymap: KeymapPrefs,
    pub registers: RegisterPrefs,
    /// Groups already imported from an older store, so each import runs once.
    pub migrated: BTreeSet<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for ClientPrefs {
    fn default() -> Self {
        Self {
            version: SCHEMA_VERSION,
            sidebar: SidebarPrefs::default(),
            panel: PanelPrefs::default(),
            palette: PalettePrefs::default(),
            monitor: MonitorPrefs::default(),
            keymap: KeymapPrefs::default(),
            registers: RegisterPrefs::default(),
            migrated: BTreeSet::new(),
            extra: Extra::new(),
        }
    }
}

/// Why a document could not be read or written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrefsError {
    /// The stored bytes are not a preferences document.
    Corrupt(String),
    /// The document is larger than [`MAX_DOCUMENT_BYTES`].
    TooLarge(usize),
    /// The document could not be serialized.
    Encode(String),
    /// The backing store failed (disk, quota, permissions).
    Io(String),
}

impl std::fmt::Display for PrefsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Corrupt(why) => write!(f, "client preferences are unreadable: {why}"),
            Self::TooLarge(n) => write!(
                f,
                "client preferences are {n} bytes, over the {MAX_DOCUMENT_BYTES} byte limit"
            ),
            Self::Encode(why) => write!(f, "client preferences could not be encoded: {why}"),
            Self::Io(why) => write!(f, "client preferences store failed: {why}"),
        }
    }
}

impl std::error::Error for PrefsError {}

impl ClientPrefs {
    /// Parse a stored document and enforce every bound on it.
    pub fn from_json(bytes: &[u8]) -> Result<Self, PrefsError> {
        if bytes.len() > MAX_DOCUMENT_BYTES {
            return Err(PrefsError::TooLarge(bytes.len()));
        }
        let mut prefs: Self =
            serde_json::from_slice(bytes).map_err(|e| PrefsError::Corrupt(e.to_string()))?;
        prefs.normalize();
        Ok(prefs)
    }

    /// Serialize for storage.
    pub fn to_json(&self) -> Result<String, PrefsError> {
        serde_json::to_string_pretty(self).map_err(|e| PrefsError::Encode(e.to_string()))
    }

    /// Enforce the bounds on a document that came from outside, and lift
    /// `version` to at least [`SCHEMA_VERSION`] (never lower it).
    pub fn normalize(&mut self) {
        self.version = self.version.max(SCHEMA_VERSION);
        self.sidebar.normalize();
        self.panel.normalize();
        self.palette.normalize();
        self.monitor.normalize();
        self.registers.normalize();
        self.migrated.retain(|g| key_ok(g));
        while self.migrated.len() > MAX_KEYS {
            self.migrated.pop_last();
        }
    }

    /// Whether `group` was already imported from an older store.
    pub fn is_migrated(&self, group: &str) -> bool {
        self.migrated.contains(group)
    }

    /// Record that `group` was imported, so the import never runs again.
    pub fn mark_migrated(&mut self, group: &str) {
        if key_ok(group) {
            self.migrated.insert(group.to_string());
        }
    }
}

/// Where a [`ClientPrefs`] document is kept: a file on a desktop, `localStorage`
/// in a browser. Implementations do the I/O; everything else here is pure.
///
/// `save` is called with the whole document and must replace the stored one
/// atomically (a reader sees the old document or the new one, never a torn
/// one). Callers coalesce saves with a [`WriteSchedule`] and, on a desktop, run
/// them off the event loop.
pub trait PrefsStore {
    /// The stored document, or `Ok(None)` when nothing has been stored yet
    /// (a first run, which is what triggers any one-time import).
    fn load(&self) -> Result<Option<ClientPrefs>, PrefsError>;

    /// Replace the stored document.
    fn save(&self, prefs: &ClientPrefs) -> Result<(), PrefsError>;
}

/// What [`load_or_default`] found.
#[derive(Debug, Clone, PartialEq)]
pub struct Loaded {
    /// The document to use: the stored one, or defaults.
    pub prefs: ClientPrefs,
    /// Nothing was stored (so a one-time import should run).
    pub first_run: bool,
    /// The store could not be read; `prefs` is the defaults. The caller owes
    /// the user exactly one warning.
    pub error: Option<PrefsError>,
}

/// Load from `store`, degrading to defaults instead of failing: an unreadable
/// or corrupt document must never stop a client starting.
pub fn load_or_default(store: &dyn PrefsStore) -> Loaded {
    match store.load() {
        Ok(Some(prefs)) => Loaded {
            prefs,
            first_run: false,
            error: None,
        },
        Ok(None) => Loaded {
            prefs: ClientPrefs::default(),
            first_run: true,
            error: None,
        },
        Err(error) => Loaded {
            prefs: ClientPrefs::default(),
            first_run: false,
            error: Some(error),
        },
    }
}

#[cfg(test)]
mod tests;
