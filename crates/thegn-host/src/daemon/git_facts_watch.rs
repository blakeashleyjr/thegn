//! The daemon's event source for sidebar git facts.
//!
//! The sidebar's dirty/ahead/behind glyphs and the git panel are read only when
//! something says they may have changed (a mutating verb's poke, a panel
//! rebuild, a roster change): elapsed time never causes a git read, which is
//! what keeps an idle daemon at zero git calls. Something typed in a terminal
//! pane (`git commit`, `git checkout`) is none of those, so this module is the
//! missing source, with two inputs and no timer:
//!
//! * **File events** on each watched worktree's git directory (`HEAD`, `index`,
//!   the sequencer pseudo-refs, `packed-refs`) and on the shared `refs/` tree. A
//!   linked worktree's `.git` is a file pointing at `<common>/worktrees/<name>`,
//!   so both that directory and the common directory are watched. Paths are
//!   resolved by reading `.git` and `commondir`: registering a watch runs no
//!   process.
//! * **Output quiet** (`Msg::Output`): the session output gate reports output in
//!   a worktree; once it has gone quiet the program in the pane has finished
//!   whatever it ran, which may have changed the working tree without touching
//!   any watched git file (an edit, a build, a `git add` inside the debounce).
//!
//! Both feed one debounced set of "changed worktree" pokes handed to the hub.
//!
//! # Gating
//!
//! Nothing exists until a subscriber needs it: [`GitFactsWatch::reconcile`] with
//! an empty interest set starts no thread and registers no watch, and the last
//! unsubscribe stops the thread and drops every watch. The thread blocks on its
//! channel; it arms a timeout only while a change is pending. Watch registration
//! happens on that thread (recursive registration is slow on Linux), never on
//! the caller's. Worktrees that are not local repositories (remote or suspended
//! ones have no `.git` here) are skipped.
//!
//! # Limits
//!
//! The working tree itself is not watched (that is the TUI's expensive recursive
//! diff watcher): an edit made outside a daemon session and not followed by a
//! git-state change is seen at the next poke. An `index`-only event within
//! [`SELF_WRITE_GUARD`] of the previous poke of the same worktree is ignored, so
//! a read that refreshes git's stat cache cannot feed itself.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher as _};

/// Quiet time after the last file event before a worktree is poked.
pub(super) const FS_DEBOUNCE: Duration = Duration::from_millis(200);
/// Longest a burst of file events may delay the poke.
pub(super) const FS_MAX_WAIT: Duration = Duration::from_secs(2);
/// Quiet time after the last output before a worktree is poked.
pub(super) const OUTPUT_QUIET: Duration = Duration::from_millis(1_000);
/// Longest continuous output may delay the poke (bounds reads under a chatty pane).
pub(super) const OUTPUT_MAX_WAIT: Duration = Duration::from_secs(5);
/// After a poke, `index`-only events for the same worktree are ignored this long.
pub(super) const SELF_WRITE_GUARD: Duration = Duration::from_secs(2);

/// What the hub hands the watcher: poke the facts and topics of one worktree.
pub(super) type OnChange = Arc<dyn Fn(&str) + Send + Sync>;

/// A worktree's git directories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GitDirs {
    /// `HEAD`, `index` and the sequencer files live here (the worktree's own
    /// gitdir: `<wt>/.git`, or `<common>/worktrees/<name>` for a linked one).
    pub gitdir: PathBuf,
    /// The shared directory holding `refs/` and `packed-refs`.
    pub common: PathBuf,
}

impl GitDirs {
    fn canonical(&self) -> Self {
        Self {
            gitdir: crate::git_watch::watch_canonical(&self.gitdir),
            common: crate::git_watch::watch_canonical(&self.common),
        }
    }
}

/// Resolve `worktree`'s git directories from the files on disk. `None` when it
/// is not a local checkout (no `.git`, or an unreadable pointer). Spawns
/// nothing.
pub(super) fn resolve_git_dirs(worktree: &Path) -> Option<GitDirs> {
    let dot_git = worktree.join(".git");
    let meta = std::fs::metadata(&dot_git).ok()?;
    if meta.is_dir() {
        return Some(GitDirs {
            gitdir: dot_git.clone(),
            common: dot_git,
        });
    }
    let pointer = std::fs::read_to_string(&dot_git).ok()?;
    let target = pointer
        .lines()
        .find_map(|l| l.strip_prefix("gitdir:"))?
        .trim();
    let gitdir = absolute(worktree, target);
    let common = match std::fs::read_to_string(gitdir.join("commondir")) {
        Ok(text) => absolute(&gitdir, text.trim()),
        // No `commondir`: the conventional layout `<common>/worktrees/<name>`.
        Err(_) => gitdir.parent()?.parent()?.to_path_buf(),
    };
    gitdir.is_dir().then_some(GitDirs { gitdir, common })
}

fn absolute(base: &Path, path: &str) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

/// The directories to watch for `dirs` and whether each is recursive: the
/// worktree's gitdir, the common dir when it differs, and the shared `refs/`.
pub(super) fn watch_targets(dirs: &GitDirs) -> Vec<(PathBuf, RecursiveMode)> {
    let mut targets = vec![(dirs.gitdir.clone(), RecursiveMode::NonRecursive)];
    if dirs.common != dirs.gitdir {
        targets.push((dirs.common.clone(), RecursiveMode::NonRecursive));
    }
    targets.push((dirs.common.join("refs"), RecursiveMode::Recursive));
    targets
}

/// How a path event relates to a worktree's git state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Change {
    /// HEAD, a ref, `packed-refs` or a sequencer file moved.
    State,
    /// Only the `index` changed: also what a stat-cache refresh looks like.
    Index,
}

/// Classify an event path, or `None` for the churn that must not poke (lock
/// files, the object store, `COMMIT_EDITMSG`, ...). `dirs` are the canonical
/// watched directories the event was reported under.
pub(super) fn classify(path: &Path, dirs: &GitDirs) -> Option<Change> {
    let inside = |dir: &Path| path.starts_with(dir);
    if !(inside(&dirs.gitdir) || inside(&dirs.common)) {
        return None;
    }
    // Another linked worktree's own gitdir lives under the shared
    // `worktrees/` directory: its HEAD and index are not this worktree's.
    if path.starts_with(dirs.common.join("worktrees")) && !inside(&dirs.gitdir) {
        return None;
    }
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if name.ends_with(".lock") {
        return None;
    }
    if name == "index" && path.parent() == Some(dirs.gitdir.as_path()) {
        return Some(Change::Index);
    }
    // A reflog append is not a state change by itself (the ref file moves too),
    // and `logs/` is not watched; the shared predicate still excludes it.
    crate::git_watch::is_git_state_path(path).then_some(Change::State)
}

/// Pending pokes: worktree -> (first event, last event, kinds seen).
#[derive(Debug, Default)]
pub(super) struct Pending {
    entries: HashMap<String, Entry>,
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    first: Instant,
    last: Instant,
    state: bool,
    output: bool,
}

impl Entry {
    fn deadline(&self) -> Instant {
        // A file-driven entry settles at the short window, an output-only one at
        // the long window; an entry with both uses the short one (a git change
        // was seen, do not wait for the pane to go quiet).
        let (quiet, max) = if self.output && !self.state {
            (OUTPUT_QUIET, OUTPUT_MAX_WAIT)
        } else {
            (FS_DEBOUNCE, FS_MAX_WAIT)
        };
        (self.last + quiet).min(self.first + max)
    }
}

impl Pending {
    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(super) fn note(&mut self, worktree: &str, now: Instant, change: Option<Change>) {
        let entry = self.entries.entry(worktree.to_owned()).or_insert(Entry {
            first: now,
            last: now,
            state: false,
            output: false,
        });
        entry.last = now;
        match change {
            Some(_) => entry.state = true,
            None => entry.output = true,
        }
    }

    /// The earliest time a pending poke is due; `None` when nothing is pending
    /// (so no timeout is armed).
    pub(super) fn next_deadline(&self) -> Option<Instant> {
        self.entries.values().map(Entry::deadline).min()
    }

    /// Remove and return the worktrees whose poke is due at `now`.
    pub(super) fn take_due(&mut self, now: Instant) -> Vec<String> {
        let due: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, e)| e.deadline() <= now)
            .map(|(w, _)| w.clone())
            .collect();
        for w in &due {
            self.entries.remove(w);
        }
        due
    }
}

enum Msg {
    Watch(String),
    Unwatch(String),
    /// A file event under a watched directory.
    Fs(PathBuf),
    /// Output in this worktree (from the session output gate).
    Output(String),
    #[cfg(test)]
    Barrier(Sender<()>),
    Stop,
}

struct Running {
    tx: Sender<Msg>,
    watched: HashSet<String>,
}

/// The watcher handle a hub owns. Cheap while idle: one `Mutex<Option<..>>`.
pub(super) struct GitFactsWatch {
    running: Mutex<Option<Running>>,
    /// The liveness flag of the most recently started thread (tests wait for
    /// it to clear after the last unsubscribe).
    #[cfg(test)]
    last_alive: Mutex<Option<Arc<AtomicBool>>>,
}

impl GitFactsWatch {
    pub(super) fn new() -> Self {
        Self {
            running: Mutex::new(None),
            #[cfg(test)]
            last_alive: Mutex::new(None),
        }
    }

    /// Whether the watcher thread exists (it exists exactly while some
    /// worktree is wanted).
    #[cfg(test)]
    pub(super) fn is_running(&self) -> bool {
        self.running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Whether the most recently started watcher thread is still running.
    #[cfg(test)]
    pub(super) fn thread_alive(&self) -> bool {
        self.last_alive
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|alive| alive.load(Ordering::Acquire))
    }

    #[cfg(test)]
    pub(super) fn wait_for_registration(&self) {
        let (done, ready) = mpsc::channel();
        self.running
            .lock()
            .unwrap()
            .as_ref()
            .expect("watcher is running")
            .tx
            .send(Msg::Barrier(done))
            .expect("watcher is alive");
        ready
            .recv_timeout(Duration::from_secs(10))
            .expect("watch registration finished");
    }

    /// Make the watched set exactly `desired`. An empty set stops the thread;
    /// a non-empty one starts it if needed. Never blocks on registration.
    #[cfg(test)]
    pub(super) fn reconcile(&self, desired: HashSet<String>, on_change: impl FnOnce() -> OnChange) {
        let _newly_watched = self.reconcile_and_report(desired, on_change);
    }

    /// Make the watched set exactly `desired` and report paths that gained
    /// coverage. An empty set stops the thread; a non-empty one starts it if
    /// needed. Never blocks on registration.
    pub(super) fn reconcile_and_report(
        &self,
        desired: HashSet<String>,
        on_change: impl FnOnce() -> OnChange,
    ) -> HashSet<String> {
        let mut running = self
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if desired.is_empty() {
            if let Some(r) = running.take()
                && r.tx.send(Msg::Stop).is_err()
            {
                tracing::trace!(target: "thegn::views", "git facts watcher already gone");
            }
            return HashSet::new();
        }
        if running.is_none() {
            let (tx, rx) = mpsc::channel::<Msg>();
            #[cfg(test)]
            let alive = Arc::new(AtomicBool::new(true));
            let spawned = {
                let tx = tx.clone();
                #[cfg(test)]
                let alive = alive.clone();
                let on_change = on_change();
                thegn_core::thread_name::try_spawn_named("thegn-gitwatch", move || {
                    crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
                    run(rx, tx, on_change);
                    #[cfg(test)]
                    alive.store(false, Ordering::Release);
                })
            };
            match spawned {
                Ok(_) => {
                    #[cfg(test)]
                    {
                        *self
                            .last_alive
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(alive);
                    }
                    *running = Some(Running {
                        tx,
                        watched: HashSet::new(),
                    });
                }
                Err(error) => {
                    tracing::warn!(target: "thegn::views", %error, "git facts watcher thread not started");
                    return HashSet::new();
                }
            }
        }
        let Some(r) = running.as_mut() else {
            return HashSet::new();
        };
        let newly_watched = desired.difference(&r.watched).cloned().collect();
        for path in desired.difference(&r.watched.clone()) {
            if r.tx.send(Msg::Watch(path.clone())).is_err() {
                tracing::trace!(target: "thegn::views", "git facts watcher gone");
            }
        }
        for path in r.watched.clone().difference(&desired) {
            if r.tx.send(Msg::Unwatch(path.clone())).is_err() {
                tracing::trace!(target: "thegn::views", "git facts watcher gone");
            }
        }
        r.watched = desired;
        newly_watched
    }
}

/// One watched worktree on the watcher thread.
struct Watched {
    dirs: GitDirs,
    /// Canonical forms, which is what events are reported under on some
    /// platforms.
    canonical: GitDirs,
    targets: Vec<PathBuf>,
    sink: Arc<dyn Fn() + Send + Sync>,
}

fn run(rx: mpsc::Receiver<Msg>, tx: Sender<Msg>, on_change: OnChange) {
    let event_tx = tx.clone();
    let watcher = RecommendedWatcher::new(
        move |res: notify::Result<Event>| {
            let Ok(event) = res else {
                return;
            };
            if !matches!(
                event.kind,
                EventKind::Modify(_) | EventKind::Create(_) | EventKind::Remove(_)
            ) {
                return;
            }
            for path in event.paths {
                if event_tx.send(Msg::Fs(path)).is_err() {
                    tracing::trace!(target: "thegn::views", "git facts watcher consumer gone");
                }
            }
        },
        crate::diff_watch::watcher_config(),
    );
    let mut watcher = match watcher {
        Ok(watcher) => watcher,
        Err(error) => {
            tracing::warn!(target: "thegn::views", %error, "git facts watcher unavailable");
            return;
        }
    };
    let mut watched: HashMap<String, Watched> = HashMap::new();
    // Directory -> how many worktrees want it (a repo's linked worktrees share
    // the common directory).
    let mut dir_refs: HashMap<PathBuf, usize> = HashMap::new();
    let mut pending = Pending::default();
    let mut last_poked: HashMap<String, Instant> = HashMap::new();
    loop {
        let message = match pending.next_deadline() {
            // Nothing pending: block. No timer exists while the repo is quiet.
            None => match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => break,
            },
            Some(deadline) => {
                let wait = deadline.saturating_duration_since(Instant::now());
                match rx.recv_timeout(wait) {
                    Ok(m) => Some(m),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        };
        match message {
            Some(Msg::Stop) => break,
            #[cfg(test)]
            Some(Msg::Barrier(done)) => {
                done.send(())
                    .expect("watch registration waiter disappeared");
            }
            Some(Msg::Watch(path)) => {
                if watched.contains_key(&path) {
                    continue;
                }
                let Some(dirs) = resolve_git_dirs(Path::new(&path)) else {
                    continue;
                };
                // Linked worktrees can spell the shared directory with '..',
                // and macOS can have both /tmp and /private/tmp aliases. Use
                // one registration and reference count for each real path.
                let canonical = dirs.canonical();
                let mut targets = Vec::new();
                for (dir, mode) in watch_targets(&canonical) {
                    let count = dir_refs.entry(dir.clone()).or_insert(0);
                    if *count == 0
                        && let Err(error) = watcher.watch(&dir, mode)
                    {
                        tracing::debug!(target: "thegn::views", %error, dir = %dir.display(), "git dir not watched");
                        dir_refs.remove(&dir);
                        continue;
                    }
                    if let Some(count) = dir_refs.get_mut(&dir) {
                        *count += 1;
                    }
                    targets.push(dir);
                }
                let sink_tx = tx.clone();
                let sink_path = path.clone();
                let sink: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                    if sink_tx.send(Msg::Output(sink_path.clone())).is_err() {
                        tracing::trace!(target: "thegn::views", "git facts watcher gone");
                    }
                });
                super::views::watch_output_sink(&path, &sink);
                watched.insert(
                    path,
                    Watched {
                        dirs,
                        canonical,
                        targets,
                        sink,
                    },
                );
            }
            Some(Msg::Unwatch(path)) => {
                if let Some(w) = watched.remove(&path) {
                    super::views::unwatch_output_sink(&path, &w.sink);
                    for dir in w.targets {
                        if let Some(count) = dir_refs.get_mut(&dir) {
                            *count -= 1;
                            if *count == 0 {
                                dir_refs.remove(&dir);
                                if let Err(error) = watcher.unwatch(&dir) {
                                    tracing::trace!(target: "thegn::views", %error, "git dir already unwatched");
                                }
                            }
                        }
                    }
                }
                pending.entries.remove(&path);
                last_poked.remove(&path);
            }
            Some(Msg::Fs(path)) => {
                let now = Instant::now();
                for (worktree, w) in &watched {
                    let change = classify(&path, &w.canonical).or_else(|| classify(&path, &w.dirs));
                    let Some(change) = change else {
                        continue;
                    };
                    if change == Change::Index
                        && last_poked
                            .get(worktree)
                            .is_some_and(|at| now.duration_since(*at) < SELF_WRITE_GUARD)
                    {
                        continue;
                    }
                    pending.note(worktree, now, Some(change));
                }
            }
            Some(Msg::Output(worktree)) => {
                if watched.contains_key(&worktree) {
                    pending.note(&worktree, Instant::now(), None);
                }
            }
            None => {
                let now = Instant::now();
                for worktree in pending.take_due(now) {
                    last_poked.insert(worktree.clone(), now);
                    on_change(&worktree);
                }
            }
        }
    }
    for (path, w) in watched {
        super::views::unwatch_output_sink(&path, &w.sink);
    }
}

#[cfg(test)]
#[path = "git_facts_watch_tests.rs"]
mod tests;
