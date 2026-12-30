//! The terminal UI's client-preferences store: presentation state that belongs
//! to this seat (sidebar and panel layout, keymap preset, monitor toggles, …)
//! kept in one small JSON file, never in the workspace state.
//!
//! The document type, its bounds and the debounce policy are the portable
//! [`thegn_ui_core::prefs`]; this module is the desktop half: a file-backed
//! [`PrefsStore`], a process-wide in-memory copy the event loop mutates, and a
//! writer thread that persists it.
//!
//! ## Where
//!
//! `$XDG_STATE_HOME/thegn/client-prefs.json`. A named `--profile` reroots
//! `XDG_STATE_HOME`, so every profile has its own file, exactly like its
//! workspace state. The directory is owner-only and the file is published with
//! the handle-based `fsperm` atomic write (temp file, fsync, rename), so a
//! reader never sees a torn document.
//!
//! A client of a remote server keeps one document per server instead, in
//! `$XDG_STATE_HOME/thegn/clients/<daemon_id>/`. The server names itself only
//! once its first `status` body arrives, so such a client starts from defaults,
//! holds changes in memory, and touches no file until [`bind_remote`] tells it
//! where they belong.
//!
//! ## Loop discipline
//!
//! The event loop never does I/O on this path. [`update`] mutates the
//! in-memory copy under a short mutex and, only if something changed, sends
//! one message to the writer thread. That thread owns the
//! [`WriteSchedule`](thegn_ui_core::prefs::WriteSchedule): it blocks on the
//! channel while clean (no timer, no wake source), coalesces a burst of
//! changes into one write after a short window, and writes off the loop at
//! `Background` QoS. [`flush`] is the clean-shutdown barrier.
//!
//! The one synchronous read is [`init`], before the first frame: one directory
//! open and one small file read (a few hundred bytes to a few KiB in
//! practice), the cost of which replaces rather than adds to the database
//! reads it supersedes.
//!
//! ## Failure
//!
//! An unreadable or corrupt file never stops startup: the file is moved aside
//! to `client-prefs.json.corrupt` (so a hand edit is not destroyed by the next
//! save), defaults are used, and one warning is logged. A failed write is
//! logged once and retried on the next change.

use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use thegn_ui_core::Waker;
use thegn_ui_core::prefs::palette::Usage;
use thegn_ui_core::prefs::{
    ClientPrefs, MAX_DOCUMENT_BYTES, PrefsError, PrefsStore, WriteSchedule, load_or_default,
};

/// The preferences file's name inside the state directory.
pub(crate) const FILE_NAME: &str = "client-prefs.json";

/// Where a corrupt file is moved to, for the user to inspect or restore.
const CORRUPT_NAME: &str = "client-prefs.json.corrupt";

/// Groups [`migrate_legacy`] imports. A group is imported once and then marked
/// in the document, so a slice that moves another group onto the store adds it
/// here and the existing file picks it up on the next start.
const GROUP_SIDEBAR: &str = "sidebar";
const GROUP_MONITOR: &str = "monitor";
const GROUP_KEYMAP: &str = "keymap";
const GROUP_PALETTE: &str = "palette";
const GROUP_REGISTERS: &str = "registers";
const GROUP_PANEL: &str = "panel";

// ── the file-backed store ─────────────────────────────────────────────────────

/// A [`PrefsStore`] over one file in one directory.
pub(crate) struct FileStore {
    dir: PathBuf,
}

impl FileStore {
    pub(crate) fn in_dir(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// The live location: `<state home>/thegn`.
    pub(crate) fn live() -> Self {
        Self::in_dir(thegn_core::util::xdg_state_home().join("thegn"))
    }

    pub(crate) fn path(&self) -> PathBuf {
        self.dir.join(FILE_NAME)
    }

    fn io(error: std::io::Error) -> PrefsError {
        PrefsError::Io(error.to_string())
    }

    /// Move an unreadable document aside so the next save does not destroy it.
    fn quarantine(&self) {
        let from = self.path();
        let to = self.dir.join(CORRUPT_NAME);
        if let Err(error) = thegn_core::fsperm::rename_replace(&from, &to) {
            tracing::warn!(target: "thegn::prefs", %error, path = %from.display(), "could not move the corrupt client preferences aside");
        }
    }
}

impl PrefsStore for FileStore {
    fn load(&self) -> Result<Option<ClientPrefs>, PrefsError> {
        let dir = match thegn_core::fsperm::open_private_dir(&self.dir) {
            Ok(dir) => dir,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Self::io(e)),
        };
        let file = match dir.open_regular_nofollow(FILE_NAME) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Self::io(e)),
        };
        let mut bytes = Vec::new();
        // One byte over the limit is enough to tell the parser it is too big.
        file.take(MAX_DOCUMENT_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(Self::io)?;
        ClientPrefs::from_json(&bytes).map(Some)
    }

    fn save(&self, prefs: &ClientPrefs) -> Result<(), PrefsError> {
        let json = prefs.to_json()?;
        thegn_core::fsperm::ensure_private_dir(&self.dir).map_err(Self::io)?;
        let dir = thegn_core::fsperm::open_private_dir(&self.dir).map_err(Self::io)?;
        dir.write_owner_only_atomic(FILE_NAME, json.as_bytes())
            .map(|_| ())
            .map_err(Self::io)
    }
}

// ── one-time import of the legacy rows ────────────────────────────────────────

/// Read access to the key/value rows the client used to keep in the workspace
/// state, for the one-time import in [`migrate_legacy`].
///
/// A trait so this module names no database: the single caller that does
/// (`run.rs`, which holds the startup handle) implements it, and the final
/// slice of the API-bypass migration deletes both with the import.
pub(crate) trait LegacyUiState {
    /// Every `(key, value)` row of one legacy scope.
    fn scope_rows(&self, scope: &str) -> Vec<(String, String)>;
    /// One legacy value.
    fn value(&self, scope: &str, key: &str) -> Option<String>;
    /// The `palette_usage` table as `(key, count, last_used)`.
    fn palette_usage(&self) -> Vec<(String, i64, i64)>;
    /// The `registers` table as `(name, text)`.
    fn registers(&self) -> Vec<(char, String)>;
}

/// One-time import of the presentation rows the client used to write into the
/// workspace state: the sidebar scope, the monitor scope, the first-launch
/// keymap preset, the palette usage table, the yank registers and the panel
/// scopes. Each group is imported once (and marked), after which the
/// frontend never reads or writes those rows again; they are left in place,
/// unread, and no schema changes. Returns whether anything was imported.
///
/// DELETED BY THE FINAL SLICE of add-native-client (api-bypass-inventory §8,
/// slice 20): by then every install has run it.
pub(crate) fn migrate_legacy(prefs: &mut ClientPrefs, legacy: &dyn LegacyUiState) -> bool {
    let mut imported = false;
    if !prefs.is_migrated(GROUP_SIDEBAR) {
        // Pins carry their position as `order:<n>` (legacy `"1"` pins have
        // none and sort after, by key); the rows come back in key order, so
        // replay the pins in the user's order after everything else.
        let mut pins = Vec::new();
        for (key, value) in legacy.scope_rows("sidebar") {
            if key.starts_with("pin:") {
                pins.push((key, value));
            } else {
                prefs.sidebar.set_key(&key, &value);
            }
        }
        pins.sort_by(|(left_key, left), (right_key, right)| {
            let order = |v: &str| thegn_ui_core::prefs::pin_order(v).unwrap_or(usize::MAX);
            order(left)
                .cmp(&order(right))
                .then_with(|| left_key.cmp(right_key))
        });
        for (key, value) in pins {
            prefs.sidebar.set_key(&key, &value);
        }
        prefs.mark_migrated(GROUP_SIDEBAR);
        imported = true;
    }
    if !prefs.is_migrated(GROUP_MONITOR) {
        for (key, value) in legacy.scope_rows("monitor") {
            prefs.monitor.set(&key, &value);
        }
        prefs.mark_migrated(GROUP_MONITOR);
        imported = true;
    }
    if !prefs.is_migrated(GROUP_KEYMAP) {
        if let Some(preset) = legacy.value("", "keymap_preset").filter(|p| !p.is_empty()) {
            prefs.keymap.preset = Some(preset);
        }
        prefs.mark_migrated(GROUP_KEYMAP);
        imported = true;
    }
    if !prefs.is_migrated(GROUP_PALETTE) {
        import_palette(prefs, legacy);
        prefs.mark_migrated(GROUP_PALETTE);
        imported = true;
    }
    if !prefs.is_migrated(GROUP_REGISTERS) {
        for (name, text) in legacy.registers() {
            // The volatile clipboard register never had a row; an invalid
            // name in a hand-edited table is not worth a slot.
            if thegn_core::registers::is_persistent(name) {
                prefs.registers.set(name, &text);
            }
        }
        prefs.mark_migrated(GROUP_REGISTERS);
        imported = true;
    }
    if !prefs.is_migrated(GROUP_PANEL) {
        import_panel(prefs, legacy);
        prefs.mark_migrated(GROUP_PANEL);
        imported = true;
    }
    imported
}

fn import_palette(prefs: &mut ClientPrefs, legacy: &dyn LegacyUiState) {
    for (key, count, last_used) in legacy.palette_usage() {
        prefs.palette.usage.insert(
            key,
            Usage {
                count: u32::try_from(count.max(0)).unwrap_or(u32::MAX),
                last_used,
                ..Usage::default()
            },
        );
    }
    // Apply the table's size cap (stalest entries go first).
    prefs.normalize();
}

/// The panel's four legacy scopes: `panel` (open section, width class, tab,
/// dragged columns, the pre-width boolean `expanded`), `panel.files.col` (one
/// row per collapsed Files-tree directory), `panel.help` and `panel.width`
/// (one width class per section).
fn import_panel(prefs: &mut ClientPrefs, legacy: &dyn LegacyUiState) {
    let panel = &mut prefs.panel;
    let mut expanded = false;
    for (key, value) in legacy.scope_rows("panel") {
        match key.as_str() {
            "open" => panel.open = Some(value),
            "width" => panel.width = Some(value),
            "tab" => panel.tab = Some(value),
            "cols" => panel.cols = value.parse().ok(),
            "expanded" => expanded = value == "1",
            _ => {}
        }
    }
    // Older builds stored a boolean; an explicit width class wins over it
    // whatever order the rows come back in.
    if expanded && panel.width.is_none() {
        panel.width = Some(crate::layout::PanelWidth::Half.as_key().to_string());
    }
    for (dir, _) in legacy.scope_rows("panel.files.col") {
        panel.set_files_collapsed(&dir, true);
    }
    for (key, value) in legacy.scope_rows("panel.help") {
        match key.as_str() {
            "page" => panel.help_page = Some(value),
            "scroll" => panel.help_scroll = value.parse().ok(),
            _ => {}
        }
    }
    for (section, width) in legacy.scope_rows("panel.width") {
        panel.set_section_width(&section, &width);
    }
    // Apply the length bounds the setters above do not.
    prefs.normalize();
}

// ── the process-wide copy and its writer ──────────────────────────────────────

struct Shared {
    prefs: Mutex<ClientPrefs>,
}

fn shared() -> &'static Shared {
    static SHARED: OnceLock<Shared> = OnceLock::new();
    SHARED.get_or_init(|| Shared {
        prefs: Mutex::new(ClientPrefs::default()),
    })
}

fn lock() -> MutexGuard<'static, ClientPrefs> {
    // A panic while holding the guard leaves a fully valid document (every
    // mutation is a plain field update), so a poisoned lock is still usable.
    shared()
        .prefs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The client root of the remote server this process is attached to, once the
/// server has named itself.
static REMOTE_ROOT: OnceLock<PathBuf> = OnceLock::new();

/// Set when the writer thread installed a remote client's saved document, for
/// the loop to pick up.
static RELOADED: AtomicBool = AtomicBool::new(false);

enum Msg {
    /// The in-memory copy changed.
    Dirty,
    /// The remote server named itself: load this client's document for it.
    Bind(PathBuf, Arc<dyn Waker>),
    /// Write now if dirty, then acknowledge.
    Flush(SyncSender<()>),
}

fn writer() -> &'static Sender<Msg> {
    static WRITER: OnceLock<Sender<Msg>> = OnceLock::new();
    WRITER.get_or_init(|| {
        let (tx, rx) = channel();
        // best-effort: without a writer thread the preferences simply stay in
        // memory for this session; nothing on the loop depends on the write.
        if let Err(error) = thegn_core::thread_name::try_spawn_named("thegn-prefs", move || {
            crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
            write_loop(&rx);
        }) {
            tracing::warn!(target: "thegn::prefs", %error, "could not start the client-preferences writer");
        }
        tx
    })
}

/// The store this process writes to, or `None` for a remote client that does
/// not know its server's id yet.
fn live_store() -> Option<FileStore> {
    if crate::remote_mode::active() {
        return REMOTE_ROOT.get().cloned().map(FileStore::in_dir);
    }
    Some(FileStore::live())
}

/// Load the saved document from `store` over the in-memory copy. Returns
/// whether there was one; without one the in-memory copy stands and is the
/// first thing to save.
fn adopt_saved(store: &FileStore) -> bool {
    match store.load() {
        Ok(Some(saved)) => {
            *lock() = saved;
            true
        }
        Ok(None) => false,
        Err(error) => {
            tracing::warn!(target: "thegn::prefs", %error, path = %store.path().display(), "using default client preferences");
            if matches!(error, PrefsError::Corrupt(_) | PrefsError::TooLarge(_)) {
                store.quarantine();
            }
            false
        }
    }
}

/// Persist the in-memory copy to the live location. Skipped under `cfg(test)`
/// unless the directory is scratch space, so a unit test that mutates the
/// shared copy can never write the developer's real state.
fn write_now(warned: &mut bool) {
    let Some(store) = live_store() else {
        // A remote client whose server has not named itself: binding saves
        // whatever changed meanwhile.
        return;
    };
    if cfg!(test) && !store.dir.starts_with(std::env::temp_dir()) {
        return;
    }
    let snapshot = lock().clone();
    match store.save(&snapshot) {
        Ok(()) => *warned = false,
        Err(error) if !*warned => {
            *warned = true;
            tracing::warn!(target: "thegn::prefs", %error, path = %store.path().display(), "client preferences were not saved");
        }
        Err(error) => {
            tracing::debug!(target: "thegn::prefs", %error, "client preferences were not saved");
        }
    }
}

fn write_loop(rx: &Receiver<Msg>) {
    let epoch = Instant::now();
    let now_ms = || u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX);
    let mut schedule = WriteSchedule::default();
    let mut warned = false;
    loop {
        let msg = match schedule.wait_ms(now_ms()) {
            // Clean: block until there is something to do. No timer exists.
            None => rx.recv().ok(),
            Some(wait) => match rx.recv_timeout(Duration::from_millis(wait)) {
                Ok(msg) => Some(msg),
                Err(RecvTimeoutError::Timeout) => {
                    if schedule.take_if_due(now_ms()) {
                        write_now(&mut warned);
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => None,
            },
        };
        match msg {
            Some(Msg::Dirty) => schedule.mark_dirty(now_ms()),
            Some(Msg::Bind(root, waker)) => {
                // Set here, not by the sender: a write that came due between
                // the two would replace the saved document before it is read.
                let store = FileStore::in_dir(root.clone());
                if REMOTE_ROOT.set(root).is_err() {
                    continue;
                }
                if adopt_saved(&store) {
                    RELOADED.store(true, Ordering::Release);
                    waker.wake();
                } else if *lock() != ClientPrefs::default() {
                    schedule.mark_dirty(now_ms());
                }
            }
            Some(Msg::Flush(ack)) => {
                if schedule.take_now() {
                    write_now(&mut warned);
                }
                // The caller may have timed out and gone; nothing to tell.
                if ack.send(()).is_err() {
                    tracing::debug!(target: "thegn::prefs", "flush requester is gone");
                }
            }
            None => {
                if schedule.take_now() {
                    write_now(&mut warned);
                }
                return;
            }
        }
    }
}

// ── the API the loop and handlers use ─────────────────────────────────────────

/// Load the document before the first frame and install it as the process-wide
/// copy. On a first run (or for a group not yet imported) `legacy` supplies the
/// one-time import; when anything is imported the file is written
/// synchronously, once, so the import cannot be lost to a crash.
///
/// Never fails: an unreadable or corrupt file yields defaults and one warning.
///
/// A remote client starts from defaults: its document lives under the server's
/// id, which arrives later (see [`bind_remote`]).
pub(crate) fn init(legacy: Option<&dyn LegacyUiState>) -> ClientPrefs {
    if crate::remote_mode::active() {
        return ClientPrefs::default();
    }
    init_from(&FileStore::live(), legacy)
}

fn init_from(store: &FileStore, legacy: Option<&dyn LegacyUiState>) -> ClientPrefs {
    let loaded = load_or_default(store);
    let mut prefs = loaded.prefs;
    let mut write_back = false;
    if let Some(error) = loaded.error {
        tracing::warn!(target: "thegn::prefs", %error, path = %store.path().display(), "using default client preferences");
        if matches!(error, PrefsError::Corrupt(_) | PrefsError::TooLarge(_)) {
            store.quarantine();
        }
    }
    if let Some(legacy) = legacy {
        write_back = migrate_legacy(&mut prefs, legacy);
    }
    if write_back && let Err(error) = store.save(&prefs) {
        tracing::warn!(target: "thegn::prefs", %error, "could not write the imported client preferences");
    }
    *lock() = prefs.clone();
    prefs
}

/// Keep this remote client's document in `root` from now on, and load the one
/// saved there. The first server id of a run wins, so a server that restarts
/// under a new id does not move the file mid-session. The read happens on the
/// writer thread; `waker` is pulsed when [`take_reloaded`] has something.
pub(crate) fn bind_remote(root: PathBuf, waker: Arc<dyn Waker>) {
    if REMOTE_ROOT.get().is_none() && writer().send(Msg::Bind(root, waker)).is_err() {
        tracing::debug!(target: "thegn::prefs", "client-preferences writer is gone");
    }
}

/// The document [`bind_remote`] loaded, once.
pub(crate) fn take_reloaded() -> Option<ClientPrefs> {
    RELOADED
        .swap(false, Ordering::Acquire)
        .then(|| lock().clone())
}

/// A copy of the current document.
#[cfg(test)]
pub(crate) fn snapshot() -> ClientPrefs {
    lock().clone()
}

/// Read the current document without copying it.
pub(crate) fn read<R>(f: impl FnOnce(&ClientPrefs) -> R) -> R {
    f(&lock())
}

/// Mutate the document. A no-op closure costs no write; a real change marks
/// the writer dirty. Never blocks on I/O.
pub(crate) fn update(f: impl FnOnce(&mut ClientPrefs)) {
    let changed = {
        let mut prefs = lock();
        let before = prefs.clone();
        f(&mut prefs);
        *prefs != before
    };
    if changed && writer().send(Msg::Dirty).is_err() {
        tracing::debug!(target: "thegn::prefs", "client-preferences writer is gone");
    }
}

/// Write any pending change now and wait (up to `timeout`) for it: the
/// clean-shutdown barrier. Returns whether the writer acknowledged.
pub(crate) fn flush(timeout: Duration) -> bool {
    let (ack_tx, ack_rx) = sync_channel(1);
    if writer().send(Msg::Flush(ack_tx)).is_err() {
        return false;
    }
    ack_rx.recv_timeout(timeout).is_ok()
}

/// The keymap preset the user remembered, if any.
pub(crate) fn keymap_preset() -> Option<String> {
    read(|p| p.keymap.preset.clone())
}

/// Reset the shared copy (tests only; a process runs one session).
#[cfg(test)]
pub(crate) fn reset_for_test() {
    *lock() = ClientPrefs::default();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    struct Legacy {
        rows: BTreeMap<String, Vec<(String, String)>>,
        preset: Option<String>,
        usage: Vec<(String, i64, i64)>,
        registers: Vec<(char, String)>,
    }

    impl LegacyUiState for Legacy {
        fn scope_rows(&self, scope: &str) -> Vec<(String, String)> {
            self.rows.get(scope).cloned().unwrap_or_default()
        }
        fn value(&self, scope: &str, key: &str) -> Option<String> {
            (scope.is_empty() && key == "keymap_preset")
                .then(|| self.preset.clone())
                .flatten()
        }
        fn palette_usage(&self) -> Vec<(String, i64, i64)> {
            self.usage.clone()
        }
        fn registers(&self) -> Vec<(char, String)> {
            self.registers.clone()
        }
    }

    fn rows(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    fn seeded_legacy() -> Legacy {
        Legacy {
            rows: BTreeMap::from([
                (
                    "sidebar".to_string(),
                    rows(&[
                        ("pin:app/main", "1"),
                        ("collapse:lib", "1"),
                        ("collapse:stale", "0"),
                        ("sidebar_cols", "44"),
                        ("sort_mode", "attention"),
                        ("sidebar_mode", "rail"),
                        ("other_open:app", "0"),
                    ]),
                ),
                (
                    "monitor".to_string(),
                    rows(&[("cpu.style", "line"), ("proc_desc", "0")]),
                ),
                (
                    "panel".to_string(),
                    rows(&[
                        ("open", "git"),
                        ("tab", "work"),
                        ("cols", "70"),
                        ("expanded", "1"),
                        ("unrelated", "x"),
                    ]),
                ),
                ("panel.files.col".to_string(), rows(&[("src/a", "1")])),
                (
                    "panel.help".to_string(),
                    rows(&[("page", "sidebar"), ("scroll", "12")]),
                ),
                ("panel.width".to_string(), rows(&[("git", "full")])),
            ]),
            preset: Some("vim".into()),
            usage: vec![("new-worktree".into(), 3, 100), ("quit".into(), -5, 50)],
            registers: vec![('a', "hello".into()), ('+', "clip".into())],
        }
    }

    fn scratch() -> (tempfile::TempDir, FileStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::in_dir(dir.path().join("thegn"));
        (dir, store)
    }

    #[test]
    fn legacy_pins_import_in_the_users_order_not_key_order() {
        // The database's key ordering puts alpha before zeta, while the user's
        // pin order was zeta, then alpha; an unordered legacy pin sorts last.
        let legacy = Legacy {
            rows: BTreeMap::from([(
                "sidebar".to_string(),
                rows(&[
                    ("pin:app/alpha", "order:1"),
                    ("pin:app/beta", "1"),
                    ("pin:app/zeta", "order:0"),
                    ("finished_cleared:app", "1234"),
                ]),
            )]),
            preset: None,
            usage: Vec::new(),
            registers: Vec::new(),
        };
        let mut prefs = ClientPrefs::default();
        assert!(migrate_legacy(&mut prefs, &legacy));
        assert_eq!(prefs.sidebar.pins, ["app/zeta", "app/alpha", "app/beta"]);
        assert_eq!(prefs.sidebar.finished_cleared.get("app"), Some(&1234));
    }

    #[test]
    fn a_missing_file_is_a_first_run_not_an_error() {
        let (_dir, store) = scratch();
        assert_eq!(store.load().unwrap(), None);
        // Directory present, file absent: the same answer.
        thegn_core::fsperm::ensure_private_dir(&store.dir).unwrap();
        assert_eq!(store.load().unwrap(), None);
    }

    #[test]
    fn save_then_load_round_trips_and_is_owner_only() {
        let (_dir, store) = scratch();
        let mut prefs = ClientPrefs::default();
        prefs.sidebar.set_key("pin:a", "1");
        prefs.panel.cols = Some(70);
        store.save(&prefs).unwrap();
        assert_eq!(store.load().unwrap(), Some(prefs));
        let mode = thegn_core::fsperm::mode_bits(&store.path()).unwrap();
        if let Some(mode) = mode {
            assert_eq!(mode & 0o077, 0, "the file must not be group/world readable");
        }
        // Overwriting replaces, and leaves no temporary behind.
        store.save(&ClientPrefs::default()).unwrap();
        assert_eq!(store.load().unwrap(), Some(ClientPrefs::default()));
        let names = thegn_core::fsperm::open_private_dir(&store.dir)
            .unwrap()
            .file_names()
            .unwrap();
        assert_eq!(names, [std::ffi::OsString::from(FILE_NAME)]);
    }

    #[test]
    fn a_corrupt_file_degrades_to_defaults_and_is_kept_aside() {
        let (_dir, store) = scratch();
        thegn_core::fsperm::ensure_private_dir(&store.dir).unwrap();
        let bad = store.dir.join(FILE_NAME);
        std::fs::write(&bad, b"{ this is not json").unwrap();
        thegn_core::fsperm::restrict_to_owner(&bad).unwrap();
        assert!(matches!(store.load(), Err(PrefsError::Corrupt(_))));

        let prefs = init_from(&store, None);
        assert_eq!(prefs, ClientPrefs::default());
        assert!(!bad.exists(), "the corrupt file is moved, not overwritten");
        assert_eq!(
            std::fs::read(store.dir.join(CORRUPT_NAME)).unwrap(),
            b"{ this is not json"
        );
        // The store is usable again.
        store.save(&prefs).unwrap();
        assert!(store.load().unwrap().is_some());
    }

    #[test]
    fn an_oversized_file_is_refused_without_reading_it_all() {
        let (_dir, store) = scratch();
        thegn_core::fsperm::ensure_private_dir(&store.dir).unwrap();
        let big = store.dir.join(FILE_NAME);
        std::fs::write(&big, vec![b' '; MAX_DOCUMENT_BYTES + 10]).unwrap();
        thegn_core::fsperm::restrict_to_owner(&big).unwrap();
        assert!(matches!(store.load(), Err(PrefsError::TooLarge(_))));
    }

    #[test]
    fn migration_imports_each_group_once_from_seeded_rows() {
        let mut prefs = ClientPrefs::default();
        assert!(migrate_legacy(&mut prefs, &seeded_legacy()));

        assert_eq!(prefs.sidebar.pins, ["app/main"]);
        assert!(prefs.sidebar.collapsed.contains("lib"));
        assert!(
            !prefs.sidebar.collapsed.contains("stale"),
            "tombstone swept"
        );
        assert_eq!(prefs.sidebar.cols, Some(44));
        assert_eq!(prefs.sidebar.sort.as_deref(), Some("attention"));
        assert_eq!(prefs.sidebar.mode.as_deref(), Some("rail"));
        assert_eq!(prefs.sidebar.other_open.get("app"), Some(&false));
        assert_eq!(
            prefs.monitor.entries().collect::<Vec<_>>(),
            [("cpu.style", "line"), ("proc_desc", "0")]
        );
        assert_eq!(prefs.keymap.preset.as_deref(), Some("vim"));
        for group in [
            GROUP_SIDEBAR,
            GROUP_MONITOR,
            GROUP_KEYMAP,
            GROUP_PALETTE,
            GROUP_REGISTERS,
            GROUP_PANEL,
        ] {
            assert!(prefs.is_migrated(group), "{group}");
        }

        // Second pass: nothing left to import, and the document is unchanged
        // even though the legacy rows now say something else.
        let before = prefs.clone();
        let mut changed = seeded_legacy();
        changed.preset = Some("emacs".into());
        changed
            .rows
            .insert("sidebar".into(), rows(&[("sidebar_cols", "99")]));
        assert!(!migrate_legacy(&mut prefs, &changed));
        assert_eq!(prefs, before);
    }

    #[test]
    fn migration_imports_palette_registers_and_panel() {
        let mut prefs = ClientPrefs::default();
        assert!(migrate_legacy(&mut prefs, &seeded_legacy()));

        assert_eq!(prefs.palette.usage["new-worktree"].count, 3);
        assert_eq!(prefs.palette.usage["new-worktree"].last_used, 100);
        assert_eq!(prefs.palette.usage["quit"].count, 0, "negative clamps to 0");

        assert_eq!(prefs.registers.get('a'), Some("hello"));
        assert_eq!(prefs.registers.get('+'), None, "clipboard is volatile");

        assert_eq!(prefs.panel.open.as_deref(), Some("git"));
        assert_eq!(prefs.panel.tab.as_deref(), Some("work"));
        assert_eq!(prefs.panel.cols, Some(70));
        assert_eq!(
            prefs.panel.width.as_deref(),
            Some("half"),
            "the pre-width boolean maps to the half class"
        );
        assert!(prefs.panel.files_collapsed.contains("src/a"));
        assert_eq!(prefs.panel.help_page.as_deref(), Some("sidebar"));
        assert_eq!(prefs.panel.help_scroll, Some(12));
        assert_eq!(prefs.panel.section_widths["git"], "full");
    }

    #[test]
    fn an_explicit_panel_width_beats_the_legacy_boolean() {
        let mut legacy = seeded_legacy();
        legacy.rows.insert(
            "panel".into(),
            rows(&[("expanded", "1"), ("width", "normal")]),
        );
        let mut prefs = ClientPrefs::default();
        migrate_legacy(&mut prefs, &legacy);
        assert_eq!(prefs.panel.width.as_deref(), Some("normal"));
    }

    #[test]
    fn a_file_migrated_before_these_groups_picks_them_up_alone() {
        let mut prefs = ClientPrefs::default();
        for g in [GROUP_SIDEBAR, GROUP_MONITOR, GROUP_KEYMAP] {
            prefs.mark_migrated(g);
        }
        prefs.sidebar.cols = Some(10);
        assert!(migrate_legacy(&mut prefs, &seeded_legacy()));
        assert_eq!(prefs.sidebar.cols, Some(10));
        assert_eq!(prefs.registers.get('a'), Some("hello"));
        assert!(!migrate_legacy(&mut prefs, &seeded_legacy()));
    }

    #[test]
    fn migration_with_no_legacy_rows_still_marks_the_groups() {
        let mut prefs = ClientPrefs::default();
        let empty = Legacy {
            rows: BTreeMap::new(),
            preset: None,
            usage: Vec::new(),
            registers: Vec::new(),
        };
        assert!(migrate_legacy(&mut prefs, &empty));
        assert_eq!(
            prefs.keymap.preset, None,
            "no remembered choice stays unset"
        );
        assert!(prefs.sidebar.pins.is_empty());
        assert!(!migrate_legacy(&mut prefs, &empty));
    }

    #[test]
    fn migration_ignores_an_empty_remembered_preset() {
        let mut prefs = ClientPrefs::default();
        let legacy = Legacy {
            rows: BTreeMap::new(),
            preset: Some(String::new()),
            usage: Vec::new(),
            registers: Vec::new(),
        };
        migrate_legacy(&mut prefs, &legacy);
        assert_eq!(prefs.keymap.preset, None);
    }

    #[test]
    fn a_group_added_by_a_later_slice_is_imported_into_an_existing_file() {
        // A file written before the monitor group moved (only the sidebar was
        // marked) picks the monitor rows up without redoing the sidebar.
        let mut prefs = ClientPrefs::default();
        prefs.mark_migrated(GROUP_SIDEBAR);
        prefs.mark_migrated(GROUP_KEYMAP);
        prefs.sidebar.cols = Some(10);
        assert!(migrate_legacy(&mut prefs, &seeded_legacy()));
        assert_eq!(prefs.sidebar.cols, Some(10), "sidebar was not re-imported");
        assert_eq!(prefs.monitor.entries().count(), 2);
    }

    #[test]
    fn init_migrates_writes_the_file_and_then_never_asks_again() {
        reset_for_test();
        let (_dir, store) = scratch();
        let prefs = init_from(&store, Some(&seeded_legacy()));
        assert_eq!(prefs.sidebar.cols, Some(44));
        assert_eq!(snapshot(), prefs);
        let on_disk = store.load().unwrap().expect("the import was written");
        assert_eq!(on_disk, prefs);

        // A restart: the file exists, so the (now different) legacy rows are
        // not consulted, and with no legacy handle at all nothing breaks.
        let mut changed = seeded_legacy();
        changed
            .rows
            .insert("sidebar".into(), rows(&[("sidebar_cols", "99")]));
        assert_eq!(init_from(&store, Some(&changed)).sidebar.cols, Some(44));
        assert_eq!(init_from(&store, None), prefs);
    }

    #[test]
    fn init_without_a_legacy_source_writes_nothing() {
        reset_for_test();
        let (_dir, store) = scratch();
        let prefs = init_from(&store, None);
        assert_eq!(prefs, ClientPrefs::default());
        assert_eq!(store.load().unwrap(), None, "no import, no file");
    }

    #[test]
    fn a_remote_client_neither_reads_nor_writes_before_its_server_is_known() {
        reset_for_test();
        let _state = crate::testenv::IsolatedState::new();
        let mut local = ClientPrefs::default();
        local.sidebar.set_key("sidebar_cols", "71");
        FileStore::live().save(&local).unwrap();

        let _remote = crate::remote_mode::set_for_test();
        assert_eq!(init(None), ClientPrefs::default(), "not the local file");
        assert!(live_store().is_none());
        update(|p| {
            p.sidebar.set_key("sidebar_cols", "33");
        });
        write_now(&mut false);
        assert_eq!(FileStore::live().load().unwrap(), Some(local));
        reset_for_test();
    }

    #[test]
    fn adopting_a_saved_document_replaces_the_defaults_and_nothing_else() {
        reset_for_test();
        let (_dir, store) = scratch();
        update(|p| {
            p.sidebar.set_key("sidebar_cols", "33");
        });
        assert!(!adopt_saved(&store), "nothing saved for this server yet");
        assert_eq!(read(|p| p.sidebar.cols), Some(33), "early changes stand");

        let mut saved = ClientPrefs::default();
        saved.sidebar.set_key("sidebar_cols", "48");
        store.save(&saved).unwrap();
        assert!(adopt_saved(&store));
        assert_eq!(snapshot(), saved);
        reset_for_test();
    }

    #[test]
    fn update_changes_the_shared_copy_and_a_no_op_does_not_dirty_it() {
        reset_for_test();
        update(|p| {
            p.sidebar.set_key("sidebar_cols", "55");
        });
        assert_eq!(read(|p| p.sidebar.cols), Some(55));
        // Same value again: the closure runs, nothing changed.
        update(|p| {
            p.sidebar.set_key("sidebar_cols", "55");
        });
        assert_eq!(snapshot().sidebar.cols, Some(55));
        update(|p| p.keymap.preset = Some("vim".into()));
        assert_eq!(keymap_preset().as_deref(), Some("vim"));
        reset_for_test();
        assert_eq!(keymap_preset(), None);
    }

    #[test]
    fn the_writer_persists_after_the_window_and_flush_forces_it() {
        reset_for_test();
        let state = crate::testenv::IsolatedState::new();
        let path = state.state_home().join("thegn").join(FILE_NAME);
        assert!(!path.exists());

        update(|p| {
            p.sidebar.set_key("sidebar_cols", "61");
        });
        // The flush barrier writes without waiting out the window.
        assert!(flush(Duration::from_secs(5)));
        let stored = FileStore::live().load().unwrap().unwrap();
        assert_eq!(stored.sidebar.cols, Some(61));

        // A clean flush is acknowledged and writes nothing new.
        assert!(flush(Duration::from_secs(5)));
        update(|p| {
            p.sidebar.set_key("sidebar_cols", "62");
        });
        assert!(flush(Duration::from_secs(5)));
        assert_eq!(
            FileStore::live().load().unwrap().unwrap().sidebar.cols,
            Some(62)
        );
        reset_for_test();
    }

    #[test]
    fn a_burst_of_updates_is_written_once_the_window_closes() {
        reset_for_test();
        let _state = crate::testenv::IsolatedState::new();
        for cols in 40..60 {
            update(|p| {
                p.sidebar.set_key("sidebar_cols", &cols.to_string());
            });
        }
        // No flush: the debounce window (400 ms) must close on its own.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(Some(stored)) = FileStore::live().load()
                && stored.sidebar.cols == Some(59)
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the debounced write never landed"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        reset_for_test();
    }
}
