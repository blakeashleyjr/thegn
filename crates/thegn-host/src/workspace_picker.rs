//! The Alt+W "new workspace" fuzzy picker: type-to-filter over every git repo
//! thegn can see (DB-known + recents instantly, plus an off-loop
//! `discover_repos` scan of the configured `repo_roots` streamed in as it
//! finishes), with Tab toggling a manual-entry mode for paths, clone URLs and
//! brand-new projects. Replaces the static `new_workspace_menu` list.
//!
//! Loop wiring mirrors the worktree wizard: an `Option<WorkspacePicker>` modal
//! whose `handle_key` returns a [`PickerOutcome`] the loop maps onto the
//! shared `workspace_create` flows. The discovery channel is owned here (like
//! `search_everywhere::PaletteSession`) so the loop only adds a one-line drain.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use termwiz::input::{KeyCode, Modifiers};
use termwiz::surface::Surface;
use termwiz::terminal::TerminalWaker;

use crate::chrome::S;
use crate::compositor::Rect;
use crate::layer::{Anchor, LayerSpec, open_layer};
use crate::seg::{self, Line, Seg, Tok, seg, sp};
use thegn_core::store::WorkspaceStore;

/// Maximum visible repo rows at one time (the list scrolls past this).
const MAX_ITEMS: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PickerMode {
    /// Type-to-filter over the known/discovered repo list (the default).
    Fuzzy,
    /// Free-text entry: existing path, clone URL, or a new-project leaf.
    Manual,
}

/// One selectable repo row. Fuzzy matching runs over `name` + `path` so a
/// path fragment ("code/acme") narrows just like a basename does.
#[derive(Debug, Clone)]
pub(crate) struct RepoEntry {
    pub(crate) path: String,
    pub(crate) name: String,
    haystack: String,
    identity: Option<String>,
}

#[derive(Debug)]
enum DiscoveryEvent {
    Batch {
        generation: u64,
        paths: Vec<String>,
        ids: Vec<Option<String>>,
    },
    Finished {
        generation: u64,
        report: thegn_core::repo::DiscoveryReport,
    },
}

#[derive(Debug, Clone)]
enum OfferDestination {
    Add { label: String, input: String },
    Create { label: String, input: String },
    Clone { label: String, input: String },
}

#[derive(Debug)]
struct OfferLookupEvent {
    generation: u64,
    query: String,
    destination: Option<OfferDestination>,
}

static DISCOVERY_GENERATION: AtomicU64 = AtomicU64::new(1);

/// One current scan plus one retiring scan; the owner may adjust this policy value.
const MAX_LIVE_DISCOVERY_WORKERS: usize = 2;

static LIVE_DISCOVERY_WORKERS: OnceLock<Arc<AtomicUsize>> = OnceLock::new();

fn live_discovery_workers() -> Arc<AtomicUsize> {
    LIVE_DISCOVERY_WORKERS
        .get_or_init(|| Arc::new(AtomicUsize::new(0)))
        .clone()
}

struct DiscoverySlot {
    live: Arc<AtomicUsize>,
    waker: Option<TerminalWaker>,
}

impl Drop for DiscoverySlot {
    fn drop(&mut self) {
        self.live.fetch_sub(1, Ordering::SeqCst);
        if let Some(waker) = self.waker.take()
            && let Err(error) = waker.wake()
        {
            tracing::debug!(target: "thegn::workspace_picker", %error, "discovery slot release wake failed");
        }
    }
}

fn try_acquire_slot(
    live: &Arc<AtomicUsize>,
    cap: usize,
    waker: Option<TerminalWaker>,
) -> Option<DiscoverySlot> {
    let mut current = live.load(Ordering::SeqCst);
    loop {
        if current >= cap {
            return None;
        }
        match live.compare_exchange(current, current + 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => {
                return Some(DiscoverySlot {
                    live: live.clone(),
                    waker,
                });
            }
            Err(observed) => current = observed,
        }
    }
}

/// What a key delivered to the picker meant.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PickerOutcome {
    Pending,
    Cancel,
    /// Fuzzy Enter: open this repo path as a workspace.
    OpenRepo(String),
    /// Manual Enter: raw typed input, classified by `plan_new_workspace_input`.
    Manual(String),
}

/// Registered-workspace paths and filesystem identities, plus identities for
/// seed paths. All identities are computed off the UI loop.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PickerExclusions {
    paths: HashSet<String>,
    ids: HashSet<String>,
    seed_ids: HashMap<String, String>,
}

impl From<HashSet<String>> for PickerExclusions {
    fn from(paths: HashSet<String>) -> Self {
        Self {
            paths,
            ..Self::default()
        }
    }
}

impl PickerExclusions {
    pub(crate) fn contains(&self, path: &str) -> bool {
        self.paths.contains(path)
    }

    fn excludes_identity(&self, id: &str) -> bool {
        self.ids.contains(id)
    }

    fn seed_identity(&self, path: &str) -> Option<String> {
        self.seed_ids.get(path).cloned()
    }
}

/// The picker's instant seed: most-recent first (frecency for the empty
/// query), then every other repo the DB knows, deduped in order and
/// stat-filtered to dirs that still exist — PLUS the set of already-registered
/// workspace paths. Repos already added as workspaces (they live in the
/// `workspaces` table and show in the sidebar) are excluded from the seed, and
/// the returned exclusions are carried into the picker so streamed-in discovery
/// results are filtered the same way. Plain "recent" repos that were merely
/// opened but never registered are kept.
pub(crate) fn picker_seed(db: &thegn_core::db::Db) -> (Vec<String>, PickerExclusions) {
    let workspaces = db.workspaces().unwrap_or_else(|error| {
        tracing::warn!(
            target: "thegn::workspace_picker",
            %error,
            "could not load registered workspaces for picker seed"
        );
        Vec::new()
    });
    let paths: HashSet<String> = workspaces.into_iter().map(|w| w.repo_path).collect();
    let mut exclusions = PickerExclusions {
        ids: paths
            .iter()
            .filter_map(|path| thegn_core::util::file_identity(std::path::Path::new(path)))
            .collect(),
        paths,
        ..PickerExclusions::default()
    };
    let mut out: Vec<String> = Vec::new();
    let mut seed_ids = HashSet::new();
    let mut push = |p: String| {
        let Some(id) = thegn_core::util::file_identity(std::path::Path::new(&p)) else {
            return;
        };
        if !exclusions.contains(&p)
            && !exclusions.excludes_identity(&id)
            && !out.contains(&p)
            && !seed_ids.contains(&id)
            && std::path::Path::new(&p).is_dir()
        {
            seed_ids.insert(id.clone());
            exclusions.seed_ids.insert(p.clone(), id);
            out.push(p);
        }
    };
    for p in db.recent_repos(50).unwrap_or_default() {
        push(p);
    }
    for p in db.known_repos().unwrap_or_default() {
        push(p);
    }
    (out, exclusions)
}

fn discovery_identities(paths: &[String]) -> Vec<Option<String>> {
    paths
        .iter()
        .map(|path| thegn_core::util::file_identity(std::path::Path::new(path)))
        .collect()
}

/// A tiny single-line editor: a text buffer plus a char-aware cursor. Enough
/// for the picker's query and manual-entry fields — insert/delete AT the cursor
/// and horizontal movement, so a mistyped URL can be fixed mid-string (not just
/// backspaced from the end), plus paste. `cursor` is a byte offset into `buf`,
/// always kept on a char boundary.
#[derive(Debug, Default, Clone)]
pub(crate) struct TextField {
    buf: String,
    cursor: usize,
}

impl TextField {
    fn new(s: impl Into<String>) -> Self {
        let buf = s.into();
        let cursor = buf.len();
        Self { buf, cursor }
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.buf
    }

    fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// The cursor as a byte offset (always a char boundary) — used by the
    /// renderer to split the buffer around the cursor bar.
    fn cursor(&self) -> usize {
        self.cursor
    }

    fn insert_char(&mut self, c: char) {
        self.buf.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    /// Insert pasted text at the cursor. Control characters are stripped — a
    /// pasted URL must not submit or split the single line.
    fn insert_str(&mut self, s: &str) {
        for c in s.chars().filter(|c| !c.is_control()) {
            self.insert_char(c);
        }
    }

    /// Delete the char before the cursor (Backspace). Returns whether anything
    /// was removed.
    fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let prev = self.buf[..self.cursor]
            .chars()
            .next_back()
            .expect("cursor > 0 ⇒ a preceding char");
        self.cursor -= prev.len_utf8();
        self.buf.remove(self.cursor);
        true
    }

    /// Delete the char at the cursor (Delete/^D). Returns whether anything was
    /// removed.
    fn delete(&mut self) -> bool {
        if self.cursor >= self.buf.len() {
            return false;
        }
        self.buf.remove(self.cursor);
        true
    }

    fn left(&mut self) {
        if let Some(prev) = self.buf[..self.cursor].chars().next_back() {
            self.cursor -= prev.len_utf8();
        }
    }

    fn right(&mut self) {
        if let Some(next) = self.buf[self.cursor..].chars().next() {
            self.cursor += next.len_utf8();
        }
    }

    fn home(&mut self) {
        self.cursor = 0;
    }

    fn end(&mut self) {
        self.cursor = self.buf.len();
    }
}

/// The picker's lifecycle. It no longer vanishes the instant you submit: a
/// clone keeps it on screen showing live `git clone` progress, and a bad
/// input / failed clone parks it in `Error` (visible until dismissed) instead
/// of flashing a status line behind a dismissed modal.
#[derive(Debug)]
pub(crate) enum Phase {
    /// Browsing the fuzzy list or typing in the manual field.
    Browse,
    /// A manual input is being classified on a blocking worker.
    Checking { input: String },
    /// A URL clone is running off-loop; `line` is the latest git progress line.
    Cloning { url: String, line: Option<String> },
    /// A validation or clone error — shown inline, input stays editable.
    Error(String),
}

pub(crate) struct WorkspacePicker {
    mode: PickerMode,
    /// Lifecycle phase (Browse / Cloning / Error).
    phase: Phase,
    /// Fuzzy-filter field; Tab carries its text to the manual field.
    query: TextField,
    /// Manual-entry field; Tab carries its text to the fuzzy field.
    manual: TextField,
    carry: Option<String>,
    /// Configured projects directory used to turn a fuzzy create offer into
    /// the same concrete path accepted by the manual submit flow.
    projects_dir: String,
    items: Vec<RepoEntry>,
    /// Paths in `items`, so discovery and seed merges dedup in O(1) on the event loop.
    item_paths: HashSet<String>,
    /// Filesystem identities for current items, computed by off-loop producers.
    item_ids: HashSet<String>,
    /// Already-registered workspace paths, kept out of both the seed and any
    /// discovery results streamed in later.
    excluded: PickerExclusions,
    /// Indices into `items`, best match first (seed order when query empty).
    /// Discovery appends are ranked incrementally; query edits and seed reorders
    /// fully recompute this list.
    matches: Vec<usize>,
    match_scores: Vec<u16>,
    #[cfg(test)]
    ranked_haystacks: usize,
    selected: usize,
    /// Keep an offer selection stable while a config reload recomputes its destination.
    offer_selected_refresh: bool,
    scroll_offset: usize,
    /// True while the off-loop `discover_repos` scan is in flight.
    scanning: bool,
    db_pending: bool,
    db_key: Option<String>,
    db_generation: u64,
    truncated: bool,
    generation: u64,
    cancel: Option<Arc<AtomicBool>>,
    broad_roots: Vec<thegn_core::repo::BroadRoot>,
    /// Deferred scans retain only the newest request; the UI loop never joins workers.
    deferred_discovery: Option<(thegn_core::config::Config, TerminalWaker)>,
    /// Shared process-wide live worker count, replaceable in isolated tests.
    live_workers: Arc<AtomicUsize>,
    scan_roots: Vec<String>,
    scan_depth: usize,
    result_tx: tokio::sync::mpsc::Sender<DiscoveryEvent>,
    result_rx: tokio::sync::mpsc::Receiver<DiscoveryEvent>,
    offer_lookup_tx: tokio::sync::mpsc::UnboundedSender<OfferLookupEvent>,
    offer_lookup_rx: tokio::sync::mpsc::UnboundedReceiver<OfferLookupEvent>,
    offer_lookup_generation: u64,
    offer_lookup: Option<(String, Option<OfferDestination>)>,
    offer_lookup_waker: Option<TerminalWaker>,
}

impl Drop for WorkspacePicker {
    fn drop(&mut self) {
        self.cancel_discovery();
    }
}

fn entry(path: String, identity: Option<String>) -> RepoEntry {
    let name = std::path::Path::new(&path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.clone());
    let haystack = format!("{} {}", name, path).to_lowercase();
    RepoEntry {
        path,
        name,
        haystack,
        identity,
    }
}

fn resolve_offer_destination(query: &str, projects_dir: &str) -> Option<OfferDestination> {
    if crate::workspace_create::looks_like_git_url(query) {
        return Some(OfferDestination::Clone {
            label: format!("⇣ clone {query}"),
            input: query.to_string(),
        });
    }
    let expanded = thegn_core::util::expand_tilde(query);
    let typed_path = std::path::PathBuf::from(&expanded);
    let bare_name = !expanded.starts_with('~')
        && typed_path.components().count() == 1
        && matches!(
            typed_path.components().next(),
            Some(std::path::Component::Normal(_))
        );
    let path = if bare_name {
        let root = std::path::PathBuf::from(thegn_core::util::expand_tilde(projects_dir));
        if root.as_os_str().is_empty() {
            return None;
        }
        root.join(&typed_path)
    } else if typed_path.is_absolute() {
        typed_path
    } else {
        std::env::current_dir().ok()?.join(typed_path)
    };
    if path.is_dir() {
        return Some(OfferDestination::Add {
            label: format!("+ add {}", path.display()),
            input: path.to_string_lossy().into_owned(),
        });
    }
    if !path.exists() && path.parent().is_some_and(std::path::Path::is_dir) {
        return Some(OfferDestination::Create {
            label: format!(
                "+ create new repo \"{}\" in {}",
                path.file_name()?.to_string_lossy(),
                path.parent()?.display()
            ),
            input: path.to_string_lossy().into_owned(),
        });
    }
    None
}

impl WorkspacePicker {
    pub(crate) fn new(seed: Vec<String>, excluded: impl Into<PickerExclusions>) -> Self {
        let (result_tx, result_rx) = tokio::sync::mpsc::channel(4);
        let (offer_lookup_tx, offer_lookup_rx) = tokio::sync::mpsc::unbounded_channel();
        let excluded = excluded.into();
        let items = seed
            .into_iter()
            .map(|path| {
                let identity = excluded.seed_identity(&path);
                entry(path, identity)
            })
            .collect::<Vec<_>>();
        let item_ids = items
            .iter()
            .filter_map(|item| item.identity.clone())
            .collect();
        let mut p = Self {
            mode: PickerMode::Fuzzy,
            phase: Phase::Browse,
            query: TextField::default(),
            manual: TextField::default(),
            carry: None,
            projects_dir: String::new(),
            item_paths: items.iter().map(|item| item.path.clone()).collect(),
            item_ids,
            items,
            excluded,
            matches: Vec::new(),
            match_scores: Vec::new(),
            #[cfg(test)]
            ranked_haystacks: 0,
            selected: 0,
            offer_selected_refresh: false,
            scroll_offset: 0,
            scanning: false,
            db_pending: false,
            db_key: None,
            db_generation: 0,
            truncated: false,
            generation: 0,
            cancel: None,
            broad_roots: Vec::new(),
            deferred_discovery: None,
            live_workers: live_discovery_workers(),
            scan_roots: Vec::new(),
            scan_depth: 0,
            result_tx,
            result_rx,
            offer_lookup_tx,
            offer_lookup_rx,
            offer_lookup_generation: 0,
            offer_lookup: None,
            offer_lookup_waker: None,
        };
        p.recompute();
        p
    }

    /// Open directly in manual-entry mode, optionally pre-filled — the
    /// clone-and-open palette action (paste a URL) and connect-to-root's
    /// "add this path as a workspace" offer. Tab still flips back to fuzzy.
    pub(crate) fn start_manual(&mut self, prefill: impl Into<String>) {
        self.mode = PickerMode::Manual;
        self.manual = TextField::new(prefill);
    }

    pub(crate) fn set_projects_dir(&mut self, projects_dir: impl Into<String>) {
        self.projects_dir = projects_dir.into();
    }

    pub(crate) fn set_offer_lookup_waker(&mut self, waker: TerminalWaker) {
        self.offer_lookup_waker = Some(waker);
    }

    pub(crate) fn mark_db_pending(&mut self, key: String, generation: u64) {
        self.db_key = Some(key);
        self.db_generation = generation;
        self.db_pending = true;
    }

    pub(crate) fn apply_db_result(
        &mut self,
        key: &str,
        generation: u64,
        seed: Vec<String>,
        excluded: impl Into<PickerExclusions>,
    ) -> bool {
        if !self.db_pending
            || self.db_key.as_deref() != Some(key)
            || self.db_generation != generation
        {
            return false;
        }
        self.apply_db_seed(seed, excluded);
        self.db_pending = false;
        true
    }

    pub(crate) fn clear_db_pending(&mut self, key: &str, generation: u64) {
        if self.db_key.as_deref() == Some(key) && self.db_generation == generation {
            self.db_pending = false;
        }
    }

    pub(crate) fn apply_db_seed(
        &mut self,
        seed: Vec<String>,
        excluded: impl Into<PickerExclusions>,
    ) {
        let selected_path = self.selected_path().map(str::to_string);
        let selected_offer = self.selected >= self.matches.len() && self.create_offer().is_some();
        let excluded = excluded.into();
        let mut items = seed
            .into_iter()
            .map(|path| {
                let identity = excluded.seed_identity(&path);
                entry(path, identity)
            })
            .collect::<Vec<_>>();
        let mut paths: HashSet<String> = items.iter().map(|item| item.path.clone()).collect();
        let mut ids: HashSet<String> = items
            .iter()
            .filter_map(|item| item.identity.clone())
            .collect();
        for existing in &self.items {
            if !excluded.contains(&existing.path)
                && !existing
                    .identity
                    .as_ref()
                    .is_some_and(|id| excluded.excludes_identity(id) || ids.contains(id))
                && paths.insert(existing.path.clone())
            {
                if let Some(id) = &existing.identity {
                    ids.insert(id.clone());
                }
                items.push(existing.clone());
            }
        }
        self.items = items;
        self.item_paths = paths;
        self.item_ids = ids;
        self.excluded = excluded;
        self.recompute();
        self.restore_selection(selected_path.as_deref(), selected_offer);
    }

    /// Enter the clone-in-flight phase (the manual `Clone` submit): the picker
    /// stays on screen showing progress instead of being dropped.
    pub(crate) fn begin_clone(&mut self, url: impl Into<String>) {
        self.phase = Phase::Cloning {
            url: url.into(),
            line: None,
        };
    }

    /// Keep the picker open while a typed path is classified off-loop.
    pub(crate) fn begin_check(&mut self, input: impl Into<String>) {
        let input = input.into();
        self.mode = PickerMode::Manual;
        self.manual = TextField::new(input.clone());
        self.phase = Phase::Checking {
            input,
        };
    }

    pub(crate) fn checking_input(&self) -> Option<&str> {
        match &self.phase {
            Phase::Checking { input } => Some(input),
            _ => None,
        }
    }

    /// Feed the latest `git clone --progress` line into the cloning panel.
    pub(crate) fn set_clone_progress(&mut self, line: impl Into<String>) {
        if let Phase::Cloning { line: slot, .. } = &mut self.phase {
            *slot = Some(line.into());
        }
    }

    /// The URL currently being cloned, if any — the loop's clone-drain arm uses
    /// this to ignore a result the user has since cancelled or moved past.
    pub(crate) fn cloning_url(&self) -> Option<&str> {
        match &self.phase {
            Phase::Cloning { url, .. } => Some(url.as_str()),
            _ => None,
        }
    }

    /// Park the picker in a visible, editable error state (bad input / failed
    /// clone). Forces manual mode so the offending input is on screen to fix.
    pub(crate) fn set_error(&mut self, msg: impl Into<String>) {
        self.mode = PickerMode::Manual;
        self.phase = Phase::Error(msg.into());
    }

    /// Kick the (potentially slow — it walks every `repo_roots` tree) repo
    /// scan on `spawn_blocking`; at most two workers stay live, and a newer
    /// request waits for a slot without blocking or joining on the UI loop.
    ///
    /// [`drain_discovery`]: WorkspacePicker::drain_discovery
    pub(crate) fn spawn_discovery(
        &mut self,
        cfg: thegn_core::config::Config,
        waker: TerminalWaker,
    ) {
        self.cancel_discovery();
        let generation = DISCOVERY_GENERATION.fetch_add(1, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        self.result_tx = tx;
        self.result_rx = rx;
        self.generation = generation;
        self.cancel = Some(cancel.clone());
        self.scan_roots.clone_from(&cfg.repo_roots);
        self.scan_depth = cfg.repo_scan_depth;
        // Config::post_process_inner expands leading `~` before this runtime
        // call, so the pure detector sees the roots that discovery will walk.
        self.broad_roots =
            thegn_core::repo::broad_roots(&cfg.repo_roots, Some(&thegn_core::util::home()));
        self.truncated = false;
        self.scanning = true;
        if let Some(slot) = try_acquire_slot(
            &self.live_workers,
            MAX_LIVE_DISCOVERY_WORKERS,
            Some(waker.clone()),
        ) {
            self.deferred_discovery = None;
            self.start_scan(cfg, waker, slot, cancel);
        } else {
            self.deferred_discovery = Some((cfg, waker));
        }
    }

    fn start_scan(
        &mut self,
        cfg: thegn_core::config::Config,
        waker: TerminalWaker,
        slot: DiscoverySlot,
        cancel: Arc<AtomicBool>,
    ) {
        let generation = self.generation;
        let tx = self.result_tx.clone();
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let report = thegn_core::repo::discover_repos_bounded(
                &cfg,
                thegn_core::repo::DiscoveryBudget::default(),
                &cancel,
                |paths| {
                    let ids = discovery_identities(&paths);
                    if tx
                        .blocking_send(DiscoveryEvent::Batch {
                            generation,
                            paths,
                            ids,
                        })
                        .is_err()
                    {
                        return false;
                    }
                    let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
                    true
                },
            );
            let _ = tx.blocking_send(DiscoveryEvent::Finished { generation, report });
            let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        });
    }

    fn cancel_discovery(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.deferred_discovery = None;
        self.scanning = false;
    }

    pub(crate) fn config_reloaded(
        &mut self,
        cfg: thegn_core::config::Config,
        waker: TerminalWaker,
    ) {
        // The create offer resolves bare names under `projects_dir`; a live
        // reload of `workspaces_dir` must retarget it, or the offer keeps
        // creating repos in the old directory until the picker is reopened.
        if cfg.workspaces_dir != self.projects_dir {
            self.offer_selected_refresh = self.selected == self.matches.len()
                && self.create_offer().is_some();
            self.projects_dir.clone_from(&cfg.workspaces_dir);
            self.request_offer_lookup();
            self.clamp_selection_and_scroll();
        }
        if self.discovery_config_changed(&cfg) {
            self.spawn_discovery(cfg, waker);
        }
    }

    fn discovery_config_changed(&self, cfg: &thegn_core::config::Config) -> bool {
        cfg.repo_roots != self.scan_roots || cfg.repo_scan_depth != self.scan_depth
    }

    /// Start a deferred scan when a slot is free and merge finished results.
    /// Returns whether anything changed (→ the caller marks the frame dirty).
    pub(crate) fn drain_discovery(&mut self) -> bool {
        let selected_path = self.selected_path().map(str::to_string);
        let selected_offer = self.selected >= self.matches.len() && self.create_offer().is_some();
        let deferred_waker = self
            .deferred_discovery
            .as_ref()
            .map(|(_, waker)| waker.clone());
        let started = if let Some(waker) = deferred_waker
            && let Some(cancel) = self.cancel.clone()
            && let Some(slot) =
                try_acquire_slot(&self.live_workers, MAX_LIVE_DISCOVERY_WORKERS, Some(waker))
            && let Some((cfg, waker)) = self.deferred_discovery.take()
        {
            self.start_scan(cfg, waker, slot, cancel);
            true
        } else {
            false
        };
        let mut changed = false;
        let old_len = self.items.len();
        while let Ok(event) = self.result_rx.try_recv() {
            match event {
                DiscoveryEvent::Batch {
                    generation,
                    paths,
                    ids,
                } if generation == self.generation => {
                    changed = true;
                    for (index, p) in paths.into_iter().enumerate() {
                        let id = ids.get(index).cloned().flatten();
                        if !self.excluded.contains(&p)
                            && !id.as_ref().is_some_and(|id| {
                                self.excluded.excludes_identity(id) || self.item_ids.contains(id)
                            })
                            && self.item_paths.insert(p.clone())
                        {
                            if let Some(id) = &id {
                                self.item_ids.insert(id.clone());
                            }
                            self.items.push(entry(p, id));
                        }
                    }
                }
                DiscoveryEvent::Finished { generation, report }
                    if generation == self.generation =>
                {
                    self.scanning = false;
                    self.truncated = report.truncated || report.traversal_errors > 0;
                    changed = true;
                }
                _ => {}
            }
        }
        if self.items.len() > old_len {
            self.rank_appended(old_len);
            self.restore_selection(selected_path.as_deref(), selected_offer);
        }
        changed || started
    }

    #[cfg(test)]
    pub(crate) fn mode(&self) -> PickerMode {
        self.mode
    }

    #[cfg(test)]
    pub(crate) fn matches(&self) -> Vec<&RepoEntry> {
        self.matches
            .iter()
            .filter_map(|&i| self.items.get(i))
            .collect()
    }

    fn selected_path(&self) -> Option<&str> {
        self.matches
            .get(self.selected)
            .and_then(|&i| self.items.get(i))
            .map(|e| e.path.as_str())
    }

    /// The virtual last row that lets the current fuzzy query enter the
    /// existing manual classification/confirmation flow.
    fn create_offer(&self) -> Option<(String, String)> {
        let query = self.query.as_str().trim();
        if query.is_empty() || self.has_exact_match(query) {
            return None;
        }
        let (cached_query, destination) = self.offer_lookup.as_ref()?;
        if cached_query != query {
            return None;
        }
        destination.as_ref().map(|destination| match destination {
            OfferDestination::Add { label, input }
            | OfferDestination::Create { label, input }
            | OfferDestination::Clone { label, input } => (label.clone(), input.clone()),
        })
    }

    fn request_offer_lookup(&mut self) {
        self.offer_lookup = None;
        self.offer_lookup_generation = self.offer_lookup_generation.wrapping_add(1);
        let query = self.query.as_str().trim().to_string();
        if query.is_empty() {
            return;
        }
        let Some(waker) = self.offer_lookup_waker.clone() else {
            return;
        };
        let generation = self.offer_lookup_generation;
        let projects_dir = self.projects_dir.clone();
        let tx = self.offer_lookup_tx.clone();
        tokio::task::spawn_blocking(move || {
            let destination = resolve_offer_destination(&query, &projects_dir);
            if tx
                .send(OfferLookupEvent {
                    generation,
                    query,
                    destination,
                })
                .is_ok()
                && let Err(error) = waker.wake()
            {
                tracing::debug!(target: "thegn::workspace_picker", %error, "offer lookup wake failed");
            }
        });
    }

    pub(crate) fn drain_offer_lookup(&mut self) -> bool {
        let mut changed = false;
        while let Ok(event) = self.offer_lookup_rx.try_recv() {
            if event.generation == self.offer_lookup_generation
                && event.query == self.query.as_str().trim()
            {
                self.offer_lookup = Some((event.query, event.destination));
                if self.offer_selected_refresh && self.create_offer().is_some() {
                    self.selected = self.matches.len();
                }
                self.offer_selected_refresh = false;
                self.clamp_selection_and_scroll();
                changed = true;
            }
        }
        changed
    }

    fn restore_selection(&mut self, selected_path: Option<&str>, selected_offer: bool) {
        if selected_offer && self.create_offer().is_some() {
            self.selected = self.matches.len();
        } else if selected_offer {
            let query = self.query.as_str().trim();
            if let Some(index) = self.matches.iter().position(|&i| {
                self.items
                    .get(i)
                    .is_some_and(|entry| entry.name == query || entry.path == query)
            }) {
                self.selected = index;
            }
        } else if let Some(path) = selected_path
            && let Some(index) = self
                .matches
                .iter()
                .position(|&i| self.items.get(i).is_some_and(|entry| entry.path == path))
        {
            self.selected = index;
        }
        self.clamp_selection_and_scroll();
    }

    #[cfg(test)]
    fn apply_offer_lookup_for_test(
        &mut self,
        query: String,
        destination: Option<OfferDestination>,
    ) {
        self.offer_lookup = Some((query, destination));
    }

    fn has_exact_match(&self, query: &str) -> bool {
        self.matches.iter().any(|&index| {
            self.items
                .get(index)
                .is_some_and(|item| item.name == query || item.path == query)
        })
    }

    fn selectable_count(&self) -> usize {
        self.matches.len() + usize::from(self.create_offer().is_some())
    }

    fn recompute(&mut self) {
        if self.query.as_str().trim().is_empty() {
            self.matches.clear();
            self.matches.extend(0..self.items.len());
            self.match_scores.clear();
            self.match_scores.resize(self.items.len(), 0);
        } else {
            // Fuzzy over "name path" so a path fragment narrows like a basename.
            let refs: Vec<&str> = self.items.iter().map(|it| it.haystack.as_str()).collect();
            #[cfg(test)]
            {
                self.ranked_haystacks += refs.len();
            }
            let ranked = crate::fff_backend::fuzzy_rank(self.query.as_str(), &refs);
            self.matches.clear();
            self.match_scores.clear();
            self.matches.extend(ranked.iter().map(|(i, _)| *i));
            self.match_scores
                .extend(ranked.into_iter().map(|(_, score)| score));
        }
        self.clamp_selection_and_scroll();
    }

    fn rank_appended(&mut self, old_len: usize) {
        if self.query.as_str().trim().is_empty() {
            self.matches.extend(old_len..self.items.len());
            self.match_scores
                .resize(self.match_scores.len() + self.items.len() - old_len, 0);
        } else {
            let refs: Vec<&str> = self.items[old_len..]
                .iter()
                .map(|it| it.haystack.as_str())
                .collect();
            #[cfg(test)]
            {
                self.ranked_haystacks += refs.len();
            }
            let appended = crate::fff_backend::fuzzy_rank(self.query.as_str(), &refs)
                .into_iter()
                .map(|(index, score)| (old_len + index, score));
            let ranked_appended: Vec<(usize, u16)> = appended.collect();
            if ranked_appended.is_empty() {
                self.clamp_selection_and_scroll();
                return;
            }
            let mut merged_matches = Vec::with_capacity(self.matches.len() + ranked_appended.len());
            let mut merged_scores =
                Vec::with_capacity(self.match_scores.len() + ranked_appended.len());
            let (mut existing, mut added) = (0, 0);
            while existing < self.matches.len() && added < ranked_appended.len() {
                // New item indices are greater, so existing items win score ties.
                if self.match_scores[existing] >= ranked_appended[added].1 {
                    merged_matches.push(self.matches[existing]);
                    merged_scores.push(self.match_scores[existing]);
                    existing += 1;
                } else {
                    merged_matches.push(ranked_appended[added].0);
                    merged_scores.push(ranked_appended[added].1);
                    added += 1;
                }
            }
            merged_matches.extend_from_slice(&self.matches[existing..]);
            merged_scores.extend_from_slice(&self.match_scores[existing..]);
            merged_matches.extend(ranked_appended[added..].iter().map(|(index, _)| *index));
            merged_scores.extend(ranked_appended[added..].iter().map(|(_, score)| *score));
            self.matches = merged_matches;
            self.match_scores = merged_scores;
        }
        self.clamp_selection_and_scroll();
    }

    fn clamp_selection_and_scroll(&mut self) {
        if self.offer_selected_refresh {
            self.selected = self.matches.len();
            self.clamp_scroll();
            return;
        }
        let count = self.selectable_count();
        if self.selected >= count {
            self.selected = count.saturating_sub(1);
        }
        self.clamp_scroll();
    }

    fn move_down(&mut self) {
        let count = self.selectable_count();
        if count > 0 {
            self.selected = (self.selected + 1).min(count - 1);
            self.clamp_scroll();
        }
    }

    fn move_up(&mut self) {
        self.selected = self.selected.saturating_sub(1);
        self.clamp_scroll();
    }

    fn clamp_scroll(&mut self) {
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if self.selected >= self.scroll_offset + MAX_ITEMS {
            self.scroll_offset = self.selected + 1 - MAX_ITEMS;
        }
    }

    /// The text field the current mode is editing.
    fn field_mut(&mut self) -> &mut TextField {
        match self.mode {
            PickerMode::Fuzzy => &mut self.query,
            PickerMode::Manual => &mut self.manual,
        }
    }

    /// Re-filter after a query edit (fuzzy mode) — resets the cursor row.
    fn on_query_edit(&mut self) {
        self.offer_selected_refresh = false;
        self.selected = 0;
        self.scroll_offset = 0;
        self.request_offer_lookup();
        self.recompute();
    }

    /// Insert bracketed-paste text into the active field. Cloning ignores
    /// paste; any other phase clears a stale error and edits.
    pub(crate) fn handle_paste(&mut self, text: &str) {
        if matches!(self.phase, Phase::Cloning { .. } | Phase::Checking { .. }) {
            return;
        }
        self.phase = Phase::Browse;
        match self.mode {
            PickerMode::Manual => self.manual.insert_str(text),
            PickerMode::Fuzzy => {
                self.query.insert_str(text);
                self.on_query_edit();
            }
        }
    }

    pub(crate) fn handle_key(&mut self, key: &KeyCode, mods: Modifiers) -> PickerOutcome {
        // While a clone is in flight the only meaningful key is cancel.
        if matches!(self.phase, Phase::Cloning { .. } | Phase::Checking { .. }) {
            let cancel = crate::input::is_escape_key(key)
                || (mods.contains(Modifiers::CTRL)
                    && matches!(key, KeyCode::Char('c' | 'C' | 'g' | 'G')));
            return if cancel {
                PickerOutcome::Cancel
            } else {
                PickerOutcome::Pending
            };
        }
        if mods.contains(Modifiers::CTRL) {
            match key {
                KeyCode::Char('c' | 'C' | 'g' | 'G') => return PickerOutcome::Cancel,
                KeyCode::Char('j' | 'J' | 'n' | 'N') if self.mode == PickerMode::Fuzzy => {
                    self.move_down();
                }
                KeyCode::Char('k' | 'K' | 'p' | 'P') if self.mode == PickerMode::Fuzzy => {
                    self.move_up();
                }
                // readline home/end within the active field
                KeyCode::Char('a' | 'A') => self.field_mut().home(),
                KeyCode::Char('e' | 'E') => self.field_mut().end(),
                _ => {}
            }
            return PickerOutcome::Pending;
        }
        if mods.contains(Modifiers::ALT) || mods.contains(Modifiers::SUPER) {
            return PickerOutcome::Pending;
        }
        if crate::input::is_escape_key(key) {
            return PickerOutcome::Cancel;
        }
        // Any interaction clears a stale inline error.
        self.phase = Phase::Browse;
        // Tab carries the active text into the other field. The field being
        // switched from wins when both contain different text. An empty source
        // is meaningful when the destination still has the last carried text.
        if matches!(key, KeyCode::Tab) {
            match self.mode {
                PickerMode::Fuzzy => {
                    let query = self.query.as_str().to_string();
                    if !query.is_empty()
                        || self.manual.is_empty()
                        || self.carry.as_deref() == Some(self.manual.as_str())
                    {
                        self.manual = TextField::new(query);
                    }
                    self.carry = Some(self.manual.as_str().to_string());
                    self.mode = PickerMode::Manual;
                }
                PickerMode::Manual => {
                    let manual = self.manual.as_str().to_string();
                    if !manual.is_empty()
                        || self.query.is_empty()
                        || self.carry.as_deref() == Some(self.query.as_str())
                    {
                        self.query = TextField::new(manual);
                    }
                    self.carry = Some(self.query.as_str().to_string());
                    self.mode = PickerMode::Fuzzy;
                    self.selected = 0;
                    self.scroll_offset = 0;
                    self.request_offer_lookup();
                    self.recompute();
                }
            }
            return PickerOutcome::Pending;
        }
        match self.mode {
            PickerMode::Fuzzy => match key {
                KeyCode::Enter => {
                    if self.offer_selected_refresh {
                        return PickerOutcome::Pending;
                    }
                    if self.selected < self.matches.len() {
                        self.selected_path()
                            .map(|p| PickerOutcome::OpenRepo(p.to_string()))
                            .unwrap_or(PickerOutcome::Pending)
                    } else {
                        self.create_offer()
                            .map_or(PickerOutcome::Pending, |(_, input)| {
                                self.manual = TextField::new(self.query.as_str().to_string());
                                PickerOutcome::Manual(input)
                            })
                    }
                }
                KeyCode::UpArrow => {
                    self.move_up();
                    PickerOutcome::Pending
                }
                KeyCode::DownArrow => {
                    self.move_down();
                    PickerOutcome::Pending
                }
                KeyCode::LeftArrow => {
                    self.query.left();
                    PickerOutcome::Pending
                }
                KeyCode::RightArrow => {
                    self.query.right();
                    PickerOutcome::Pending
                }
                KeyCode::Home => {
                    self.query.home();
                    PickerOutcome::Pending
                }
                KeyCode::End => {
                    self.query.end();
                    PickerOutcome::Pending
                }
                KeyCode::Backspace => {
                    if self.query.backspace() {
                        self.on_query_edit();
                    }
                    PickerOutcome::Pending
                }
                KeyCode::Delete => {
                    if self.query.delete() {
                        self.on_query_edit();
                    }
                    PickerOutcome::Pending
                }
                KeyCode::Char(c) => {
                    self.query.insert_char(*c);
                    self.on_query_edit();
                    PickerOutcome::Pending
                }
                _ => PickerOutcome::Pending,
            },
            PickerMode::Manual => match key {
                KeyCode::Enter => {
                    let v = self.manual.as_str().trim().to_string();
                    if v.is_empty() {
                        PickerOutcome::Pending
                    } else {
                        PickerOutcome::Manual(v)
                    }
                }
                KeyCode::LeftArrow => {
                    self.manual.left();
                    PickerOutcome::Pending
                }
                KeyCode::RightArrow => {
                    self.manual.right();
                    PickerOutcome::Pending
                }
                KeyCode::Home => {
                    self.manual.home();
                    PickerOutcome::Pending
                }
                KeyCode::End => {
                    self.manual.end();
                    PickerOutcome::Pending
                }
                KeyCode::Backspace => {
                    self.manual.backspace();
                    PickerOutcome::Pending
                }
                KeyCode::Delete => {
                    self.manual.delete();
                    PickerOutcome::Pending
                }
                KeyCode::Char(c) => {
                    self.manual.insert_char(*c);
                    PickerOutcome::Pending
                }
                _ => PickerOutcome::Pending,
            },
        }
    }

    /// Draw as the same boxed layer the palette/menus use: prompt row, rule,
    /// repo rows (name + dim path), rule, footer hints. Manual mode is a
    /// single input row with its own footer.
    pub(crate) fn render(&self, surface: &mut Surface, screen: Rect) {
        if let Phase::Cloning { url, line } = &self.phase {
            self.render_cloning(surface, screen, url, line.as_deref());
            return;
        }
        if matches!(self.phase, Phase::Checking { .. }) {
            self.render_manual(surface, screen, None);
            return;
        }
        let err = match &self.phase {
            Phase::Error(m) => Some(m.as_str()),
            _ => None,
        };
        match self.mode {
            PickerMode::Manual => self.render_manual(surface, screen, err),
            PickerMode::Fuzzy => self.render_fuzzy(surface, screen),
        }
    }

    /// The single-row manual entry (cursor-aware), with an optional inline
    /// error line above the footer.
    fn render_manual(&self, surface: &mut Surface, screen: Rect, err: Option<&str>) {
        const COLS: usize = 72;
        let panel = Tok::Slot(S::Panel);
        let rule = Line::Fill {
            ch: '╌',
            fg: Tok::Slot(S::Ghost3),
        };
        let rows = if err.is_some() { 4 } else { 3 }; // input (+err) + rule + footer
        let spec = LayerSpec {
            title: "new project".into(),
            badge: Some(" tab: fuzzy ".into()),
            cols: COLS,
            rows,
            anchor: Anchor::TopThird,
            ..LayerSpec::default()
        };
        let Some(inner) = open_layer(surface, screen, &spec) else {
            return;
        };
        let mut prompt = input_segs(&self.manual, "path, URL, or new dir…");
        if self.db_pending {
            prompt.push(seg(
                Tok::Slot(S::Ghost2),
                format!("  {}", crate::caps::active_glyphs().ellipsis),
            ));
        }
        seg::draw_line(
            surface,
            inner.x,
            inner.y,
            inner.cols,
            &Line::segs(prompt),
            panel,
        );
        let mut y = inner.y + 1;
        if let Some(msg) = err {
            let line = Line::segs(vec![
                seg(danger(), "✗ ").bold(),
                seg(danger(), msg.to_string()),
            ]);
            seg::draw_line(surface, inner.x, y, inner.cols, &line, panel);
            y += 1;
        }
        if y < inner.y + inner.rows.saturating_sub(1) {
            seg::draw_line(surface, inner.x, y, inner.cols, &rule, panel);
            let footer = Line::segs(vec![
                seg(Tok::Slot(S::Ghost2), "↵"),
                seg(Tok::Slot(S::Ghost), " open   "),
                seg(Tok::Slot(S::Ghost2), "tab"),
                seg(Tok::Slot(S::Ghost), " fuzzy   "),
                seg(
                    Tok::Slot(S::Ghost3),
                    "repo · dir · URL · new dir (parent must exist)",
                ),
            ]);
            seg::draw_line(surface, inner.x, y + 1, inner.cols, &footer, panel);
        }
    }

    /// The cloning progress panel: the URL, the latest `git clone --progress`
    /// line, and a percentage bar derived from it.
    fn render_cloning(&self, surface: &mut Surface, screen: Rect, url: &str, line: Option<&str>) {
        const COLS: usize = 72;
        let panel = Tok::Slot(S::Panel);
        let rule = Line::Fill {
            ch: '╌',
            fg: Tok::Slot(S::Ghost3),
        };
        let spec = LayerSpec {
            title: "new project".into(),
            badge: Some(" cloning ".into()),
            cols: COLS,
            rows: 4, // title + rule + progress + footer
            anchor: Anchor::TopThird,
            ..LayerSpec::default()
        };
        let Some(inner) = open_layer(surface, screen, &spec) else {
            return;
        };
        // The "working" glyph comes from the shared loading vocabulary — the
        // same animated spinner frames the center-pane splash draws for an
        // active step (repaints arrive with each clone-progress line), so the
        // modal and the splash can never drift apart or fall out of ASCII sync.
        let (spin, _) = crate::loading::plan::visual_glyph_live(
            crate::chrome::StepState::Active,
            termwiz::color::ColorAttribute::Default,
            true,
        );
        let title = Line::segs(vec![
            seg(Tok::Slot(S::Accent), format!("{spin} ")).bold(),
            seg(Tok::Slot(S::Text), "Cloning "),
            seg(Tok::Slot(S::Dim), url.to_string()),
            seg(Tok::Slot(S::Ghost3), "…"),
        ]);
        seg::draw_line(surface, inner.x, inner.y, inner.cols, &title, panel);
        if inner.rows < 4 {
            return;
        }
        seg::draw_line(surface, inner.x, inner.y + 1, inner.cols, &rule, panel);
        let pct = line.and_then(parse_percent);
        let status = line.unwrap_or("starting…").to_string();
        let progress = Line::split(vec![seg(Tok::Slot(S::Ghost), status)], bar_segs(pct));
        seg::draw_line(surface, inner.x, inner.y + 2, inner.cols, &progress, panel);
        let footer = Line::segs(vec![
            seg(Tok::Slot(S::Ghost2), "esc"),
            seg(Tok::Slot(S::Ghost), " cancel"),
        ]);
        seg::draw_line(surface, inner.x, inner.y + 3, inner.cols, &footer, panel);
    }

    fn render_fuzzy(&self, surface: &mut Surface, screen: Rect) {
        const COLS: usize = 72;
        let panel = Tok::Slot(S::Panel);
        let rule = Line::Fill {
            ch: '╌',
            fg: Tok::Slot(S::Ghost3),
        };
        {
            let offer = self.create_offer();
            let total_rows = self.matches.len() + usize::from(offer.is_some());
            let shown = total_rows.min(MAX_ITEMS);
            let broad_root = self.broad_roots.first();
            let warning_rows = usize::from(broad_root.is_some());
            let spec = LayerSpec {
                title: "new project".into(),
                badge: Some(" tab: manual ".into()),
                cols: COLS,
                rows: shown + 4 + warning_rows, // prompt + rule + warning? + items + rule + footer
                anchor: Anchor::TopThird,
                ..LayerSpec::default()
            };
            let Some(inner) = open_layer(surface, screen, &spec) else {
                return;
            };

            let mut prompt = input_segs(&self.query, "type to filter repos…");
            if self.db_pending {
                prompt.push(seg(
                    Tok::Slot(S::Ghost2),
                    format!("  {}", crate::caps::active_glyphs().ellipsis),
                ));
            }
            seg::draw_line(
                surface,
                inner.x,
                inner.y,
                inner.cols,
                &Line::segs(prompt),
                panel,
            );
            if inner.rows < 2 {
                return;
            }
            seg::draw_line(surface, inner.x, inner.y + 1, inner.cols, &rule, panel);

            if let Some(root) = broad_root {
                let warning = format!(
                    "broad root: {} (scan limited to {} repos)",
                    root.path,
                    thegn_core::repo::DiscoveryBudget::default().max_repositories
                );
                seg::draw_line(
                    surface,
                    inner.x,
                    inner.y + 2,
                    inner.cols,
                    &Line::segs(vec![seg(Tok::Slot(S::ActivityWaiting), warning)]),
                    panel,
                );
            }

            let rows_avail = inner.rows.saturating_sub(4 + warning_rows);
            let visible_start = self
                .selected
                .saturating_add(1)
                .saturating_sub(rows_avail)
                .min(total_rows.saturating_sub(rows_avail));
            for row in 0..rows_avail {
                let match_idx = visible_start + row;
                let selected = match_idx == self.selected;
                let pad = if selected { Tok::SelAccent } else { panel };
                let line = if match_idx < self.matches.len() {
                    let Some(&item_idx) = self.matches.get(match_idx) else {
                        break;
                    };
                    let Some(item) = self.items.get(item_idx) else {
                        continue;
                    };
                    let name = if selected {
                        seg(Tok::Slot(S::Text), item.name.clone()).bold()
                    } else {
                        seg(Tok::Slot(S::Dim), item.name.clone())
                    };
                    Line::split(
                        vec![sp(1), name],
                        vec![seg(Tok::Slot(S::Ghost3), item.path.clone()), sp(1)],
                    )
                } else {
                    let Some((label, _)) = offer.as_ref() else {
                        break;
                    };
                    Line::segs(vec![
                        sp(1),
                        seg(
                            if selected {
                                Tok::Slot(S::Text)
                            } else {
                                Tok::Slot(S::Accent)
                            },
                            label.clone(),
                        )
                        .bold(),
                    ])
                };
                seg::draw_line(
                    surface,
                    inner.x,
                    inner.y + 2 + warning_rows + row,
                    inner.cols,
                    &line,
                    pad,
                );
            }

            if inner.rows >= 4 {
                let fy = inner.y + inner.rows - 2;
                seg::draw_line(surface, inner.x, fy, inner.cols, &rule, panel);
                let count_str = if self.truncated {
                    format!("{} repos · partial", self.matches.len())
                } else if self.scanning {
                    format!("{} repos · scanning", self.matches.len())
                } else {
                    format!("{} repos", self.matches.len())
                };
                let hints = if offer.is_some() && self.selected >= self.matches.len() {
                    let action = offer.as_ref().map_or("submit", |(label, _)| {
                        if label.starts_with("⇣ clone ") {
                            "clone"
                        } else if label.starts_with("+ add ") {
                            "add"
                        } else {
                            "create"
                        }
                    });
                    vec![
                        seg(Tok::Slot(S::Ghost2), "↑↓ move   ↵ "),
                        seg(Tok::Slot(S::Ghost3), format!("{action}   ")),
                        seg(Tok::Slot(S::Ghost2), "tab"),
                        seg(Tok::Slot(S::Ghost), " manual   "),
                        seg(Tok::Slot(S::Ghost2), "esc"),
                        seg(Tok::Slot(S::Ghost), " dismiss"),
                    ]
                } else if !self.matches.is_empty() {
                    vec![
                        seg(Tok::Slot(S::Ghost2), "↑↓ move   ↵ open   "),
                        seg(Tok::Slot(S::Ghost2), "tab"),
                        seg(Tok::Slot(S::Ghost), " manual   "),
                        seg(Tok::Slot(S::Ghost2), "esc"),
                        seg(Tok::Slot(S::Ghost), " dismiss"),
                    ]
                } else {
                    vec![
                        seg(Tok::Slot(S::Ghost2), "tab"),
                        seg(Tok::Slot(S::Ghost), " manual   "),
                        seg(Tok::Slot(S::Ghost2), "esc"),
                        seg(Tok::Slot(S::Ghost), " dismiss"),
                    ]
                };
                let footer = Line::split(hints, vec![seg(Tok::Slot(S::Ghost3), count_str)]);
                seg::draw_line(surface, inner.x, fy + 1, inner.cols, &footer, panel);
            }
        }
    }
}

/// theme::RED as a seg color — the S palette has no dedicated danger slot yet.
fn danger() -> Tok {
    let mut it = thegn_core::theme::RED
        .split(';')
        .filter_map(|s| s.trim().parse::<u8>().ok());
    match (it.next(), it.next(), it.next()) {
        (Some(r), Some(g), Some(b)) => Tok::Rgb(r, g, b),
        _ => Tok::Slot(S::Text),
    }
}

/// The `❯ ` prompt for a text field, splitting the buffer around a cursor bar
/// so mid-string edits are visible (not just an end-of-line caret).
fn input_segs(field: &TextField, placeholder: &str) -> Vec<Seg> {
    let mut out = vec![seg(Tok::Slot(S::Accent), "❯ ").bold()];
    if field.is_empty() {
        out.push(crate::seg::caret());
        out.push(seg(Tok::Slot(S::Ghost3), placeholder.to_string()));
        return out;
    }
    let s = field.as_str();
    let (before, after) = s.split_at(field.cursor());
    out.push(seg(Tok::Slot(S::Text), before.to_string()));
    out.push(crate::seg::caret());
    if !after.is_empty() {
        out.push(seg(Tok::Slot(S::Text), after.to_string()));
    }
    out
}

/// Pull a whole-number percentage out of a git progress line, e.g.
/// `"Receiving objects:  47% (470/1000)"` → `47`.
fn parse_percent(line: &str) -> Option<u8> {
    let idx = line.find('%')?;
    let digits: String = line[..idx]
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    digits.parse::<u8>().ok().map(|p| p.min(100))
}

/// A fixed-width block bar for the clone panel (indeterminate when `pct` is
/// unknown — git hasn't emitted a percentage yet). Cell glyphs come from the
/// shared loading vocabulary ([`crate::loading::plan::bar`]) so the modal's
/// bar matches the splash's and degrades to `=`/`-` on ASCII terminals
/// (previously hardcoded `▓░`, which leaked Unicode there).
fn bar_segs(pct: Option<u8>) -> Vec<Seg> {
    const W: usize = 12;
    let (fill, empty) = crate::loading::plan::bar(W, pct.map(|p| p as f64 / 100.0));
    vec![
        seg(Tok::Slot(S::Accent), fill),
        seg(Tok::Slot(S::Ghost3), empty),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picker_seed_warns_when_registered_workspaces_cannot_be_loaded() {
        use std::io::{self, Write};
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct Capture(Arc<Mutex<Vec<u8>>>);

        impl Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
            type Writer = Self;

            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let db = thegn_core::db::Db::open_memory().unwrap();
        db.conn_for_test()
            .execute_batch("DROP TABLE workspaces")
            .unwrap();

        let capture = Capture(Arc::new(Mutex::new(Vec::new())));
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .without_time()
            .with_ansi(false)
            .with_writer(capture.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let _ = picker_seed(&db);
        });

        let log = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("could not load registered workspaces for picker seed"));
        assert!(log.contains(" WARN thegn::workspace_picker:"), "log: {log}");
    }

    #[test]
    fn pasted_control_characters_are_removed_from_picker_fields() {
        let mut field = TextField::default();
        field.insert_str("repo\t\u{1b}[31m\nname\u{200d}");
        assert_eq!(field.as_str(), "repo[31mname\u{200d}");
    }

    fn picker(paths: &[&str]) -> WorkspacePicker {
        WorkspacePicker::new(
            paths.iter().map(|s| s.to_string()).collect(),
            HashSet::new(),
        )
    }

    fn key(p: &mut WorkspacePicker, k: KeyCode) -> PickerOutcome {
        p.handle_key(&k, Modifiers::NONE)
    }

    fn type_str(p: &mut WorkspacePicker, s: &str) {
        for c in s.chars() {
            key(p, KeyCode::Char(c));
        }
    }

    fn cache_offer(p: &mut WorkspacePicker) {
        let query = p.query.as_str().trim().to_string();
        let destination = resolve_offer_destination(&query, &p.projects_dir);
        p.apply_offer_lookup_for_test(query, destination);
    }

    #[test]
    fn render_shows_broad_root_warning_above_repo_rows() {
        let mut p = picker(&["/code/repo"]);
        p.broad_roots = vec![thegn_core::repo::BroadRoot { path: "/".into() }];
        let mut surface = Surface::new(100, 20);
        p.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 100,
                rows: 20,
            },
        );
        let text = surface.screen_chars_to_string();
        let warning = "broad root: / (scan limited to 20000 repos)";
        assert!(text.contains(warning), "warning row drawn: {text:?}");
        assert!(
            text.find(warning).unwrap() < text.find("/code/repo").unwrap(),
            "warning must precede the repo row: {text:?}"
        );
    }

    fn synthetic_paths(n: usize) -> Vec<String> {
        (0..n)
            .map(|i| format!("/code/group{}/repo-{i:05}", i % 40))
            .collect()
    }

    #[test]
    fn printable_keystroke_and_render_stay_within_allocation_budget() {
        // Generous starting ceiling; the failure message carries the observed count.
        const ALLOC_CEILING: u64 = 60_000;
        let mut p = WorkspacePicker::new(synthetic_paths(2_000), HashSet::new());
        let mut surface = Surface::new(120, 40);
        let screen = Rect {
            x: 0,
            y: 0,
            cols: 120,
            rows: 40,
        };
        let (_, counts) = crate::proc_workload_alloc::measure(|| {
            key(&mut p, KeyCode::Char('r'));
            p.render(&mut surface, screen);
        });
        assert!(
            counts.allocation_calls < ALLOC_CEILING,
            "keystroke+render allocated {} times; ceiling={ALLOC_CEILING}",
            counts.allocation_calls
        );
    }

    #[test]
    fn match_cache_refreshes_on_query_edit_seed_refresh_and_db_seed() {
        let mut p = picker(&["/code/alpha", "/code/beta"]);
        assert_eq!(p.matches().len(), 2);
        // Query edit narrows the cached list, backspace restores it.
        type_str(&mut p, "beta");
        let paths: Vec<&str> = p.matches().iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, vec!["/code/beta"]);
        for _ in 0..4 {
            key(&mut p, KeyCode::Backspace);
        }
        assert_eq!(p.matches().len(), 2);
        // A seed refresh with a query active re-ranks against the new items.
        type_str(&mut p, "gam");
        assert!(p.matches().is_empty());
        p.apply_db_seed(vec!["/code/gamma".into()], HashSet::new());
        let paths: Vec<&str> = p.matches().iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, vec!["/code/gamma"]);
        assert_eq!(p.matches.len(), p.match_scores.len());
        // apply_db_result routes through the same refresh.
        p.mark_db_pending("k".into(), 7);
        assert!(p.apply_db_result("k", 7, vec!["/code/gambit".into()], HashSet::new()));
        let paths: Vec<&str> = p.matches().iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains(&"/code/gambit"), "{paths:?}");
        assert!(paths.contains(&"/code/gamma"), "{paths:?}");
    }

    #[test]
    fn empty_query_keeps_seed_frecency_order() {
        let p = picker(&["/code/zeta", "/code/alpha", "/code/mid"]);
        let names: Vec<&str> = p.matches().iter().map(|e| e.path.as_str()).collect();
        assert_eq!(names, vec!["/code/zeta", "/code/alpha", "/code/mid"]);
    }

    #[test]
    fn typing_fuzzy_filters_by_name_and_path() {
        let mut p = picker(&["/code/thegn", "/code/other", "/work/thegn-tools"]);
        type_str(&mut p, "thegn");
        let paths: Vec<&str> = p.matches().iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains(&"/code/thegn"), "{paths:?}");
        assert!(paths.contains(&"/work/thegn-tools"), "{paths:?}");
        assert!(!paths.contains(&"/code/other"), "{paths:?}");
        // A path fragment narrows too.
        let mut p = picker(&["/code/app", "/work/app"]);
        type_str(&mut p, "work");
        let paths: Vec<&str> = p.matches().iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, vec!["/work/app"]);
    }

    #[test]
    fn enter_in_fuzzy_opens_the_selected_repo() {
        let mut p = picker(&["/code/a", "/code/b"]);
        key(&mut p, KeyCode::DownArrow);
        assert_eq!(
            key(&mut p, KeyCode::Enter),
            PickerOutcome::OpenRepo("/code/b".into())
        );
        // An empty query has no offer, so Enter is inert.
        let mut p = picker(&[]);
        assert_eq!(key(&mut p, KeyCode::Enter), PickerOutcome::Pending);
    }

    #[test]
    fn tab_carries_text_between_modes_and_fuzzy_text_wins_conflicts() {
        let mut p = picker(&["/code/a"]);
        type_str(&mut p, "foo");
        p.manual = TextField::new("older text");
        key(&mut p, KeyCode::Tab);
        assert_eq!(p.mode(), PickerMode::Manual);
        assert_eq!(p.manual.as_str(), "foo");
        assert_eq!(p.manual.cursor(), "foo".len());
        key(&mut p, KeyCode::Tab);
        assert_eq!(p.mode(), PickerMode::Fuzzy);
        assert_eq!(p.query.as_str(), "foo");
        key(&mut p, KeyCode::Tab);
        assert_eq!(p.manual.as_str(), "foo");
        assert_eq!(
            key(&mut p, KeyCode::Enter),
            PickerOutcome::Manual("foo".into())
        );
    }

    #[test]
    fn manual_text_is_carried_back_into_fuzzy_mode_and_wins_conflicts() {
        let mut p = picker(&["/code/foo", "/code/other"]);
        type_str(&mut p, "foo");
        key(&mut p, KeyCode::Tab);
        p.manual = TextField::new("different path");
        key(&mut p, KeyCode::Tab);
        assert_eq!(p.query.as_str(), "different path");
        assert_eq!(p.query.cursor(), "different path".len());
        key(&mut p, KeyCode::Tab);
        assert_eq!(p.manual.as_str(), "different path");
    }

    #[test]
    fn tab_carries_deliberate_deletions_in_both_directions() {
        let mut p = picker(&[]);
        type_str(&mut p, "foo");
        key(&mut p, KeyCode::Tab);
        for _ in 0..3 {
            key(&mut p, KeyCode::Backspace);
        }
        key(&mut p, KeyCode::Tab);
        assert_eq!(p.query.as_str(), "");
        assert_eq!(p.query.cursor(), 0);

        type_str(&mut p, "bar");
        key(&mut p, KeyCode::Tab);
        for _ in 0..3 {
            key(&mut p, KeyCode::Backspace);
        }
        key(&mut p, KeyCode::Tab);
        assert_eq!(p.manual.as_str(), "");
        assert_eq!(p.manual.cursor(), 0);
    }

    #[test]
    fn no_match_offer_enters_create_new_submit_plan() {
        let temp = tempfile::tempdir().unwrap();
        let projects = temp.path().join("projects");
        std::fs::create_dir(&projects).unwrap();
        let mut p = picker(&[]);
        p.set_projects_dir(projects.to_string_lossy().into_owned());
        type_str(&mut p, "foo");
        cache_offer(&mut p);
        let (label, _) = p.create_offer().expect("non-empty query has an offer");
        assert!(label.contains("+ create new repo \"foo\" in "));
        assert_eq!(p.selectable_count(), 1);
        let mut surface = Surface::new(100, 20);
        p.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 100,
                rows: 20,
            },
        );
        assert!(surface.screen_chars_to_string().contains("↵ create"));
        let PickerOutcome::Manual(input) = key(&mut p, KeyCode::Enter) else {
            panic!("offer Enter must use the manual submit path");
        };
        let cfg = thegn_core::config::Config {
            workspaces_dir: projects.to_string_lossy().into_owned(),
            ..thegn_core::config::Config::default()
        };
        assert_eq!(
            crate::workspace_create::plan_new_workspace_input(&input, &cfg),
            crate::workspace_create::SubmitPlan::CreateNew {
                leaf: projects.join("foo")
            }
        );
    }

    #[test]
    fn fuzzy_offer_uses_clone_and_add_labels_for_urls_and_existing_paths() {
        let temp = tempfile::tempdir().unwrap();
        let projects = temp.path().join("projects");
        std::fs::create_dir_all(&projects).unwrap();
        let cfg = thegn_core::config::Config {
            workspaces_dir: projects.to_string_lossy().into_owned(),
            ..thegn_core::config::Config::default()
        };
        let mut url_picker = picker(&[]);
        url_picker.set_projects_dir(projects.to_string_lossy().into_owned());
        type_str(&mut url_picker, "https://example.com/team/repo.git");
        cache_offer(&mut url_picker);
        let (label, _) = url_picker.create_offer().expect("URL offer");
        assert_eq!(label, "⇣ clone https://example.com/team/repo.git");
        let PickerOutcome::Manual(clone_input) = key(&mut url_picker, KeyCode::Enter) else {
            panic!("clone offer Enter must use manual submit path");
        };
        assert_eq!(clone_input, "https://example.com/team/repo.git");
        let mut surface = Surface::new(100, 20);
        url_picker.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 100,
                rows: 20,
            },
        );
        assert!(surface.screen_chars_to_string().contains("clone"));
        let clone_plan = crate::workspace_create::plan_new_workspace_input(&clone_input, &cfg);
        assert!(matches!(
            clone_plan,
            crate::workspace_create::SubmitPlan::Clone { .. }
        ));
        let existing = projects.join("present");
        std::fs::create_dir_all(&existing).unwrap();
        let mut path_picker = picker(&[]);
        path_picker.set_projects_dir(projects.to_string_lossy().into_owned());
        type_str(&mut path_picker, "present");
        cache_offer(&mut path_picker);
        let (label, _input) = path_picker.create_offer().expect("existing path offer");
        assert_eq!(label, format!("+ add {}", existing.display()));
        let mut surface = Surface::new(100, 20);
        path_picker.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 100,
                rows: 20,
            },
        );
        assert!(surface.screen_chars_to_string().contains("↵ add"));
        let PickerOutcome::Manual(input) = key(&mut path_picker, KeyCode::Enter) else {
            panic!("add offer Enter must use manual submit path");
        };
        assert_eq!(input, existing.to_string_lossy().into_owned());
        assert_eq!(
            crate::workspace_create::plan_new_workspace_input(&input, &cfg),
            crate::workspace_create::SubmitPlan::Local(input.clone())
        );
    }

    #[test]
    fn explicit_path_offer_uses_manual_resolution_and_missing_parent_has_no_offer() {
        let temp = tempfile::tempdir().unwrap();
        let projects = temp.path().join("projects");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&projects).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let explicit = outside.join("new-repo");
        let mut p = picker(&[]);
        p.set_projects_dir(projects.to_string_lossy().into_owned());
        type_str(&mut p, explicit.to_string_lossy().as_ref());
        cache_offer(&mut p);
        let (label, _) = p.create_offer().expect("explicit path offer");
        assert!(label.contains(&outside.to_string_lossy().to_string()));
        let PickerOutcome::Manual(input) = key(&mut p, KeyCode::Enter) else {
            panic!("create offer Enter must use manual submit path");
        };
        let cfg = thegn_core::config::Config {
            workspaces_dir: projects.to_string_lossy().into_owned(),
            ..thegn_core::config::Config::default()
        };
        assert_eq!(
            crate::workspace_create::plan_new_workspace_input(&input, &cfg),
            crate::workspace_create::SubmitPlan::CreateNew { leaf: explicit }
        );

        let missing_parent = outside.join("missing-parent").join("repo");
        let mut missing = picker(&[]);
        type_str(&mut missing, missing_parent.to_string_lossy().as_ref());
        cache_offer(&mut missing);
        assert!(missing.create_offer().is_none());
        assert_eq!(missing.selectable_count(), 0);
    }

    #[test]
    fn invalid_fuzzy_url_is_carried_into_error_field_for_correction() {
        let mut p = picker(&[]);
        let url = "https://example.com/../repo.git";
        type_str(&mut p, url);
        cache_offer(&mut p);
        let PickerOutcome::Manual(input) = key(&mut p, KeyCode::Enter) else {
            panic!("URL offer Enter must submit");
        };
        assert_eq!(input, url);
        assert!(matches!(
            crate::workspace_create::plan_new_workspace_input(
                &input,
                &thegn_core::config::Config::default()
            ),
            crate::workspace_create::SubmitPlan::Invalid(_)
        ));
        p.set_error("invalid URL");
        assert_eq!(p.mode(), PickerMode::Manual);
        assert_eq!(p.manual.as_str(), url);
        assert_eq!(p.manual.cursor(), url.len());
    }

    #[test]
    fn superseded_offer_lookup_result_is_discarded() {
        let mut p = picker(&[]);
        type_str(&mut p, "foo");
        let stale_generation = p.offer_lookup_generation;
        for _ in 0..3 {
            key(&mut p, KeyCode::Backspace);
        }
        type_str(&mut p, "bar");
        p.offer_lookup_tx
            .send(OfferLookupEvent {
                generation: stale_generation,
                query: "foo".into(),
                destination: Some(OfferDestination::Create {
                    label: "+ create new repo \"foo\" in /projects".into(),
                    input: "/projects/foo".into(),
                }),
            })
            .unwrap();
        assert!(!p.drain_offer_lookup());
        assert!(p.create_offer().is_none());
    }

    #[test]
    fn offer_is_last_after_non_exact_matches_but_hidden_for_exact_match() {
        let temp = tempfile::tempdir().unwrap();
        let projects = temp.path().join("projects");
        std::fs::create_dir(&projects).unwrap();
        let mut p = picker(&["/code/foo-tool"]);
        p.set_projects_dir(projects.to_string_lossy().into_owned());
        type_str(&mut p, "foo");
        cache_offer(&mut p);
        assert_eq!(p.selectable_count(), 2);
        key(&mut p, KeyCode::DownArrow);
        assert!(matches!(
            key(&mut p, KeyCode::Enter),
            PickerOutcome::Manual(_)
        ));
        p.query = TextField::new("foo-tool");
        p.recompute();
        cache_offer(&mut p);
        assert_eq!(p.selectable_count(), 1);
    }

    #[test]
    fn selected_offer_survives_db_seed_merge_and_exact_match_removes_it() {
        let temp = tempfile::tempdir().unwrap();
        let projects = temp.path().join("projects");
        std::fs::create_dir(&projects).unwrap();
        let mut p = picker(&[]);
        p.set_projects_dir(projects.to_string_lossy().into_owned());
        type_str(&mut p, "foo");
        cache_offer(&mut p);
        assert_eq!(p.selectable_count(), 1);
        let generation = p.generation;
        p.result_tx
            .try_send(DiscoveryEvent::Batch {
                generation,
                paths: vec!["/found/foo-repo".into()],
                ids: vec![None],
            })
            .unwrap();
        assert!(p.drain_discovery());
        assert_eq!(p.selected, p.matches.len());
        assert!(matches!(
            key(&mut p, KeyCode::Enter),
            PickerOutcome::Manual(_)
        ));

        p.apply_db_seed(vec!["/other/foo-bar".into()], HashSet::new());
        assert_eq!(p.selected, p.matches.len());
        assert!(matches!(
            key(&mut p, KeyCode::Enter),
            PickerOutcome::Manual(_)
        ));

        p.apply_db_seed(vec!["/other/foo".into()], HashSet::new());
        assert_eq!(p.selectable_count(), p.matches.len());
        assert_eq!(p.selected_path(), Some("/other/foo"));
    }

    #[test]
    fn selected_offer_is_visible_in_short_viewport() {
        let paths: Vec<String> = (0..6).map(|i| format!("/code/foo-{i}")).collect();
        let mut p = WorkspacePicker::new(paths, HashSet::new());
        type_str(&mut p, "foo");
        p.apply_offer_lookup_for_test(
            "foo".into(),
            Some(OfferDestination::Create {
                label: "+ create new repo \"foo\" in /projects".into(),
                input: "/projects/foo".into(),
            }),
        );
        for _ in 0..6 {
            key(&mut p, KeyCode::DownArrow);
        }
        let mut surface = Surface::new(100, 12);
        p.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 100,
                rows: 12,
            },
        );
        assert!(surface.screen_chars_to_string().contains("create new repo"));
    }

    #[test]
    fn manual_enter_requires_nonempty_input() {
        let mut p = picker(&[]);
        key(&mut p, KeyCode::Tab);
        assert_eq!(key(&mut p, KeyCode::Enter), PickerOutcome::Pending);
        type_str(&mut p, "  ");
        assert_eq!(key(&mut p, KeyCode::Enter), PickerOutcome::Pending);
    }

    #[test]
    fn escape_and_ctrl_c_cancel_in_both_modes() {
        let mut p = picker(&["/code/a"]);
        assert_eq!(key(&mut p, KeyCode::Escape), PickerOutcome::Cancel);
        key(&mut p, KeyCode::Tab);
        assert_eq!(
            p.handle_key(&KeyCode::Char('c'), Modifiers::CTRL),
            PickerOutcome::Cancel
        );
    }

    #[test]
    fn ctrl_j_k_navigate_and_scroll_clamps() {
        let paths: Vec<String> = (0..20).map(|i| format!("/code/r{i:02}")).collect();
        let mut p = WorkspacePicker::new(paths, HashSet::new());
        for _ in 0..15 {
            p.handle_key(&KeyCode::Char('j'), Modifiers::CTRL);
        }
        assert_eq!(p.selected, 15);
        assert_eq!(p.scroll_offset, 6, "cursor stays within the window");
        p.handle_key(&KeyCode::Char('k'), Modifiers::CTRL);
        assert_eq!(p.selected, 14);
        // Ctrl+j while a query is live must navigate, not type.
        type_str(&mut p, "r0");
        assert!(p.query.as_str().contains("r0"));
    }

    #[test]
    fn drain_discovery_merges_without_duplicating_seeds() {
        let mut p = picker(&["/code/seeded"]);
        p.scanning = true;
        p.generation = 7;
        p.result_tx
            .try_send(DiscoveryEvent::Batch {
                generation: 7,
                paths: vec!["/code/seeded".into(), "/code/found".into()],
                ids: Vec::new(),
            })
            .unwrap();
        assert!(p.drain_discovery());
        let paths: Vec<&str> = p.matches().iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, vec!["/code/seeded", "/code/found"]);
        p.result_tx
            .try_send(DiscoveryEvent::Finished {
                generation: 7,
                report: thegn_core::repo::DiscoveryReport {
                    truncated: true,
                    ..thegn_core::repo::DiscoveryReport::default()
                },
            })
            .unwrap();
        assert!(p.drain_discovery());
        assert!(!p.scanning);
        assert!(p.truncated, "the UI must retain partial scan state");
        // Idempotent: nothing new → no change.
        assert!(!p.drain_discovery());
    }

    #[test]
    fn item_paths_track_items_through_seed_and_discovery() {
        let mut p = picker(&["/a", "/b"]);
        p.scanning = true;
        p.generation = 7;
        p.result_tx
            .try_send(DiscoveryEvent::Batch {
                generation: 7,
                paths: vec!["/b".into(), "/c".into()],
                ids: Vec::new(),
            })
            .unwrap();
        assert!(p.drain_discovery());

        p.apply_db_seed(
            vec!["/c".into(), "/d".into()],
            HashSet::from(["/a".to_string()]),
        );

        let paths: Vec<&str> = p.items.iter().map(|item| item.path.as_str()).collect();
        assert_eq!(paths, vec!["/c", "/d", "/b"]);
        assert_eq!(
            p.item_paths,
            HashSet::from(["/c".to_string(), "/d".to_string(), "/b".to_string()])
        );
    }

    #[test]
    fn drain_discovery_dedups_twenty_thousand_paths_in_scan_order() {
        let mut p = WorkspacePicker::new(vec!["/r/00007".into()], HashSet::new());
        p.scanning = true;
        p.generation = 7;

        let mut next = 0;
        let mut previous = None;
        while next < 20_000 {
            let mut batch = Vec::with_capacity(64);
            if let Some(path) = previous.take() {
                batch.push(path);
            }
            while batch.len() < 64 && next < 20_000 {
                batch.push(format!("/r/{next:05}"));
                next += 1;
            }
            previous = batch.last().cloned();
            p.result_tx
                .try_send(DiscoveryEvent::Batch {
                    generation: 7,
                    paths: batch,
                    ids: Vec::new(),
                })
                .unwrap();
            assert!(p.drain_discovery());
        }

        let paths: Vec<&str> = p.items.iter().map(|item| item.path.as_str()).collect();
        let mut expected = vec!["/r/00007".to_string()];
        expected.extend(
            (0..20_000)
                .filter(|index| *index != 7)
                .map(|index| format!("/r/{index:05}")),
        );
        assert_eq!(
            paths,
            expected.iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert_eq!(p.items.len(), 20_000);
        assert_eq!(p.item_paths.len(), 20_000);
    }

    #[test]
    fn discovery_batches_rank_only_new_items_against_a_live_query() {
        let mut p = WorkspacePicker::new(vec!["/r/seed".into()], HashSet::new());
        type_str(&mut p, "r");
        p.generation = 7;
        p.scanning = true;

        let mut next = 0;
        while next < 20_000 {
            let end = (next + 64).min(20_000);
            let paths = (next..end).map(|index| format!("/r/{index:05}")).collect();
            p.result_tx
                .try_send(DiscoveryEvent::Batch {
                    generation: 7,
                    paths,
                    ids: Vec::new(),
                })
                .unwrap();
            assert!(p.drain_discovery());
            next = end;
        }

        assert_eq!(p.items.len(), 20_001);
        assert!(
            p.ranked_haystacks <= 2 * p.items.len(),
            "ranked {} haystacks for {} items",
            p.ranked_haystacks,
            p.items.len()
        );
    }

    #[test]
    fn incremental_discovery_matches_equal_a_full_recompute() {
        let mut p = WorkspacePicker::new(
            vec!["/seed/rust".into(), "/seed/zzz".into()],
            HashSet::new(),
        );
        type_str(&mut p, "rust");
        p.generation = 7;
        p.scanning = true;

        for paths in [
            vec!["/code/rust".into(), "/code/rust-analyzer".into()],
            vec![
                "/x/r/u/s/t".into(),
                "/deep/trusty".into(),
                "/code/zzz".into(),
            ],
            vec!["/first/rust".into(), "/second/rust".into()],
        ] {
            p.result_tx
                .try_send(DiscoveryEvent::Batch {
                    generation: 7,
                    paths,
                    ids: Vec::new(),
                })
                .unwrap();
            assert!(p.drain_discovery());
        }

        let mut fresh = WorkspacePicker::new(
            p.items.iter().map(|entry| entry.path.clone()).collect(),
            HashSet::new(),
        );
        type_str(&mut fresh, "rust");
        let incremental_paths: Vec<&str> = p
            .matches()
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        let fresh_paths: Vec<&str> = fresh
            .matches()
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert_eq!(incremental_paths, fresh_paths);
        assert_eq!(p.match_scores, fresh.match_scores);
    }

    #[test]
    fn finished_only_drain_does_not_rerank() {
        let mut p = picker(&["/code/rust", "/code/other"]);
        type_str(&mut p, "rust");
        p.generation = 7;
        p.scanning = true;
        let ranked_before = p.ranked_haystacks;
        p.result_tx
            .try_send(DiscoveryEvent::Finished {
                generation: 7,
                report: thegn_core::repo::DiscoveryReport::default(),
            })
            .unwrap();

        assert!(p.drain_discovery());
        assert_eq!(p.ranked_haystacks, ranked_before);
    }

    #[test]
    fn non_matching_discovery_batch_keeps_existing_match_allocation() {
        let mut p = picker(&["/code/rust", "/code/rust-analyzer"]);
        type_str(&mut p, "rust");
        p.generation = 7;
        p.scanning = true;
        let matches_ptr = p.matches.as_ptr();
        let scores_ptr = p.match_scores.as_ptr();

        p.result_tx
            .try_send(DiscoveryEvent::Batch {
                generation: 7,
                paths: vec!["/code/python".into(), "/code/go".into()],
                ids: Vec::new(),
            })
            .unwrap();

        assert!(p.drain_discovery());
        assert_eq!(p.matches.as_ptr(), matches_ptr);
        assert_eq!(p.match_scores.as_ptr(), scores_ptr);
        assert_eq!(p.matches.len(), 2);
    }

    #[test]
    fn empty_query_discovery_appends_in_scan_order() {
        let mut p = picker(&["/seed"]);
        p.generation = 7;
        p.scanning = true;
        for paths in [vec!["/scan/a".into()], vec!["/scan/b".into()]] {
            p.result_tx
                .try_send(DiscoveryEvent::Batch {
                    generation: 7,
                    paths,
                    ids: Vec::new(),
                })
                .unwrap();
            assert!(p.drain_discovery());
        }

        let paths: Vec<&str> = p
            .matches()
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert_eq!(paths, vec!["/seed", "/scan/a", "/scan/b"]);
    }

    #[test]
    fn apply_db_seed_keeps_existing_items_once_after_the_seed() {
        let mut p = picker(&["/x", "/y"]);
        p.apply_db_seed(vec!["/y".into(), "/z".into()], HashSet::new());

        let paths: Vec<&str> = p.items.iter().map(|item| item.path.as_str()).collect();
        assert_eq!(paths, vec!["/y", "/z", "/x"]);
    }

    #[test]
    fn drain_discovery_keeps_excluded_paths_out_of_items_and_index() {
        let mut p = WorkspacePicker::new(Vec::new(), HashSet::from(["/excluded".to_string()]));
        p.scanning = true;
        p.generation = 7;
        p.result_tx
            .try_send(DiscoveryEvent::Batch {
                generation: 7,
                paths: vec!["/excluded".into(), "/included".into()],
                ids: Vec::new(),
            })
            .unwrap();

        assert!(p.drain_discovery());
        assert_eq!(p.items.len(), 1);
        assert_eq!(p.items[0].path, "/included");
        assert_eq!(p.item_paths, HashSet::from(["/included".to_string()]));
    }

    #[test]
    fn discovered_alias_of_a_registered_workspace_is_not_offered() {
        let exclusions = PickerExclusions {
            ids: HashSet::from(["1:2".to_string()]),
            ..PickerExclusions::default()
        };
        let mut p = WorkspacePicker::new(Vec::new(), exclusions);
        p.scanning = true;
        p.generation = 7;
        p.result_tx
            .try_send(DiscoveryEvent::Batch {
                generation: 7,
                paths: vec!["/alias/repo".into()],
                ids: vec![Some("1:2".into())],
            })
            .unwrap();

        assert!(p.drain_discovery());
        assert!(p.items.is_empty());
        assert!(p.item_paths.is_empty());
    }

    #[test]
    fn discovered_alias_of_a_seed_repo_is_shown_once() {
        let exclusions = PickerExclusions {
            seed_ids: HashMap::from([("/real/repo".to_string(), "9:9".to_string())]),
            ..PickerExclusions::default()
        };
        let mut p = WorkspacePicker::new(vec!["/real/repo".into()], exclusions);
        p.scanning = true;
        p.generation = 7;
        p.result_tx
            .try_send(DiscoveryEvent::Batch {
                generation: 7,
                paths: vec!["/link/repo".into()],
                ids: vec![Some("9:9".into())],
            })
            .unwrap();

        assert!(p.drain_discovery());
        assert_eq!(
            p.items
                .iter()
                .map(|item| item.path.as_str())
                .collect::<Vec<_>>(),
            vec!["/real/repo"]
        );
    }

    #[test]
    fn apply_db_seed_drops_a_discovered_alias_of_a_newly_registered_workspace() {
        let mut p = picker(&[]);
        p.scanning = true;
        p.generation = 7;
        p.result_tx
            .try_send(DiscoveryEvent::Batch {
                generation: 7,
                paths: vec!["/link/repo".into()],
                ids: vec![Some("5:5".into())],
            })
            .unwrap();
        assert!(p.drain_discovery());

        p.apply_db_seed(
            Vec::new(),
            PickerExclusions {
                ids: HashSet::from(["5:5".to_string()]),
                ..PickerExclusions::default()
            },
        );

        assert!(p.items.is_empty());
        assert!(p.item_paths.is_empty());
        assert!(p.item_ids.is_empty());
    }

    #[test]
    fn discovery_identities_match_for_two_spellings_of_one_directory() {
        let temp = thegn_core::testenv::symlinked_tempdir();
        if temp.path() == temp.real_path() {
            return;
        }
        let repo = temp.real_path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let real = repo.display().to_string();
        let alias = temp.path().join("repo").display().to_string();
        let identities = discovery_identities(&[
            real.clone(),
            alias.clone(),
            temp.path().join("missing").display().to_string(),
        ]);

        assert_eq!(identities[0], identities[1]);
        assert!(identities[0].is_some());
        assert_eq!(identities[2], None);
    }

    #[test]
    fn picker_seed_skips_a_recent_repo_registered_under_another_spelling() {
        let temp = thegn_core::testenv::symlinked_tempdir();
        if temp.path() == temp.real_path() {
            return;
        }
        let repo = temp.real_path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let db = thegn_core::db::Db::open_at(&temp.real_path().join("db.sqlite")).unwrap();
        let linked = temp.path().join("repo").display().to_string();
        let real = repo.display().to_string();
        db.put_workspace(&linked, "repo", "repo").unwrap();
        db.touch_repo(&real, "repo").unwrap();

        let (seed, exclusions) = picker_seed(&db);
        assert!(
            !seed.contains(&real),
            "registered alias leaked into seed: {seed:?}"
        );
        assert!(exclusions.contains(&linked));
    }

    #[test]
    fn discovered_paths_without_identity_keep_exact_path_dedupe() {
        // Positive control: exact-path fallback works even when the batch has no identities.
        let mut p = picker(&["/a"]);
        p.scanning = true;
        p.generation = 7;
        p.result_tx
            .try_send(DiscoveryEvent::Batch {
                generation: 7,
                paths: vec!["/a".into(), "/b".into()],
                ids: Vec::new(),
            })
            .unwrap();

        assert!(p.drain_discovery());
        assert_eq!(
            p.items
                .iter()
                .map(|item| item.path.as_str())
                .collect::<Vec<_>>(),
            vec!["/a", "/b"]
        );
    }

    #[test]
    fn stale_discovery_generation_is_ignored() {
        let mut p = picker(&[]);
        p.generation = 2;
        p.result_tx
            .try_send(DiscoveryEvent::Batch {
                generation: 1,
                paths: vec!["/code/stale".into()],
                ids: Vec::new(),
            })
            .unwrap();
        assert!(!p.drain_discovery());
        assert!(p.items.is_empty());
    }

    #[test]
    fn closing_picker_cancels_its_discovery_generation() {
        let mut p = picker(&[]);
        let cancel = Arc::new(AtomicBool::new(false));
        p.cancel = Some(cancel.clone());
        p.scanning = true;
        p.cancel_discovery();
        assert!(cancel.load(Ordering::Relaxed));
        assert!(!p.scanning);
    }

    #[test]
    fn query_uses_precomputed_haystack() {
        let mut p = picker(&["/code/Alpha"]);
        let haystack = p.items[0].haystack.clone();
        assert_eq!(haystack, "alpha /code/alpha");
        type_str(&mut p, "alpha");
        assert_eq!(p.items[0].haystack, haystack);
        assert_eq!(p.matches().len(), 1);
    }

    #[test]
    fn config_reload_restarts_discovery_only_for_scan_config_changes() {
        let mut p = picker(&[]);
        let cfg = thegn_core::config::Config::default();
        p.scan_roots.clone_from(&cfg.repo_roots);
        p.scan_depth = cfg.repo_scan_depth;
        assert!(!p.discovery_config_changed(&cfg));

        let mut changed = cfg;
        changed.repo_scan_depth += 1;
        assert!(p.discovery_config_changed(&changed));
    }

    #[test]
    fn backspace_widens_the_filter_again() {
        let mut p = picker(&["/code/alpha", "/code/beta"]);
        type_str(&mut p, "alpha");
        assert_eq!(p.matches().len(), 1);
        for _ in 0.."alpha".len() {
            key(&mut p, KeyCode::Backspace);
        }
        assert_eq!(p.matches().len(), 2);
    }

    #[test]
    fn cursor_edits_the_manual_field_mid_string() {
        let mut p = picker(&[]);
        key(&mut p, KeyCode::Tab); // → manual
        type_str(&mut p, "htps://x"); // typo: missing 't'
        // Move the cursor back to just after "ht" and insert the missing 't'.
        for _ in 0.."ps://x".len() {
            key(&mut p, KeyCode::LeftArrow);
        }
        key(&mut p, KeyCode::Char('t'));
        assert_eq!(p.manual.as_str(), "https://x");
        // Home + Delete removes the first char; End appends.
        key(&mut p, KeyCode::Home);
        key(&mut p, KeyCode::Delete);
        assert_eq!(p.manual.as_str(), "ttps://x");
        key(&mut p, KeyCode::End);
        type_str(&mut p, "y");
        assert_eq!(p.manual.as_str(), "ttps://xy");
    }

    #[test]
    fn backspace_and_delete_respect_the_cursor() {
        let mut p = picker(&[]);
        key(&mut p, KeyCode::Tab);
        type_str(&mut p, "abc");
        key(&mut p, KeyCode::LeftArrow); // cursor between b and c
        key(&mut p, KeyCode::Backspace); // deletes 'b'
        assert_eq!(p.manual.as_str(), "ac");
        key(&mut p, KeyCode::Delete); // deletes 'c'
        assert_eq!(p.manual.as_str(), "a");
    }

    #[test]
    fn paste_inserts_at_cursor_and_strips_newlines() {
        let mut p = picker(&[]);
        key(&mut p, KeyCode::Tab);
        type_str(&mut p, "ab");
        key(&mut p, KeyCode::LeftArrow); // between a and b
        p.handle_paste("XY\nZ");
        assert_eq!(p.manual.as_str(), "aXYZb");
    }

    #[test]
    fn paste_into_fuzzy_refilters() {
        let mut p = picker(&["/code/thegn", "/code/other"]);
        p.handle_paste("thegn");
        assert_eq!(p.query.as_str(), "thegn");
        let paths: Vec<&str> = p.matches().iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, vec!["/code/thegn"]);
    }

    #[test]
    fn clone_phase_shows_progress_and_ignores_typing() {
        let mut p = picker(&[]);
        p.begin_clone("https://github.com/acme/x.git");
        assert_eq!(p.cloning_url(), Some("https://github.com/acme/x.git"));
        p.set_clone_progress("Receiving objects:  42%");
        // Typing during a clone is inert (only esc cancels).
        assert_eq!(key(&mut p, KeyCode::Char('z')), PickerOutcome::Pending);
        assert_eq!(key(&mut p, KeyCode::Escape), PickerOutcome::Cancel);
    }

    #[test]
    fn checking_phase_keeps_input_stable_until_plan_returns() {
        let mut p = picker(&[]);
        key(&mut p, KeyCode::Tab);
        type_str(&mut p, "code/project");
        p.begin_check("code/project");
        assert_eq!(p.checking_input(), Some("code/project"));
        assert_eq!(key(&mut p, KeyCode::Char('x')), PickerOutcome::Pending);
        assert_eq!(p.manual.as_str(), "code/project");
        assert_eq!(key(&mut p, KeyCode::Escape), PickerOutcome::Cancel);
    }

    #[test]
    fn error_phase_clears_on_next_edit() {
        let mut p = picker(&[]);
        p.set_error("path does not exist: /nope");
        assert!(matches!(p.phase, Phase::Error(_)));
        // The manual input stays editable; the first keystroke clears the error.
        key(&mut p, KeyCode::Char('x'));
        assert!(matches!(p.phase, Phase::Browse));
    }

    #[test]
    fn parse_percent_extracts_trailing_number() {
        assert_eq!(
            parse_percent("Receiving objects:  47% (470/1000)"),
            Some(47)
        );
        assert_eq!(
            parse_percent("Resolving deltas: 100% (5/5), done."),
            Some(100)
        );
        assert_eq!(parse_percent("remote: Counting objects"), None);
        // Guards against a >100 reading.
        assert_eq!(parse_percent("bogus 250%"), Some(100));
    }

    #[test]
    fn picker_seed_orders_recents_first_and_dedupes() {
        let dir = std::env::temp_dir().join(format!("tg-picker-seed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
        let a = dir.join("a");
        let b = dir.join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let db = thegn_core::db::Db::open_at(&dir.join("db.sqlite")).unwrap();
        let (a_s, b_s) = (
            a.to_string_lossy().into_owned(),
            b.to_string_lossy().into_owned(),
        );
        // `b` is known via a worktree row (not a workspace, so not excluded);
        // `a` is a (newer) recent repo, so it sorts first.
        db.put_worktree(
            "b/main",
            &b_s,
            &b.join("main").to_string_lossy(),
            "main",
            None,
            None,
        )
        .unwrap();
        db.touch_repo(&a_s, "a").unwrap();
        let (seed, _excluded) = picker_seed(&db);
        assert_eq!(seed, vec![a_s.clone(), b_s.clone()]);
        // A vanished dir is filtered out.
        db.touch_repo("/no/such/dir", "gone").unwrap();
        assert_eq!(picker_seed(&db).0, vec![a_s, b_s]);
        let _ = std::fs::remove_dir_all(&dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn picker_seed_excludes_already_added_workspaces() {
        let dir = std::env::temp_dir().join(format!("tg-picker-excl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
        let added = dir.join("added");
        let recent = dir.join("recent");
        std::fs::create_dir_all(&added).unwrap();
        std::fs::create_dir_all(&recent).unwrap();
        let db = thegn_core::db::Db::open_at(&dir.join("db.sqlite")).unwrap();
        let (added_s, recent_s) = (
            added.to_string_lossy().into_owned(),
            recent.to_string_lossy().into_owned(),
        );
        // `added` is a registered workspace (and also touched as a recent, to
        // prove exclusion still wins); `recent` was only ever opened.
        db.put_workspace(&added_s, "added", "repo").unwrap();
        db.touch_repo(&added_s, "added").unwrap();
        db.touch_repo(&recent_s, "recent").unwrap();
        let (seed, excluded) = picker_seed(&db);
        assert!(
            !seed.contains(&added_s),
            "added workspace excluded from the seed: {seed:?}"
        );
        assert!(
            seed.contains(&recent_s),
            "a plain recent (unregistered) repo is kept: {seed:?}"
        );
        assert!(excluded.contains(&added_s));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn discovery_slots_stop_at_the_live_worker_cap() {
        let live = Arc::new(AtomicUsize::new(0));
        let mut slots = Vec::new();
        for _ in 0..MAX_LIVE_DISCOVERY_WORKERS {
            slots.push(try_acquire_slot(&live, MAX_LIVE_DISCOVERY_WORKERS, None).unwrap());
        }
        assert!(try_acquire_slot(&live, MAX_LIVE_DISCOVERY_WORKERS, None).is_none());
        assert_eq!(live.load(Ordering::SeqCst), MAX_LIVE_DISCOVERY_WORKERS);

        drop(slots.pop());
        slots.push(try_acquire_slot(&live, MAX_LIVE_DISCOVERY_WORKERS, None).unwrap());
        assert_eq!(live.load(Ordering::SeqCst), MAX_LIVE_DISCOVERY_WORKERS);

        drop(slots);
        assert_eq!(live.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn spawn_discovery_at_the_cap_defers_without_spawning() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let mut p = picker(&["/r/a"]);
        p.live_workers = Arc::new(AtomicUsize::new(MAX_LIVE_DISCOVERY_WORKERS));
        let first = thegn_core::config::Config {
            repo_roots: Vec::new(),
            repo_scan_depth: 2,
            ..thegn_core::config::Config::default()
        };
        let second = thegn_core::config::Config {
            repo_roots: Vec::new(),
            repo_scan_depth: 7,
            ..thegn_core::config::Config::default()
        };

        p.spawn_discovery(first, waker.clone());
        p.spawn_discovery(second, waker);

        assert!(p.scanning);
        assert_eq!(
            p.live_workers.load(Ordering::SeqCst),
            MAX_LIVE_DISCOVERY_WORKERS
        );
        assert_eq!(
            p.deferred_discovery
                .as_ref()
                .map(|(cfg, _)| cfg.repo_scan_depth),
            Some(7)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn deferred_discovery_starts_from_drain_once_a_slot_frees() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let mut p = picker(&["/r/a"]);
        p.live_workers = Arc::new(AtomicUsize::new(MAX_LIVE_DISCOVERY_WORKERS));
        let cfg = thegn_core::config::Config {
            repo_roots: Vec::new(),
            ..thegn_core::config::Config::default()
        };
        p.spawn_discovery(cfg, waker);
        assert!(p.deferred_discovery.is_some());

        p.live_workers
            .store(MAX_LIVE_DISCOVERY_WORKERS - 1, Ordering::SeqCst);
        assert!(p.drain_discovery());
        assert!(p.deferred_discovery.is_none());

        for _ in 0..200 {
            p.drain_discovery();
            if !p.scanning
                && p.live_workers.load(Ordering::SeqCst) == MAX_LIVE_DISCOVERY_WORKERS - 1
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!p.scanning, "empty-root discovery must finish");
        assert_eq!(
            p.live_workers.load(Ordering::SeqCst),
            MAX_LIVE_DISCOVERY_WORKERS - 1
        );
    }

    #[test]
    fn config_reload_retargets_the_create_offer_at_the_new_projects_dir() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let old_dir = tempfile::tempdir().expect("old projects dir");
        let new_dir = tempfile::tempdir().expect("new projects dir");
        let mut p = picker(&["/code/foo-tool"]);
        p.set_projects_dir(old_dir.path().to_string_lossy().into_owned());
        type_str(&mut p, "foo");
        cache_offer(&mut p);
        let (_, stale) = p.create_offer().expect("offer under the old dir");
        assert!(stale.starts_with(&*old_dir.path().to_string_lossy()));
        assert_eq!(p.selectable_count(), 2);
        key(&mut p, KeyCode::DownArrow);
        assert_eq!(p.selected, p.matches.len());

        let cfg = thegn_core::config::Config {
            repo_roots: p.scan_roots.clone(),
            repo_scan_depth: p.scan_depth,
            workspaces_dir: new_dir.path().to_string_lossy().into_owned(),
            ..thegn_core::config::Config::default()
        };
        p.config_reloaded(cfg, waker);

        assert_eq!(p.projects_dir, new_dir.path().to_string_lossy());
        assert_eq!(key(&mut p, KeyCode::Enter), PickerOutcome::Pending);
        assert!(
            p.create_offer().is_none(),
            "the old-dir offer must not survive a projects_dir reload"
        );
        let query = p.query.as_str().trim().to_string();
        p.offer_lookup_tx
            .send(OfferLookupEvent {
                generation: p.offer_lookup_generation,
                query: query.clone(),
                destination: resolve_offer_destination(&query, &p.projects_dir),
            })
            .unwrap();
        assert!(p.drain_offer_lookup());
        assert_eq!(p.selected, p.matches.len());
        let (_, fresh) = p.create_offer().expect("offer under the new dir");
        assert!(fresh.starts_with(&*new_dir.path().to_string_lossy()));
        assert_eq!(key(&mut p, KeyCode::Enter), PickerOutcome::Manual(fresh));
    }

    #[test]
    fn closing_the_picker_drops_a_deferred_scan() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let mut p = picker(&["/r/a"]);
        p.live_workers = Arc::new(AtomicUsize::new(MAX_LIVE_DISCOVERY_WORKERS));
        let cfg = thegn_core::config::Config {
            repo_roots: Vec::new(),
            ..thegn_core::config::Config::default()
        };
        p.spawn_discovery(cfg, waker);

        p.cancel_discovery();

        assert!(p.deferred_discovery.is_none());
        assert!(!p.scanning);
    }

    #[test]
    fn deferred_scan_waits_when_its_cancel_flag_is_missing() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let mut p = picker(&["/r/a"]);
        p.live_workers = Arc::new(AtomicUsize::new(MAX_LIVE_DISCOVERY_WORKERS));
        let cfg = thegn_core::config::Config {
            repo_roots: Vec::new(),
            ..thegn_core::config::Config::default()
        };
        p.spawn_discovery(cfg, waker);
        p.cancel = None;
        p.live_workers
            .store(MAX_LIVE_DISCOVERY_WORKERS - 1, Ordering::SeqCst);

        let drained =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.drain_discovery()));
        assert!(
            matches!(drained, Ok(false)),
            "a deferred scan without a cancel flag must remain idle"
        );
        assert!(p.deferred_discovery.is_some());
        assert_eq!(
            p.live_workers.load(Ordering::SeqCst),
            MAX_LIVE_DISCOVERY_WORKERS - 1
        );
    }
}
