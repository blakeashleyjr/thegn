//! Off-loop provider for user themes.

use std::collections::{BTreeSet, BinaryHeap, HashMap};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use sha2::{Digest, Sha256};
use termwiz::terminal::TerminalWaker;
use thegn_core::theme_user::UserTheme;
use tokio::sync::mpsc as tokio_mpsc;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ThemeOverrides {
    pub colors: thegn_core::config::ThemeColors,
    pub hues: thegn_core::config::ThemeHues,
    pub accent: Option<String>,
    pub focus_border: Option<String>,
}

pub const MAX_THEME_FILE_BYTES: usize = 64 * 1024;
const MAX_THEME_FILES: usize = 256;
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
enum Request {
    Scan,
    Import(PathBuf),
    Save(UserTheme),
    Apply {
        preset: String,
        theme: UserTheme,
        overrides: Option<Box<ThemeOverrides>>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SaveExpect {
    New,
    Replace([u8; 32]),
}

#[derive(Debug)]
enum Work {
    Request(Box<Request>),
    Changed,
    Shutdown,
}

struct WorkerState {
    shutdown: Arc<AtomicBool>,
    active: Arc<Mutex<String>>,
}

#[derive(Debug)]
pub(crate) enum ThemeStoreResult {
    Catalog {
        themes: Vec<UserTheme>,
        warnings: Vec<String>,
    },
    Imported(Result<UserTheme, String>),
    Saved(Result<UserTheme, String>),
    Applied(Result<UserTheme, String>),
}

pub(crate) struct ThemeStore {
    request: Option<mpsc::Sender<Work>>,
    results: tokio_mpsc::UnboundedReceiver<ThemeStoreResult>,
    shutdown: Arc<AtomicBool>,
    active: Arc<Mutex<String>>,
    worker: Option<JoinHandle<()>>,
}

impl ThemeStore {
    pub(crate) fn spawn(waker: TerminalWaker, config_path: PathBuf, active_preset: &str) -> Self {
        let themes_dir = thegn_core::util::thegn_config_dir().join("themes");
        Self::start(
            Some(waker),
            themes_dir,
            config_path,
            active_preset.to_owned(),
        )
    }

    fn start(
        waker: Option<TerminalWaker>,
        themes_dir: PathBuf,
        config_path: PathBuf,
        active_preset: String,
    ) -> Self {
        let (request, request_rx) = mpsc::channel();
        let (result_tx, results) = tokio_mpsc::unbounded_channel();
        let shutdown = Arc::new(AtomicBool::new(false));
        let active = Arc::new(Mutex::new(active_preset));
        let worker_active = Arc::clone(&active);
        let watcher_tx = request.clone();
        let worker_shutdown = Arc::clone(&shutdown);
        let worker = thegn_core::thread_name::try_spawn_named("thegn-themes", move || {
            crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
            worker(
                request_rx,
                result_tx,
                waker,
                themes_dir,
                config_path,
                watcher_tx,
                WorkerState {
                    shutdown: worker_shutdown,
                    active: worker_active,
                },
            )
        });
        Self::from_worker_spawn(worker, request, results, shutdown, active)
    }

    fn from_worker_spawn(
        worker: std::io::Result<JoinHandle<()>>,
        request: mpsc::Sender<Work>,
        results: tokio_mpsc::UnboundedReceiver<ThemeStoreResult>,
        shutdown: Arc<AtomicBool>,
        active: Arc<Mutex<String>>,
    ) -> Self {
        match worker {
            Ok(worker) => Self::new_running(request, results, shutdown, active, worker),
            Err(error) => {
                tracing::warn!(target: "thegn::theme", error = %error, "theme store worker unavailable");
                drop(request);
                Self::new_degraded(results, shutdown, active)
            }
        }
    }

    fn new_running(
        request: mpsc::Sender<Work>,
        results: tokio_mpsc::UnboundedReceiver<ThemeStoreResult>,
        shutdown: Arc<AtomicBool>,
        active: Arc<Mutex<String>>,
        worker: JoinHandle<()>,
    ) -> Self {
        Self {
            request: Some(request),
            results,
            shutdown,
            active,
            worker: Some(worker),
        }
    }

    fn new_degraded(
        results: tokio_mpsc::UnboundedReceiver<ThemeStoreResult>,
        shutdown: Arc<AtomicBool>,
        active: Arc<Mutex<String>>,
    ) -> Self {
        Self {
            request: None,
            results,
            shutdown,
            active,
            worker: None,
        }
    }

    pub(crate) fn scan(&self) -> Result<(), String> {
        self.send(Request::Scan)
    }

    pub(crate) fn import(&self, path: PathBuf) -> Result<(), String> {
        self.send(Request::Import(path))
    }

    pub(crate) fn save(&self, theme: UserTheme) -> Result<(), String> {
        self.send(Request::Save(theme))
    }

    pub(crate) fn apply(
        &self,
        preset: String,
        theme: UserTheme,
        overrides: Option<Box<ThemeOverrides>>,
    ) -> Result<(), String> {
        self.set_active(&preset);
        self.send(Request::Apply {
            preset,
            theme,
            overrides,
        })
    }

    pub(crate) fn set_active(&self, preset: &str) {
        match self.active.lock() {
            Ok(mut active) => *active = preset.to_owned(),
            Err(error) => tracing::warn!(
                target: "thegn::theme",
                error = %error,
                "active theme selection unavailable; catalog scans will not pin a theme"
            ),
        }
    }

    pub(crate) fn try_recv(&mut self) -> Option<ThemeStoreResult> {
        self.results.try_recv().ok()
    }

    /// Await the worker's first off-loop scan before composing the first frame.
    /// The directory I/O remains on the background thread; startup merely
    /// yields until the configured user preset can be resolved correctly.
    pub(crate) async fn initial_catalog(&mut self) -> (Vec<UserTheme>, Vec<String>) {
        match self.results.recv().await {
            Some(ThemeStoreResult::Catalog { themes, warnings }) => (themes, warnings),
            Some(_) => (
                Vec::new(),
                vec!["theme store returned an unexpected startup result".into()],
            ),
            None => (
                Vec::new(),
                vec!["theme store stopped before its startup scan completed".into()],
            ),
        }
    }

    fn send(&self, request: Request) -> Result<(), String> {
        self.request
            .as_ref()
            .ok_or_else(|| "theme store worker is unavailable".to_string())?
            .send(Work::Request(Box::new(request)))
            .map_err(|_| "theme store worker is unavailable".to_string())
    }
}

impl Drop for ThemeStore {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(request) = &self.request {
            // best-effort: worker may already have exited; the flag alone ends it
            let _ = request.send(Work::Shutdown);
        }
        if let Some(worker) = self.worker.take() {
            // Shutdown completes after the current filesystem operation and
            // every user mutation accepted before Drop; watcher work is dropped.
            if worker.join().is_err() {
                tracing::warn!(target: "thegn::theme", "theme store worker panicked");
            }
        }
    }
}

fn worker(
    request_rx: mpsc::Receiver<Work>,
    result_tx: tokio_mpsc::UnboundedSender<ThemeStoreResult>,
    waker: Option<TerminalWaker>,
    themes_dir: PathBuf,
    config_path: PathBuf,
    watcher_tx: mpsc::Sender<Work>,
    state: WorkerState,
) {
    let WorkerState { shutdown, active } = state;
    let mut loaded: HashMap<String, [u8; 32]> = HashMap::new();
    if let Err(error) = std::fs::create_dir_all(&themes_dir) {
        tracing::warn!(target: "thegn::theme", error = %error, "theme directory unavailable");
    }
    let watcher_shutdown = Arc::clone(&shutdown);
    let watcher_result = RecommendedWatcher::new(
        move |result: notify::Result<Event>| {
            if watcher_shutdown.load(Ordering::Acquire) {
                return;
            }
            if result.is_ok_and(|event| {
                matches!(
                    event.kind,
                    EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
                )
            }) {
                let _ = watcher_tx.send(Work::Changed);
            }
        },
        crate::diff_watch::watcher_config(),
    );
    let mut watcher = match watcher_result {
        Ok(watcher) => Some(watcher),
        Err(error) => {
            tracing::warn!(target: "thegn::theme", error = %error, "theme watcher unavailable");
            None
        }
    };
    if let Some(w) = watcher.as_mut()
        && let Err(error) = w.watch(&themes_dir, RecursiveMode::NonRecursive)
    {
        tracing::warn!(target: "thegn::theme", error = %error, "theme directory watch unavailable");
    }

    publish_catalog(
        &themes_dir,
        &result_tx,
        waker.as_ref(),
        &active,
        &mut loaded,
    );
    'run: while let Ok(work) = request_rx.recv() {
        if shutdown.load(Ordering::Acquire) {
            finish_shutdown(
                Some(work),
                Vec::new(),
                &mut watcher,
                &request_rx,
                &themes_dir,
                &config_path,
                &result_tx,
                waker.as_ref(),
                &mut loaded,
            );
            break;
        }
        match work {
            Work::Changed => {
                // Only watcher notifications are coalesced. User requests are
                // queued for processing after the one catalog refresh so a
                // Save/Import/Apply can never disappear during debounce.
                let deadline = std::time::Instant::now() + Duration::from_millis(200);
                let mut deferred = Vec::new();
                while let Some(remaining) =
                    deadline.checked_duration_since(std::time::Instant::now())
                {
                    if shutdown.load(Ordering::Acquire) {
                        finish_shutdown(
                            None,
                            deferred,
                            &mut watcher,
                            &request_rx,
                            &themes_dir,
                            &config_path,
                            &result_tx,
                            waker.as_ref(),
                            &mut loaded,
                        );
                        break 'run;
                    }
                    match request_rx.recv_timeout(remaining) {
                        Ok(Work::Changed) => {}
                        Ok(Work::Shutdown) => {}
                        Ok(request) => deferred.push(request),
                        Err(mpsc::RecvTimeoutError::Timeout) => break,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                if shutdown.load(Ordering::Acquire) {
                    finish_shutdown(
                        None,
                        deferred,
                        &mut watcher,
                        &request_rx,
                        &themes_dir,
                        &config_path,
                        &result_tx,
                        waker.as_ref(),
                        &mut loaded,
                    );
                    break 'run;
                }
                publish_catalog(
                    &themes_dir,
                    &result_tx,
                    waker.as_ref(),
                    &active,
                    &mut loaded,
                );
                let mut deferred = deferred.into_iter();
                while let Some(request) = deferred.next() {
                    if shutdown.load(Ordering::Acquire) {
                        finish_shutdown(
                            Some(request),
                            deferred.collect(),
                            &mut watcher,
                            &request_rx,
                            &themes_dir,
                            &config_path,
                            &result_tx,
                            waker.as_ref(),
                            &mut loaded,
                        );
                        break 'run;
                    }
                    process_request(
                        request,
                        &themes_dir,
                        &config_path,
                        &result_tx,
                        waker.as_ref(),
                        Some(&active),
                        &mut loaded,
                    );
                }
            }
            Work::Request(request) => process_request(
                Work::Request(request),
                &themes_dir,
                &config_path,
                &result_tx,
                waker.as_ref(),
                Some(&active),
                &mut loaded,
            ),
            Work::Shutdown => {
                finish_shutdown(
                    None,
                    Vec::new(),
                    &mut watcher,
                    &request_rx,
                    &themes_dir,
                    &config_path,
                    &result_tx,
                    waker.as_ref(),
                    &mut loaded,
                );
                break;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_shutdown(
    first: Option<Work>,
    deferred: Vec<Work>,
    watcher: &mut Option<notify::RecommendedWatcher>,
    request_rx: &mpsc::Receiver<Work>,
    themes_dir: &Path,
    config_path: &Path,
    result_tx: &tokio_mpsc::UnboundedSender<ThemeStoreResult>,
    waker: Option<&TerminalWaker>,
    loaded: &mut HashMap<String, [u8; 32]>,
) {
    // Stop notifications before draining, so an event storm cannot keep the
    // queue nonempty. Accepted user mutations remain lossless through shutdown.
    drop(watcher.take());
    if let Some(work) = first {
        process_shutdown_work(work, themes_dir, config_path, result_tx, waker, loaded);
    }
    for work in deferred {
        process_shutdown_work(work, themes_dir, config_path, result_tx, waker, loaded);
    }
    while let Ok(work) = request_rx.try_recv() {
        process_shutdown_work(work, themes_dir, config_path, result_tx, waker, loaded);
    }
}

fn process_shutdown_work(
    work: Work,
    themes_dir: &Path,
    config_path: &Path,
    result_tx: &tokio_mpsc::UnboundedSender<ThemeStoreResult>,
    waker: Option<&TerminalWaker>,
    loaded: &mut HashMap<String, [u8; 32]>,
) {
    let Work::Request(request) = work else {
        return;
    };
    if matches!(request.as_ref(), Request::Scan) {
        return;
    }
    process_request(
        Work::Request(request),
        themes_dir,
        config_path,
        result_tx,
        waker,
        None,
        loaded,
    );
}

fn process_request(
    work: Work,
    themes_dir: &Path,
    config_path: &Path,
    result_tx: &tokio_mpsc::UnboundedSender<ThemeStoreResult>,
    waker: Option<&TerminalWaker>,
    active: Option<&Mutex<String>>,
    loaded: &mut HashMap<String, [u8; 32]>,
) {
    let Work::Request(request) = work else {
        return;
    };
    match *request {
        Request::Scan => {
            if let Some(active) = active {
                publish_catalog(themes_dir, result_tx, waker, active, loaded);
            }
        }
        Request::Import(path) => {
            let result = read_bounded(&path).and_then(|bytes| {
                thegn_core::theme_import::import_gogh(&bytes).map_err(|e| e.to_string())
            });
            publish(result_tx, waker, ThemeStoreResult::Imported(result));
        }
        Request::Save(theme) => {
            let (slug, expect) = match valid_slug(&theme.meta.name) {
                Ok(slug) => {
                    let expect = loaded
                        .get(&slug)
                        .map_or(SaveExpect::New, |hash| SaveExpect::Replace(*hash));
                    (Some(slug), expect)
                }
                Err(_) => (None, SaveExpect::New),
            };
            let result = write_theme_expect(themes_dir, &theme, expect).map(|hash| {
                if let Some(slug) = slug {
                    loaded.insert(slug, hash);
                }
                theme
            });
            publish(result_tx, waker, ThemeStoreResult::Saved(result));
        }
        Request::Apply {
            preset,
            theme,
            overrides,
        } => {
            let result = if thegn_core::theme_identity::is_builtin(&preset) {
                write_theme_selection(config_path, &preset, overrides.as_deref()).map(|_| theme)
            } else {
                let (themes, warnings) = scan_dir(themes_dir, Some(&preset));
                match thegn_core::theme_identity::ThemeCatalog::new(&themes).resolve_user(&preset) {
                    Ok(Some(current)) if current.id() == theme.id() => {
                        let current = current.clone();
                        if warnings.iter().any(|warning| {
                            warning.contains("ambiguous user theme ID")
                                && warning.contains(current.id().as_str())
                        }) {
                            Err(format!("theme selection `{preset}` is ambiguous"))
                        } else {
                            write_theme_selection(config_path, &preset, overrides.as_deref())
                                .map(|_| current)
                        }
                    }
                    Ok(Some(_)) => Err(format!(
                        "theme selection `{preset}` changed while applying; reopen the builder"
                    )),
                    Ok(None) => Err(format!("theme selection `{preset}` is no longer available")),
                    Err(_) => Err(format!("theme selection `{preset}` is ambiguous")),
                }
            };
            publish(result_tx, waker, ThemeStoreResult::Applied(result));
        }
    }
}

fn publish_catalog(
    dir: &Path,
    tx: &tokio_mpsc::UnboundedSender<ThemeStoreResult>,
    waker: Option<&TerminalWaker>,
    active: &Mutex<String>,
    loaded: &mut HashMap<String, [u8; 32]>,
) {
    let preset = match active.lock() {
        Ok(preset) => Some(preset.clone()),
        Err(error) => {
            tracing::warn!(
                target: "thegn::theme",
                error = %error,
                "active theme selection unavailable; catalog scan will not pin a theme"
            );
            None
        }
    };
    let (themes, warnings, hashes) = scan_dir_hashed(dir, preset.as_deref());
    *loaded = hashes;
    publish(tx, waker, ThemeStoreResult::Catalog { themes, warnings });
}

fn publish(
    tx: &tokio_mpsc::UnboundedSender<ThemeStoreResult>,
    waker: Option<&TerminalWaker>,
    result: ThemeStoreResult,
) {
    let _ = tx.send(result);
    if let Some(waker) = waker {
        let _ = waker.wake();
    }
}

/// Structured ambiguity facts from one scan, used for resolution decisions;
/// the human-readable warnings are diagnostics only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ThemeScanConflicts {
    /// Normalized legacy identities claimed by more than one scanned file.
    pub identities: BTreeSet<String>,
    /// Versioned IDs claimed by more than one scanned file.
    pub ids: BTreeSet<String>,
    /// File names of themes involved in a duplicate-ID conflict.
    pub id_files: BTreeSet<String>,
}

struct ScanResult {
    themes: Vec<UserTheme>,
    warnings: Vec<String>,
    hashes: HashMap<String, [u8; 32]>,
    conflicts: ThemeScanConflicts,
}

pub(crate) fn scan_dir(dir: &Path, active: Option<&str>) -> (Vec<UserTheme>, Vec<String>) {
    let result = scan_dir_full(dir, active);
    (result.themes, result.warnings)
}

pub(crate) fn scan_dir_with_conflicts(
    dir: &Path,
    active: Option<&str>,
) -> (Vec<UserTheme>, Vec<String>, ThemeScanConflicts) {
    let result = scan_dir_full(dir, active);
    (result.themes, result.warnings, result.conflicts)
}

pub(crate) fn scan_dir_hashed(
    dir: &Path,
    active: Option<&str>,
) -> (Vec<UserTheme>, Vec<String>, HashMap<String, [u8; 32]>) {
    let result = scan_dir_full(dir, active);
    (result.themes, result.warnings, result.hashes)
}

fn scan_dir_full(dir: &Path, active: Option<&str>) -> ScanResult {
    let mut themes = Vec::new();
    let mut warnings = Vec::new();
    let mut hashes = HashMap::new();
    let mut conflicts = ThemeScanConflicts::default();
    if let Err(e) = std::fs::create_dir_all(dir) {
        warnings.push(format!("theme directory unavailable: {e}"));
        return ScanResult {
            themes,
            warnings,
            hashes,
            conflicts,
        };
    }
    let active_id = active.and_then(thegn_core::theme_identity::ThemeId::parse);
    let pinned_id_paths = active_id
        .as_ref()
        .and_then(|id| find_theme_path_by_id(dir, id, &mut warnings));
    let pinned = active.and_then(|selection| {
        let slug = identity_slug(selection);
        (!slug.is_empty() && slug.len() <= 80 && !thegn_core::theme_identity::is_builtin(selection))
            .then(|| format!("{slug}.toml"))
    });
    let mut paths = bounded_theme_paths(dir, pinned.as_deref(), &mut warnings);
    if let Some(pinned_id_paths) = pinned_id_paths {
        for path in pinned_id_paths {
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
        paths.sort();
    }
    let mut exact = HashMap::<String, Vec<PathBuf>>::new();
    let mut normalized = HashMap::<String, Vec<PathBuf>>::new();
    let mut ids = HashMap::<thegn_core::theme_identity::ThemeId, Vec<PathBuf>>::new();
    for path in paths {
        match read_bounded(&path) {
            Ok(bytes) => match std::str::from_utf8(&bytes)
                .map_err(|_| "not UTF-8".to_string())
                .and_then(|text| UserTheme::from_toml(text).map_err(|e| e.to_string()))
            {
                Ok(theme) => {
                    let content_hash: [u8; 32] = Sha256::digest(&bytes).into();
                    exact
                        .entry(theme.meta.name.clone())
                        .or_default()
                        .push(path.clone());
                    let identity = identity_slug(&theme.meta.name);
                    ids.entry(theme.id()).or_default().push(path.clone());
                    normalized
                        .entry(identity.clone())
                        .or_default()
                        .push(path.clone());
                    if identity.is_empty() || identity.len() > 80 {
                        warnings.push(format!(
                            "{}: theme name has an empty or overlong storage identity",
                            path.display()
                        ));
                        continue;
                    }
                    if thegn_core::theme_identity::is_builtin(&theme.meta.name) {
                        warnings.push(format!(
                            "{}: user theme `{}` conflicts with a built-in preset identity",
                            path.display(),
                            theme.meta.name
                        ));
                        continue;
                    }
                    let expected = format!("{identity}.toml");
                    if path.file_name().and_then(|name| name.to_str()) != Some(expected.as_str()) {
                        warnings.push(format!(
                            "{}: filename does not match theme name `{}` (expected `{expected}`)",
                            path.display(),
                            theme.meta.name
                        ));
                        continue;
                    }
                    hashes.insert(identity, content_hash);
                    themes.push(theme);
                }
                Err(e) => warnings.push(format!("{}: {e}", path.display())),
            },
            Err(e) => warnings.push(format!("{}: {e}", path.display())),
        }
    }
    for (name, paths) in &exact {
        if paths.len() > 1 {
            conflicts.identities.insert(identity_slug(name));
            warnings.push(format!(
                "ambiguous user theme identity `{name}`; duplicate exact name in {}",
                display_paths(paths)
            ));
        }
    }
    for (name, paths) in &normalized {
        if paths.len() > 1 {
            conflicts.identities.insert(name.clone());
            warnings.push(format!(
                "ambiguous normalized user theme identity `{name}` in {}",
                display_paths(paths)
            ));
        }
    }
    for (id, paths) in &ids {
        if paths.len() > 1 {
            conflicts.ids.insert(id.as_str().to_owned());
            for path in paths {
                if let Some(filename) = path.file_name().and_then(|name| name.to_str()) {
                    conflicts.id_files.insert(filename.to_owned());
                }
            }
            warnings.push(format!(
                "ambiguous user theme ID `{id}` in {}",
                display_paths(paths)
            ));
        }
    }
    themes.retain(|theme| {
        let exact_count = exact.get(&theme.meta.name).map_or(0, Vec::len);
        let normalized_count = normalized
            .get(&identity_slug(&theme.meta.name))
            .map(Vec::len)
            .unwrap_or(0);
        exact_count <= 1 && normalized_count <= 1 && ids.get(&theme.id()).map_or(0, Vec::len) <= 1
    });
    hashes.retain(|slug, _| {
        themes
            .iter()
            .any(|theme| identity_slug(&theme.meta.name) == *slug)
    });
    themes.sort_by(|a, b| a.meta.name.cmp(&b.meta.name));
    warnings.sort();
    ScanResult {
        themes,
        warnings,
        hashes,
        conflicts,
    }
}

fn find_theme_path_by_id(
    dir: &Path,
    id: &thegn_core::theme_identity::ThemeId,
    warnings: &mut Vec<String>,
) -> Option<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            warnings.push(format!("theme directory could not be read: {error}"));
            return None;
        }
    };
    let mut matches = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("toml")
            || !entry.file_type().is_ok_and(|kind| kind.is_file())
        {
            continue;
        }
        let Ok(bytes) = read_bounded(&path) else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        if UserTheme::from_toml(text).is_ok_and(|theme| theme.id() == *id) {
            matches.push(path);
        }
    }
    if matches.len() > 1 {
        warnings.push(format!(
            "active theme ID `{id}` is ambiguous in {}",
            display_paths(&matches)
        ));
    }
    (!matches.is_empty()).then_some(matches)
}

fn display_paths(paths: &[PathBuf]) -> String {
    let mut paths = paths
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>();
    paths.sort();
    paths.join(", ")
}

fn bounded_theme_paths(
    dir: &Path,
    pinned: Option<&str>,
    warnings: &mut Vec<String>,
) -> Vec<PathBuf> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            warnings.push(format!("theme directory could not be read: {error}"));
            return Vec::new();
        }
    };
    // Keep only the lexically first bounded set of actual theme files. A
    // bounded max-heap avoids collecting/sorting an untrusted directory, while
    // examining every name makes the result independent of filesystem order
    // and prevents unrelated junk from consuming the theme-file allowance.
    let mut paths = BinaryHeap::with_capacity(MAX_THEME_FILES + 1);
    let mut pinned_path = None;
    let mut theme_file_count = 0usize;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                warnings.push(format!("theme directory entry could not be read: {error}"));
                continue;
            }
        };
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("toml") {
            continue;
        }
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(error) => {
                warnings.push(format!("{}: metadata unavailable: {error}", path.display()));
                continue;
            }
        };
        if !kind.is_file() {
            continue;
        }
        theme_file_count += 1;
        if pinned.is_some_and(|p| entry.file_name() == std::ffi::OsStr::new(p)) {
            pinned_path = Some(path);
            continue;
        }
        if paths.len() < MAX_THEME_FILES {
            paths.push(path);
        } else if paths.peek().is_some_and(|largest| path < *largest) {
            paths.pop();
            paths.push(path);
        }
    }
    if theme_file_count > MAX_THEME_FILES {
        let pin_note = pinned_path
            .as_ref()
            .and_then(|path| path.file_name())
            .and_then(|name| name.to_str())
            .map(|name| format!(" plus the selected theme `{name}`"))
            .unwrap_or_default();
        warnings.push(format!(
            "theme directory contains {theme_file_count} theme files; loading the first {MAX_THEME_FILES} by name{pin_note}"
        ));
    }
    let mut paths = paths.into_vec();
    if let Some(path) = pinned_path {
        paths.push(path);
    }
    paths.sort();
    paths
}

pub(crate) fn read_bounded(path: &Path) -> Result<Vec<u8>, String> {
    let mut file = crate::platform::open_nofollow(path).map_err(|e| e.to_string())?;
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.file_type().is_file() {
        return Err("theme source is not a regular file".into());
    }
    let size = usize::try_from(metadata.len()).unwrap_or(usize::MAX);
    if size > MAX_THEME_FILE_BYTES {
        return Err(format!(
            "theme file is {size} bytes; maximum is {MAX_THEME_FILE_BYTES}"
        ));
    }
    let mut bytes = Vec::with_capacity(size.min(MAX_THEME_FILE_BYTES + 1));
    Read::by_ref(&mut file)
        .take((MAX_THEME_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > MAX_THEME_FILE_BYTES {
        return Err(format!(
            "theme file exceeds {MAX_THEME_FILE_BYTES} bytes while reading"
        ));
    }
    Ok(bytes)
}

pub(crate) fn identity_slug(name: &str) -> String {
    thegn_core::theme_identity::identity(name)
}

fn valid_slug(name: &str) -> Result<String, String> {
    let slug = identity_slug(name);
    if slug.is_empty() || slug.len() > 80 {
        return Err("theme name must produce a non-empty slug of at most 80 characters".into());
    }
    Ok(slug)
}

/// Refuse a save whose identity another theme file already claims (THE-511): a file other than `destination`
/// whose embedded name equals `name` exactly, or slugs to `slug`, would make the next catalog scan drop both.
fn ensure_identity_unclaimed(
    dir: &Path,
    destination: &Path,
    name: &str,
    slug: &str,
) -> Result<(), String> {
    let mut warnings = Vec::new();
    let paths = bounded_theme_paths(
        dir,
        destination.file_name().and_then(|name| name.to_str()),
        &mut warnings,
    );
    if let Some(warning) = warnings
        .iter()
        .find(|warning| warning.starts_with("theme directory could not be read"))
    {
        return Err(format!(
            "cannot verify theme identities in {}: {warning}; nothing was written",
            dir.display()
        ));
    }
    for path in paths {
        if path == destination {
            continue;
        }
        let Ok(bytes) = read_bounded(&path) else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        let Ok(other) = UserTheme::from_toml(text) else {
            continue;
        };
        if thegn_core::theme_identity::matches(&other.meta.name, name)
            || identity_slug(&other.meta.name) == slug
        {
            return Err(format!(
                "theme name `{name}` is already claimed by `{}`; rename or remove that file first (nothing was written)",
                path.display()
            ));
        }
    }
    Ok(())
}

pub(crate) fn write_theme(dir: &Path, theme: &UserTheme) -> Result<(), String> {
    write_theme_expect(dir, theme, SaveExpect::New).map(|_| ())
}

pub(crate) fn write_theme_expect(
    dir: &Path,
    theme: &UserTheme,
    expect: SaveExpect,
) -> Result<[u8; 32], String> {
    theme.validate().map_err(|e| e.to_string())?;
    if thegn_core::theme_identity::is_builtin(&theme.meta.name) {
        return Err(format!(
            "theme name `{}` is reserved by a built-in preset",
            theme.meta.name
        ));
    }
    let slug = valid_slug(&theme.meta.name)?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let destination = dir.join(format!("{slug}.toml"));
    ensure_identity_unclaimed(dir, &destination, &theme.meta.name, &slug)?;
    match read_bounded(&destination) {
        Ok(bytes) => {
            let existing = UserTheme::from_toml(
                std::str::from_utf8(&bytes).map_err(|_| "existing theme is not UTF-8")?,
            )
            .map_err(|error| format!("existing theme identity is ambiguous: {error}"))?;
            if existing.meta.name != theme.meta.name {
                return Err(format!(
                    "theme filename collision: `{}` already belongs to `{}`",
                    destination.display(),
                    existing.meta.name
                ));
            }
            if existing.id() != theme.id() {
                return Err(format!(
                    "theme `{}` ID does not match the stored theme; it was not overwritten",
                    theme.meta.name
                ));
            }
        }
        Err(_) if !destination.exists() => {}
        Err(error) => return Err(format!("cannot verify existing theme identity: {error}")),
    }
    let text = theme.to_toml().map_err(|e| e.to_string())?;
    let bytes = text.as_bytes();
    match expect {
        SaveExpect::New => match publish_new(&destination, bytes) {
            Ok(()) => {}
            Err(error) if error == "already exists" => {
                return Err(format!(
                    "theme `{}` already exists on disk; it was not overwritten",
                    theme.meta.name
                ));
            }
            Err(error) => return Err(error),
        },
        SaveExpect::Replace(expected) => {
            let existing = match read_bounded(&destination) {
                Ok(bytes) => bytes,
                Err(_) => {
                    return match std::fs::symlink_metadata(&destination) {
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(format!(
                            "theme `{}` was removed on disk since it was loaded; nothing was written",
                            theme.meta.name
                        )),
                        _ => Err(format!(
                            "cannot verify theme `{}` on disk; nothing was written",
                            theme.meta.name
                        )),
                    };
                }
            };
            let actual: [u8; 32] = Sha256::digest(&existing).into();
            if actual != expected {
                return Err(format!(
                    "theme `{}` changed on disk since it was loaded; reopen the theme builder to reload it (nothing was written)",
                    theme.meta.name
                ));
            }
            atomic_write(&destination, bytes, None)?;
        }
    }
    Ok(Sha256::digest(bytes).into())
}

pub(crate) fn write_theme_selection(
    path: &Path,
    preset: &str,
    overrides: Option<&ThemeOverrides>,
) -> Result<(), String> {
    use toml_edit::{DocumentMut, Item, Table, value};
    let expected = match thegn_core::fsperm::open_regular_file_nofollow(path) {
        Ok(mut file) => {
            let metadata = file
                .metadata()
                .map_err(|e| format!("inspect {}: {e}", path.display()))?;
            if !thegn_core::fsperm::owned_by_current_user(&metadata) {
                return Err("config file is not owned by the current user".into());
            }
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)
                .map_err(|e| format!("read {}: {e}", path.display()))?;
            Some(bytes)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    let text = expected
        .as_deref()
        .map(std::str::from_utf8)
        .transpose()
        .map_err(|e| format!("config is not UTF-8: {e}"))?
        .unwrap_or("");
    let mut doc = text
        .parse::<DocumentMut>()
        .map_err(|e| format!("parse {}: {e}", path.display()))?;
    let root = doc.as_table_mut();
    let theme_table = root
        .entry("theme")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_mut()
        .ok_or_else(|| "[theme] is not a table".to_string())?;
    theme_table.insert("preset", value(preset));
    let Some(overrides) = overrides else {
        return thegn_core::config_write::write_document_fenced(path, &doc, expected.as_deref())
            .map_err(|e| e.to_string());
    };
    if let Some(accent) = &overrides.accent {
        theme_table.insert("accent", value(accent));
    }
    if let Some(focus) = &overrides.focus_border {
        theme_table.insert("focus_border", value(focus));
    }
    let insert_colors = |colors: &mut Table| {
        for (key, val) in [
            ("bg0", &overrides.colors.bg0),
            ("bg1", &overrides.colors.bg1),
            ("panel", &overrides.colors.panel),
            ("panel2", &overrides.colors.panel2),
            ("raise", &overrides.colors.raise),
            ("border", &overrides.colors.border),
            ("text", &overrides.colors.text),
            ("dim", &overrides.colors.dim),
            ("faint", &overrides.colors.faint),
            ("ghost", &overrides.colors.ghost),
        ] {
            if let Some(val) = val {
                colors.insert(key, value(val));
            }
        }
    };
    if overrides.colors.bg0.is_some()
        || overrides.colors.bg1.is_some()
        || overrides.colors.panel.is_some()
        || overrides.colors.panel2.is_some()
        || overrides.colors.raise.is_some()
        || overrides.colors.border.is_some()
        || overrides.colors.text.is_some()
        || overrides.colors.dim.is_some()
        || overrides.colors.faint.is_some()
        || overrides.colors.ghost.is_some()
    {
        let colors = theme_table
            .entry("colors")
            .or_insert_with(|| Item::Table(Table::new()))
            .as_table_mut()
            .ok_or_else(|| "[theme.colors] is not a table".to_string())?;
        insert_colors(colors);
    }
    let hue_values = [
        ("teal", &overrides.hues.teal),
        ("magenta", &overrides.hues.magenta),
        ("purple", &overrides.hues.purple),
        ("green", &overrides.hues.green),
        ("amber", &overrides.hues.amber),
        ("red", &overrides.hues.red),
        ("blue", &overrides.hues.blue),
        ("orange", &overrides.hues.orange),
    ];
    if hue_values.iter().any(|(_, value)| value.is_some()) {
        let hues = theme_table
            .entry("hues")
            .or_insert_with(|| Item::Table(Table::new()))
            .as_table_mut()
            .ok_or_else(|| "[theme.hues] is not a table".to_string())?;
        for (key, val) in hue_values {
            if let Some(val) = val {
                hues.insert(key, value(val));
            }
        }
    }
    thegn_core::config_write::write_document_fenced(path, &doc, expected.as_deref())
        .map_err(|e| e.to_string())
}

struct PendingTemp(Option<PathBuf>);

impl Drop for PendingTemp {
    fn drop(&mut self) {
        // best-effort: a failed atomic write must not strand its private temp.
        if let Some(path) = &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn publish_new(destination: &Path, bytes: &[u8]) -> Result<(), String> {
    publish_new_with(destination, bytes, |from: &Path, to: &Path| {
        std::fs::hard_link(from, to)
    })
}

fn publish_new_with<F>(destination: &Path, bytes: &[u8], hard_link: F) -> Result<(), String>
where
    F: FnOnce(&Path, &Path) -> std::io::Result<()>,
{
    let (pending, mut file) = create_private_temp(destination)?;
    file.write_all(bytes).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    drop(file);
    let temporary = pending.0.as_ref().expect("temporary path");
    match hard_link(temporary, destination) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err("already exists".into());
        }
        Err(error) if hard_link_unavailable(&error) => {
            let mut destination_file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(destination)
                .map_err(|fallback_error| {
                    if fallback_error.kind() == std::io::ErrorKind::AlreadyExists {
                        "already exists".to_string()
                    } else {
                        fallback_error.to_string()
                    }
                })?;
            if let Err(error) = destination_file.write_all(bytes) {
                if let Err(cleanup_error) = std::fs::remove_file(destination) {
                    tracing::debug!(%cleanup_error, "could not remove incomplete theme after fallback write failure");
                }
                return Err(error.to_string());
            }
            if let Err(error) = destination_file.sync_all() {
                if let Err(cleanup_error) = std::fs::remove_file(destination) {
                    tracing::debug!(%cleanup_error, "could not remove unsynced theme after fallback sync failure");
                }
                return Err(error.to_string());
            }
        }
        Err(error) => return Err(error.to_string()),
    }
    // Publication succeeded; a failed cleanup must not turn it into a save failure.
    if let Err(error) = std::fs::remove_file(temporary) {
        tracing::debug!(%error, "published theme but could not remove its private temporary file");
    }
    // PendingTemp retries cleanup best-effort when it is dropped.
    Ok(())
}

fn hard_link_unavailable(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::Unsupported
            | std::io::ErrorKind::PermissionDenied
            | std::io::ErrorKind::CrossesDevices
    )
}

fn create_private_temp(destination: &Path) -> Result<(PendingTemp, std::fs::File), String> {
    let parent = destination.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let base = destination
        .file_name()
        .ok_or_else(|| "write destination has no file name".to_string())?;
    let mut opened = None;
    for _ in 0..128 {
        let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let mut name = base.to_os_string();
        name.push(format!(".tmp.{}.{sequence}", std::process::id()));
        let path = parent.join(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => {
                opened = Some((path, file));
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    let (temporary, file) = opened
        .ok_or_else(|| "could not allocate a unique temporary file for atomic write".to_string())?;
    Ok((PendingTemp(Some(temporary)), file))
}

fn atomic_write(
    destination: &Path,
    bytes: &[u8],
    permissions: Option<std::fs::Permissions>,
) -> Result<(), String> {
    let (mut pending, mut file) = create_private_temp(destination)?;
    file.write_all(bytes).map_err(|e| e.to_string())?;
    if let Some(permissions) = permissions {
        file.set_permissions(permissions)
            .map_err(|e| e.to_string())?;
    }
    file.sync_all().map_err(|e| e.to_string())?;
    drop(file);
    std::fs::rename(pending.0.as_ref().expect("temporary path"), destination)
        .map_err(|e| e.to_string())?;
    pending.0 = None;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    fn temp_dir(label: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("thegn-theme-{label}-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn private_temp_dir() -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(temp.path()).unwrap();
        temp
    }

    fn theme(name: &str) -> UserTheme {
        let cfg = thegn_core::config::Config::default();
        UserTheme::from_palette(name, &cfg.palette())
    }

    #[test]
    fn selection_and_token_edit_preserve_comments_and_existing_overrides() {
        let dir = temp_dir("config");
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "# keep this comment\n[theme]\npreset = \"prism\"\n[theme.colors]\n# keep bg0\nbg0 = \"#010203\"\n",
        )
        .unwrap();

        write_theme_selection(&path, "storm", None).unwrap();
        let selected = std::fs::read_to_string(&path).unwrap();
        assert!(selected.contains("# keep this comment"));
        assert!(selected.contains("preset = \"storm\""));
        assert!(selected.contains("bg0 = \"#010203\""));

        write_theme_selection(&path, "local-paper", None).unwrap();
        let user_selected = std::fs::read_to_string(&path).unwrap();
        assert!(user_selected.contains("preset = \"local-paper\""));
        assert!(!user_selected.contains("text = \"#"));

        let mut overrides = ThemeOverrides::default();
        overrides.colors.text = Some("#abcdef".into());
        write_theme_selection(&path, "local-paper", Some(&overrides)).unwrap();
        let edited = std::fs::read_to_string(&path).unwrap();
        assert!(edited.contains("preset = \"local-paper\""));
        assert!(edited.contains("text = \"#abcdef\""));
        assert!(edited.contains("bg0 = \"#010203\""));
        assert!(edited.contains("# keep bg0"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn watcher_debounce_preserves_save_import_and_apply_results() {
        let dir = temp_dir("worker");
        let themes_dir = dir.join("themes");
        let import_path = dir.join("import.yml");
        let mut gogh = String::from(
            "name: imported\nbackground: '#101010'\nforeground: '#f0f0f0'\ncursor: '#00ff00'\n",
        );
        for index in 1..=16 {
            writeln!(gogh, "color_{index:02}: '#010101'").expect("writing to String cannot fail");
        }
        std::fs::write(&import_path, gogh).unwrap();
        let config_path = dir.join("config.toml");
        std::fs::write(&config_path, "[theme]\npreset = \"prism\"\n").unwrap();
        let (request_tx, request_rx) = mpsc::channel();
        let (watcher_tx, _watcher_rx) = mpsc::channel();
        let (result_tx, mut result_rx) = tokio_mpsc::unbounded_channel();
        let shutdown = Arc::new(AtomicBool::new(false));
        let worker_shutdown = Arc::clone(&shutdown);
        let saved = theme("saved");
        let applied = theme("applied");
        let worker = std::thread::spawn(move || {
            worker(
                request_rx,
                result_tx,
                None,
                themes_dir,
                config_path,
                watcher_tx,
                WorkerState {
                    shutdown: worker_shutdown,
                    active: Arc::new(Mutex::new(String::new())),
                },
            );
        });
        request_tx.send(Work::Changed).unwrap();
        request_tx
            .send(Work::Request(Box::new(Request::Save(saved))))
            .unwrap();
        request_tx
            .send(Work::Request(Box::new(Request::Import(import_path))))
            .unwrap();
        request_tx
            .send(Work::Request(Box::new(Request::Apply {
                preset: "prism".into(),
                theme: applied,
                overrides: None,
            })))
            .unwrap();
        drop(request_tx);
        worker.join().unwrap();

        let mut imported = 0;
        let mut saved = 0;
        let mut applied = 0;
        while let Ok(result) = result_rx.try_recv() {
            match result {
                ThemeStoreResult::Imported(Ok(_)) => imported += 1,
                ThemeStoreResult::Saved(Ok(_)) => saved += 1,
                ThemeStoreResult::Applied(Ok(_)) => applied += 1,
                _ => {}
            }
        }
        assert_eq!((imported, saved, applied), (1, 1, 1));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn watcher_generation_and_id_apply_survive_a_concurrent_rename() {
        let dir = temp_dir("watcher-rename-generation");
        let themes_dir = dir.join("themes");
        std::fs::create_dir_all(&themes_dir).unwrap();
        let prepublication = theme("before");
        write_theme(&themes_dir, &prepublication).unwrap();
        let config_path = dir.join("config.toml");
        std::fs::write(&config_path, "[theme]\npreset = \"prism\"\n").unwrap();
        let mut store = ThemeStore::start(
            None,
            themes_dir.clone(),
            config_path.clone(),
            "prism".into(),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let _initial = runtime.block_on(store.initial_catalog());

        crate::theme_rename::rename_theme(&themes_dir, "before", "after", Some("prism")).unwrap();
        store.scan().unwrap();
        let (published, _) = runtime.block_on(store.initial_catalog());
        let renamed = published.into_iter().next().unwrap();
        assert_eq!(renamed.meta.name, "after");
        store
            .apply(prepublication.id().to_string(), prepublication, None)
            .unwrap();
        let applied = runtime.block_on(async {
            loop {
                match store.results.recv().await {
                    Some(ThemeStoreResult::Applied(result)) => break result.unwrap(),
                    Some(ThemeStoreResult::Catalog { .. }) => {}
                    _ => panic!("expected apply result"),
                }
            }
        });
        assert_eq!(applied.meta.name, "after");
        let palette = thegn_core::theme_resolve::palette_with_catalog(
            applied.id().as_str(),
            std::slice::from_ref(&applied),
            &Default::default(),
            &Default::default(),
            "#6ee7d8",
            "#6ee7d8",
        );
        assert_eq!(palette, applied.palette().unwrap());
        let config = std::fs::read_to_string(&config_path).unwrap();
        assert!(config.contains(&applied.id().to_string()));
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn valid_builtin_collision_is_reported_with_path_and_name() {
        let dir = temp_dir("collision");
        let path = dir.join("shadow.toml");
        std::fs::write(
            &path,
            theme(thegn_core::theme::PRESETS[0]).to_toml().unwrap(),
        )
        .unwrap();
        let (_, warnings) = scan_dir(&dir, None);
        assert!(warnings.iter().any(|warning| {
            warning.contains(path.to_string_lossy().as_ref())
                && warning.contains(thegn_core::theme::PRESETS[0])
        }));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_slug_collision_preserves_the_existing_theme() {
        let dir = temp_dir("save-collision");
        let first = theme("Night/Sky");
        write_theme(&dir, &first).unwrap();
        let path = dir.join(format!(
            "{}.toml",
            thegn_core::util::slugify(&first.meta.name)
        ));
        let before = std::fs::read(&path).unwrap();
        let error = write_theme(&dir, &theme("Night-Sky")).unwrap_err();
        assert!(error.contains("filename collision"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn scan_rejects_filename_mismatch_and_duplicate_exact_identity() {
        let dir = temp_dir("identity-scan");
        let duplicate = theme("shared").to_toml().unwrap();
        std::fs::write(dir.join("shared.toml"), &duplicate).unwrap();
        std::fs::write(dir.join("other.toml"), &duplicate).unwrap();
        let (themes, warnings) = scan_dir(&dir, None);
        assert!(themes.is_empty(), "ambiguous theme must not enter catalog");
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("filename does not match"))
        );
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("ambiguous user theme identity"))
        );
        let duplicate_warning = warnings
            .iter()
            .find(|warning| warning.contains("ambiguous user theme identity"))
            .unwrap();
        assert!(
            duplicate_warning.contains("shared.toml"),
            "{duplicate_warning}"
        );
        assert!(
            duplicate_warning.contains("other.toml"),
            "{duplicate_warning}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn scan_rejects_normalized_name_collisions() {
        let dir = temp_dir("normalized-scan");
        for (filename, name) in [("one.toml", "Night-Sky"), ("two.toml", "night_sky")] {
            let candidate = theme(name);
            let path = dir.join(filename);
            std::fs::write(path, candidate.to_toml().unwrap()).unwrap();
        }
        let (themes, warnings) = scan_dir(&dir, None);
        assert!(themes.is_empty(), "normalized duplicates must not resolve");
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("ambiguous normalized user theme identity"))
        );
        let collision_warning = warnings
            .iter()
            .find(|warning| warning.contains("ambiguous normalized user theme identity"))
            .unwrap();
        assert!(
            collision_warning.contains("one.toml"),
            "{collision_warning}"
        );
        assert!(
            collision_warning.contains("two.toml"),
            "{collision_warning}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn scan_rejects_nfc_nfd_name_collisions() {
        let dir = temp_dir("normalized-scan-nfc");
        for (filename, name) in [("caf.toml", "Café"), ("legacy-cafe.toml", "Cafe\u{301}")] {
            let candidate = theme(name);
            let path = dir.join(filename);
            std::fs::write(path, candidate.to_toml().unwrap()).unwrap();
        }
        let (themes, warnings) = scan_dir(&dir, None);
        assert!(themes.is_empty(), "normalized duplicates must not resolve");
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("ambiguous normalized user theme identity"))
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_nfc_and_nfd_names_claim_one_identity() {
        let dir = temp_dir("normalized-save");
        std::fs::write(
            dir.join("cafe.toml"),
            theme("Cafe\u{301}").to_toml().unwrap(),
        )
        .unwrap();
        let error = write_theme(&dir, &theme("Café")).unwrap_err();
        assert!(error.contains("already claimed"), "{error}");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn precomposed_name_round_trips_unchanged() {
        let dir = temp_dir("normalized-round-trip");
        let name = "Café";
        write_theme(&dir, &theme(name)).unwrap();
        let (themes, warnings) = scan_dir(&dir, None);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(themes.len(), 1);
        assert_eq!(themes[0].meta.name, name);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn normalized_slug_cap_is_measured_after_nfc() {
        let dir = temp_dir("normalized-cap");
        let name = format!("{}e\u{301}", "x".repeat(80));
        write_theme(&dir, &theme(&name)).unwrap();
        assert!(dir.join(format!("{}.toml", "x".repeat(80))).is_file());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_refuses_reserved_builtin_name() {
        let dir = temp_dir("reserved-name");
        let error = write_theme(&dir, &theme(thegn_core::theme::PRESETS[0])).unwrap_err();
        assert!(error.contains("reserved by a built-in"), "{error}");
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unicode_slug_collision_preserves_the_first_theme() {
        let dir = temp_dir("unicode-collision");
        let first = theme("Café");
        write_theme(&dir, &first).unwrap();
        let before = std::fs::read(dir.join("caf.toml")).unwrap();
        let error = write_theme(&dir, &theme("Cafè")).unwrap_err();
        assert!(error.contains("filename collision"), "{error}");
        assert_eq!(std::fs::read(dir.join("caf.toml")).unwrap(), before);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn save_rejects_empty_and_overlong_storage_names() {
        let dir = temp_dir("invalid-name");
        let empty = write_theme(&dir, &theme(" ")).unwrap_err();
        assert!(empty.contains("must not be empty"), "{empty}");
        let overlong = write_theme(&dir, &theme(&"x".repeat(81))).unwrap_err();
        assert!(overlong.contains("80 characters"), "{overlong}");
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn catalog_filters_junk_before_applying_the_theme_file_cap() {
        let dir = temp_dir("bounded-catalog");
        for index in 0..300 {
            std::fs::write(dir.join(format!("{index:03}-junk.txt")), b"junk").unwrap();
        }
        std::fs::write(
            dir.join("still-visible.toml"),
            theme("still-visible").to_toml().unwrap(),
        )
        .unwrap();

        let (themes, warnings) = scan_dir(&dir, None);
        assert_eq!(
            themes
                .iter()
                .map(|theme| theme.meta.name.as_str())
                .collect::<Vec<_>>(),
            ["still-visible"]
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn catalog_cap_never_hides_the_selected_theme() {
        let temp = private_temp_dir();
        let dir = temp.path().join("themes");
        std::fs::create_dir_all(&dir).unwrap();
        for index in 0..=256 {
            let candidate = theme(&format!("t{index:03}"));
            std::fs::write(
                dir.join(format!("t{index:03}.toml")),
                candidate.to_toml().unwrap(),
            )
            .unwrap();
        }
        let selected = theme("zz-selected");
        std::fs::write(dir.join("zz-selected.toml"), selected.to_toml().unwrap()).unwrap();

        let (themes, warnings) = scan_dir(&dir, Some("zz-selected"));
        assert_eq!(themes.len(), 257);
        assert!(themes.iter().any(|item| item.meta.name == "zz-selected"));
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("zz-selected.toml"))
        );

        let (themes, _) = scan_dir(&dir, None);
        assert!(!themes.iter().any(|item| item.meta.name == "zz-selected"));
    }

    #[test]
    fn pinned_theme_still_obeys_identity_checks() {
        let temp = private_temp_dir();
        let dir = temp.path().join("themes");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("zz-selected.toml"),
            theme("different-name").to_toml().unwrap(),
        )
        .unwrap();

        let (themes, warnings) = scan_dir(&dir, Some("zz-selected"));
        assert!(themes.is_empty());
        assert!(warnings.iter().any(|warning| {
            warning.contains("filename does not match") && warning.contains("zz-selected.toml")
        }));
    }

    #[test]
    fn store_scan_uses_the_active_preset() {
        let temp = private_temp_dir();
        let themes = temp.path().join("themes");
        std::fs::create_dir_all(&themes).unwrap();
        for index in 0..=256 {
            let candidate = theme(&format!("t{index:03}"));
            std::fs::write(
                themes.join(format!("t{index:03}.toml")),
                candidate.to_toml().unwrap(),
            )
            .unwrap();
        }
        let selected = theme("zz-selected");
        std::fs::write(themes.join("zz-selected.toml"), selected.to_toml().unwrap()).unwrap();
        let other = theme("zz-other");
        std::fs::write(themes.join("zz-other.toml"), other.to_toml().unwrap()).unwrap();
        let mut store = ThemeStore::start(
            None,
            themes,
            temp.path().join("config.toml"),
            "zz-selected".into(),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (catalog, _) = runtime.block_on(store.initial_catalog());
        assert!(catalog.iter().any(|item| item.meta.name == "zz-selected"));

        store.set_active("zz-other");
        store.scan().unwrap();
        let (catalog, _) = runtime.block_on(store.initial_catalog());
        assert!(catalog.len() >= 256);
        assert!(catalog.iter().any(|item| item.meta.name == "zz-other"));
        assert!(!catalog.iter().any(|item| item.meta.name == "zz-selected"));
    }

    #[test]
    fn atomic_theme_and_config_writes_ignore_predictable_temp_symlinks() {
        let dir = temp_dir("temp-symlinks");
        let victim = dir.join("victim");
        std::fs::write(&victim, b"do not replace").unwrap();

        let saved = theme("paper");
        let old_theme_temp = dir.join("paper.toml.tmp");
        if crate::platform::symlink_file_for_test(&victim, &old_theme_temp).is_err() {
            let _ = std::fs::remove_dir_all(dir);
            return;
        }
        write_theme(&dir, &saved).unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"do not replace");
        assert!(
            std::fs::symlink_metadata(&old_theme_temp)
                .unwrap()
                .file_type()
                .is_symlink()
        );

        let config = dir.join("config.toml");
        std::fs::write(&config, "[theme]\npreset = \"prism\"\n").unwrap();
        let mut permissions = std::fs::metadata(&config).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&config, permissions).unwrap();
        let old_config_temp = config.with_extension("toml.tmp");
        crate::platform::symlink_file_for_test(&victim, &old_config_temp).unwrap();
        write_theme_selection(&config, "storm", None).unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"do not replace");
        assert!(
            std::fs::symlink_metadata(&old_config_temp)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(std::fs::metadata(&config).unwrap().permissions().readonly());
        assert!(
            std::fs::read_to_string(&config)
                .unwrap()
                .contains("preset = \"storm\"")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn catalog_cap_pins_the_selected_theme_by_id() {
        let temp = private_temp_dir();
        let dir = temp.path().join("themes");
        std::fs::create_dir_all(&dir).unwrap();
        for index in 0..=256 {
            let candidate = theme(&format!("t{index:03}"));
            std::fs::write(
                dir.join(format!("t{index:03}.toml")),
                candidate.to_toml().unwrap(),
            )
            .unwrap();
        }
        let selected = theme("zz-selected");
        let selected_id = selected.id().to_string();
        std::fs::write(dir.join("zz-selected.toml"), selected.to_toml().unwrap()).unwrap();

        let (themes, warnings) = scan_dir(&dir, Some(&selected_id));

        assert_eq!(themes.len(), 257);
        assert!(
            themes
                .iter()
                .any(|item| item.id().to_string() == selected_id)
        );
        assert!(warnings.iter().any(|warning| warning.contains("first 256")));
    }

    #[test]
    fn active_id_claimed_again_beyond_the_catalog_cap_is_quarantined() {
        let temp = private_temp_dir();
        let dir = temp.path().join("themes");
        std::fs::create_dir_all(&dir).unwrap();
        for index in 0..MAX_THEME_FILES {
            let candidate = theme(&format!("a-{index:03}"));
            std::fs::write(
                dir.join(format!("a-{index:03}.toml")),
                candidate.to_toml().unwrap(),
            )
            .unwrap();
        }
        let selected = theme("zz-selected");
        let mut claimant = theme("zzz-claimant");
        claimant.meta.id = selected.meta.id.clone();
        std::fs::write(dir.join("zz-selected.toml"), selected.to_toml().unwrap()).unwrap();
        std::fs::write(dir.join("zzz-claimant.toml"), claimant.to_toml().unwrap()).unwrap();

        let id = selected.id().to_string();
        let (themes, warnings) = scan_dir(&dir, Some(&id));
        assert!(!themes.iter().any(|theme| theme.id().to_string() == id));
        assert!(warnings.iter().any(|warning| {
            warning.contains("ambiguous user theme ID") && warning.contains(&id)
        }));
    }

    #[test]
    fn bounded_reader_rejects_a_final_component_symlink() {
        let dir = temp_dir("read-symlink");
        let target = dir.join("target.toml");
        let link = dir.join("link.toml");
        std::fs::write(&target, theme("target").to_toml().unwrap()).unwrap();
        if crate::platform::symlink_file_for_test(&target, &link).is_ok() {
            assert!(read_bounded(&link).is_err());
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bounded_reader_rejects_a_fifo_without_blocking() {
        let dir = temp_dir("read-fifo");
        let fifo = dir.join("blocking.toml");
        if !crate::platform::test_fifo_supported() {
            let _ = std::fs::remove_dir_all(dir);
            return;
        }
        crate::platform::test_fifo(&fifo).unwrap();

        assert!(read_bounded(&fifo).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn disconnected_worker_requests_return_an_error() {
        let (request, request_rx) = mpsc::channel();
        drop(request_rx);
        let (_result_tx, results) = tokio_mpsc::unbounded_channel();
        let store = ThemeStore {
            request: Some(request),
            results,
            shutdown: Arc::new(AtomicBool::new(false)),
            active: Arc::new(Mutex::new(String::new())),
            worker: None,
        };

        assert_eq!(
            store.save(theme("unavailable")).unwrap_err(),
            "theme store worker is unavailable"
        );
    }

    fn drop_with_timeout(store: ThemeStore) {
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::spawn(move || {
            drop(store);
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("theme store did not stop within three seconds");
    }

    #[test]
    fn dropping_store_joins_worker_and_releases_watcher() {
        let dir = temp_dir("drop-joins");
        for cycle in 0..8 {
            let themes = dir.join(format!("themes-{cycle}"));
            let store = ThemeStore::start(None, themes, dir.join("config.toml"), String::new());
            let probe = store.request.clone().unwrap();
            drop_with_timeout(store);
            // The worker owns the only receiver; a failed send proves it exited.
            assert!(probe.send(Work::Changed).is_err());
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn shutdown_discards_a_large_watcher_backlog() {
        let dir = temp_dir("drop-backlog");
        let themes = dir.join("themes");
        let store = ThemeStore::start(None, themes, dir.join("config.toml"), String::new());
        for _ in 0..50_000 {
            store.request.as_ref().unwrap().send(Work::Changed).unwrap();
        }
        drop_with_timeout(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn accepted_save_is_written_before_shutdown_returns() {
        let dir = temp_dir("drop-save");
        let themes = dir.join("themes");
        let store = ThemeStore::start(None, themes.clone(), dir.join("config.toml"), String::new());
        store.save(theme("saved-at-shutdown")).unwrap();
        drop_with_timeout(store);
        assert!(themes.join("saved-at-shutdown.toml").is_file());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn failed_worker_start_degrades_without_hanging_startup_catalog() {
        let (request, _request_rx) = mpsc::channel();
        let (result_tx, results) = tokio_mpsc::unbounded_channel();
        drop(result_tx);
        let store = ThemeStore::from_worker_spawn(
            Err(std::io::Error::other("simulated spawn failure")),
            request,
            results,
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(String::new())),
        );
        assert_eq!(
            store.save(theme("unavailable")).unwrap_err(),
            "theme store worker is unavailable"
        );

        let mut store = store;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (themes, warnings) = runtime.block_on(store.initial_catalog());
        assert!(themes.is_empty());
        assert!(warnings.iter().any(|warning| warning.contains("stopped")));
    }

    #[test]
    fn theme_cas_new_save_never_replaces_an_existing_file() {
        let temp = private_temp_dir();
        let dir = temp.path().join("themes");
        std::fs::create_dir_all(&dir).unwrap();
        let original = theme("night").to_toml().unwrap();
        let path = dir.join("night.toml");
        std::fs::write(&path, original.as_bytes()).unwrap();

        let error = write_theme(&dir, &theme("night")).unwrap_err();
        // Independent theme IDs (THE-511-S3) refuse on the ID check first.
        assert!(error.contains("it was not overwritten"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), original.as_bytes());
    }

    #[test]
    fn theme_cas_new_save_falls_back_when_hard_links_are_unsupported() {
        let temp = private_temp_dir();
        let path = temp.path().join("fallback.toml");
        let bytes = b"theme bytes";

        publish_new_with(&path, bytes, |_, _| {
            Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
        })
        .unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert!(
            publish_new_with(&path, b"replacement", |_, _| {
                Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
            })
            .unwrap_err()
            .contains("already exists")
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn theme_cas_new_save_succeeds_when_temp_cleanup_fails() {
        let temp = private_temp_dir();
        let path = temp.path().join("published.toml");
        let bytes = b"published bytes";

        publish_new_with(&path, bytes, |temporary, destination| {
            std::fs::hard_link(temporary, destination)?;
            std::fs::remove_file(temporary)?;
            std::fs::create_dir(temporary)
        })
        .unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn theme_cas_concurrent_new_saves_have_one_winner() {
        let temp = private_temp_dir();
        let dir = temp.path().join("themes");
        std::fs::create_dir_all(&dir).unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let mut candidates = Vec::new();
        let mut handles = Vec::new();
        for color in ["#111111", "#222222"] {
            let mut candidate = theme("racing");
            candidate.colors.text = color.into();
            let bytes = candidate.to_toml().unwrap().into_bytes();
            candidates.push(bytes.clone());
            let worker_dir = dir.clone();
            let worker_barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                worker_barrier.wait();
                (
                    write_theme_expect(&worker_dir, &candidate, SaveExpect::New),
                    bytes,
                )
            }));
        }
        let outcomes = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            outcomes.iter().filter(|(result, _)| result.is_ok()).count(),
            1
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|(result, _)| result.is_err())
                .count(),
            1
        );
        let error = outcomes
            .iter()
            .find_map(|(result, _)| result.as_ref().err())
            .unwrap();
        assert!(error.contains("already exists"), "{error}");
        let winner_bytes = outcomes
            .iter()
            .find_map(|(result, bytes)| result.is_ok().then_some(bytes))
            .unwrap();
        assert_eq!(
            std::fs::read(dir.join("racing.toml")).unwrap(),
            *winner_bytes
        );
        assert!(candidates.iter().any(|bytes| bytes == winner_bytes));
    }

    #[test]
    fn theme_cas_stale_hash_overwrite_is_refused() {
        let temp = private_temp_dir();
        let dir = temp.path().join("themes");
        std::fs::create_dir_all(&dir).unwrap();
        let original = theme("mutable");
        write_theme(&dir, &original).unwrap();
        let (themes, _, hashes) = scan_dir_hashed(&dir, None);
        assert_eq!(themes.len(), 1);
        let expected = hashes.get("mutable").copied().unwrap();
        let mut external = original.clone();
        external.colors.text = "#123456".into();
        let external_bytes = external.to_toml().unwrap();
        let path = dir.join("mutable.toml");
        std::fs::write(&path, external_bytes.as_bytes()).unwrap();

        let mut replacement = original;
        replacement.colors.text = "#abcdef".into();
        let error =
            write_theme_expect(&dir, &replacement, SaveExpect::Replace(expected)).unwrap_err();
        assert!(error.contains("changed on disk"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), external_bytes.as_bytes());
    }

    #[test]
    fn theme_cas_fresh_hash_overwrite_succeeds() {
        let temp = private_temp_dir();
        let dir = temp.path().join("themes");
        std::fs::create_dir_all(&dir).unwrap();
        let original = theme("mutable");
        write_theme(&dir, &original).unwrap();
        let (themes, _, hashes) = scan_dir_hashed(&dir, None);
        assert_eq!(themes.len(), 1);
        let expected = hashes.get("mutable").copied().unwrap();
        let mut replacement = original;
        replacement.colors.text = "#abcdef".into();
        let bytes = replacement.to_toml().unwrap();

        let actual = write_theme_expect(&dir, &replacement, SaveExpect::Replace(expected)).unwrap();
        let expected_hash: [u8; 32] = Sha256::digest(bytes.as_bytes()).into();
        assert_eq!(actual, expected_hash);
        assert_eq!(
            std::fs::read(dir.join("mutable.toml")).unwrap(),
            bytes.as_bytes()
        );
    }

    #[test]
    fn theme_cas_cannot_rename_into_an_existing_slug() {
        let temp = private_temp_dir();
        let dir = temp.path().join("themes");
        std::fs::create_dir_all(&dir).unwrap();
        write_theme(&dir, &theme("mutable")).unwrap();
        let path = dir.join("mutable.toml");
        let before = std::fs::read(&path).unwrap();
        let expected: [u8; 32] = Sha256::digest(&before).into();

        let error =
            write_theme_expect(&dir, &theme("MUTABLE"), SaveExpect::Replace(expected)).unwrap_err();

        assert!(error.contains("filename collision"), "{error}");
        assert_eq!(std::fs::read(path).unwrap(), before);
    }

    #[test]
    fn theme_cas_worker_save_after_scan_replaces_and_tracks_hash() {
        let temp = private_temp_dir();
        let themes_dir = temp.path().join("themes");
        std::fs::create_dir_all(&themes_dir).unwrap();
        let config_path = temp.path().join("config.toml");
        let mut first = theme("tracked");
        first.colors.text = "#111111".into();
        write_theme(&themes_dir, &first).unwrap();
        let (request_tx, request_rx) = mpsc::channel();
        let (watcher_tx, watcher_rx) = mpsc::channel();
        drop(watcher_rx);
        let (result_tx, mut result_rx) = tokio_mpsc::unbounded_channel();
        let worker = std::thread::spawn(move || {
            worker(
                request_rx,
                result_tx,
                None,
                themes_dir,
                config_path,
                watcher_tx,
                WorkerState {
                    shutdown: Arc::new(AtomicBool::new(false)),
                    active: Arc::new(Mutex::new(String::new())),
                },
            );
        });
        assert!(matches!(
            result_rx.blocking_recv(),
            Some(ThemeStoreResult::Catalog { .. })
        ));

        let mut second = first.clone();
        second.colors.text = "#222222".into();
        request_tx
            .send(Work::Request(Box::new(Request::Save(second.clone()))))
            .unwrap();
        assert!(matches!(
            result_rx.blocking_recv(),
            Some(ThemeStoreResult::Saved(Ok(_)))
        ));

        let mut third = second.clone();
        third.colors.text = "#333333".into();
        request_tx
            .send(Work::Request(Box::new(Request::Save(third.clone()))))
            .unwrap();
        assert!(matches!(
            result_rx.blocking_recv(),
            Some(ThemeStoreResult::Saved(Ok(_)))
        ));

        let mut external = third.clone();
        external.colors.text = "#444444".into();
        let external_bytes = external.to_toml().unwrap();
        std::fs::write(
            temp.path().join("themes/tracked.toml"),
            external_bytes.as_bytes(),
        )
        .unwrap();
        let mut stale = third;
        stale.colors.text = "#555555".into();
        request_tx
            .send(Work::Request(Box::new(Request::Save(stale))))
            .unwrap();
        match result_rx.blocking_recv() {
            Some(ThemeStoreResult::Saved(Err(error))) => {
                assert!(error.contains("changed on disk"), "{error}");
            }
            result => panic!("expected stale-save refusal, received {result:?}"),
        }
        drop(request_tx);
        worker.join().unwrap();
        assert_eq!(
            std::fs::read(temp.path().join("themes/tracked.toml")).unwrap(),
            external_bytes.as_bytes()
        );
    }

    #[test]
    fn save_refuses_a_name_claimed_by_a_mismatched_file() {
        let dir = temp_dir("claimed-exact");
        let claimant = dir.join("other.toml");
        let bytes = theme("Dusk").to_toml().unwrap();
        std::fs::write(&claimant, bytes.as_bytes()).unwrap();
        let before = std::fs::read(&claimant).unwrap();

        let error = write_theme(&dir, &theme("Dusk")).unwrap_err();

        assert!(error.contains("already claimed"), "{error}");
        assert!(error.contains("other.toml"), "{error}");
        assert!(!dir.join("dusk.toml").exists());
        assert_eq!(std::fs::read(&claimant).unwrap(), before);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_refuses_a_slug_claimed_by_a_mismatched_file() {
        let dir = temp_dir("claimed-slug");
        let claimant = dir.join("other.toml");
        let bytes = theme("Night Sky").to_toml().unwrap();
        std::fs::write(&claimant, bytes.as_bytes()).unwrap();

        let error = write_theme(&dir, &theme("night-sky")).unwrap_err();

        assert!(error.contains("already claimed"), "{error}");
        assert!(error.contains("other.toml"), "{error}");
        assert!(!dir.join("night-sky.toml").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_never_hides_the_saved_theme_from_the_catalog() {
        let dir = temp_dir("catalog-claim");
        let claimant = dir.join("other.toml");
        std::fs::write(&claimant, theme("Dusk").to_toml().unwrap()).unwrap();
        let (before_themes, before_warnings) = scan_dir(&dir, None);

        let error = write_theme(&dir, &theme("Dusk")).unwrap_err();
        assert!(error.contains("already claimed"), "{error}");
        let (after_themes, after_warnings) = scan_dir(&dir, None);
        assert_eq!(
            after_themes
                .iter()
                .map(|candidate| candidate.meta.name.as_str())
                .collect::<Vec<_>>(),
            before_themes
                .iter()
                .map(|candidate| candidate.meta.name.as_str())
                .collect::<Vec<_>>()
        );
        assert_eq!(after_warnings, before_warnings);

        std::fs::remove_file(&claimant).unwrap();
        let original = theme("Dusk");
        write_theme(&dir, &original).unwrap();
        let (themes, warnings) = scan_dir(&dir, None);
        assert!(themes.iter().any(|candidate| candidate.meta.name == "Dusk"));
        assert!(
            !warnings
                .iter()
                .any(|warning| warning.contains("ambiguous user theme identity"))
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refused_replace_keeps_both_files() {
        let dir = temp_dir("replace-claim");
        let destination = dir.join("dusk.toml");
        let original = theme("Dusk");
        write_theme(&dir, &original).unwrap();
        let destination_before = std::fs::read(&destination).unwrap();
        let hash: [u8; 32] = Sha256::digest(&destination_before).into();
        let claimant = dir.join("other.toml");
        let claimant_bytes = original.clone().to_toml().unwrap();
        std::fs::write(&claimant, claimant_bytes.as_bytes()).unwrap();
        let claimant_before = std::fs::read(&claimant).unwrap();
        let mut modified = original;
        modified.colors.text = "#555555".into();

        let error = write_theme_expect(&dir, &modified, SaveExpect::Replace(hash)).unwrap_err();

        assert!(error.contains("already claimed"), "{error}");
        assert!(error.contains("other.toml"), "{error}");
        assert_eq!(std::fs::read(&destination).unwrap(), destination_before);
        assert_eq!(std::fs::read(&claimant).unwrap(), claimant_before);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_ignores_unparseable_toml_files() {
        let dir = temp_dir("unparseable-claim");
        std::fs::write(dir.join("junk.toml"), b"not = [valid").unwrap();

        write_theme(&dir, &theme("Dawn")).unwrap();

        assert!(dir.join("dawn.toml").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ambiguous_legacy_scan_preserves_every_source_file() {
        let dir = temp_dir("ambiguous-preserve");
        let twin = theme("Twin").to_toml().unwrap();
        let first = dir.join("a.toml");
        let second = dir.join("b.toml");
        std::fs::write(&first, twin.as_bytes()).unwrap();
        std::fs::write(&second, twin.as_bytes()).unwrap();
        let first_before = std::fs::read(&first).unwrap();
        let second_before = std::fs::read(&second).unwrap();

        let (_, first_warnings) = scan_dir(&dir, None);
        let (_, second_warnings) = scan_dir(&dir, None);

        assert_eq!(first_warnings, second_warnings);
        assert_eq!(std::fs::read(&first).unwrap(), first_before);
        assert_eq!(std::fs::read(&second).unwrap(), second_before);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
