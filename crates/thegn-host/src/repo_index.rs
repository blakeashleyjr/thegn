//! Worktree-wide semantic **entity index** builder — the I/O half that grows
//! the persistent `sem_entity` store from diff-scoped (the blast-radius builder)
//! to worktree-wide, so the repo map ([`thegn_core::repo_map`], `thegn map`, the
//! `semantic.map` MCP tool) has an index to render from.
//!
//! Runs entirely off the event loop (`spawn_blocking`, thread QoS `Background`):
//! it walks the worktree's **git file listing** (never raw `readdir`, so ignored
//! / vendored trees are skipped), parses each tree-sitter-served file with
//! [`thegn_core::semantic::parse_entities`], and writes the rows via
//! `replace_file_entities`. Capped by `[semantic] index_max_files` — an oversized
//! worktree yields an honestly *partial* index rather than unbounded work.
//! Incremental by construction: a file whose `source_hash` is unchanged is
//! skipped, and edges stay the blast-radius builder's job (no LSP here).
//!
//! The CLI/MCP surfaces call [`load_repo_map`] / [`crawl_worktree`] directly (it
//! is their own process's time); the compositor drives [`maybe_spawn_crawl`] off
//! the loop.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use thegn_core::db::Db;
use thegn_core::remote::GitLoc;
use thegn_core::repo_map::{MapEntity, RepoMap};
use thegn_core::semantic::{self, Lang};
use thegn_core::semantic_graph::entity_id;
use thegn_core::store::{SemEntityRow, SemanticStore};

use termwiz::terminal::TerminalWaker;

/// A cheap, stable content hash for the source-changed skip check — must match
/// the blast-radius builder's so the two share the `source_hash` skip on the
/// same files.
fn source_hash(src: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    src.hash(&mut h);
    format!("{:016x}", h.finish())
}

/// The result of one crawl pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CrawlOutcome {
    /// Entity rows were written or pruned this pass (⇒ pulse the waker).
    pub changed: bool,
    /// Tree-sitter-served files present in the git listing (before the cap).
    pub ts_files: usize,
    /// Files actually parsed this pass (≤ the cap).
    pub indexed: usize,
    /// The listing exceeded the cap: the index is honestly partial.
    pub partial: bool,
    /// `git ls-files` ran (even if it exited nonzero).
    pub listed: bool,
    /// `git ls-files` exited zero, so the listing (possibly empty) is the
    /// worktree's real file set. Only such a pass is a completed crawl; a git
    /// that failed (dubious ownership, corrupt index) indexed nothing and must
    /// be retried.
    pub succeeded: bool,
}

/// The git-listed, tree-sitter-served files under `root`, as paths relative to
/// it. Tracked files only (`git ls-files`), so `.gitignore`d / vendored trees
/// are excluded by construction — the "walk the git listing, never readdir"
/// contract. NUL-separated so paths with spaces need no unquoting. `None` only
/// when git could not be run at all; a nonzero command result is returned with
/// `succeeded: false` so callers can distinguish it from a valid empty listing.
struct GitTsFiles {
    files: Vec<PathBuf>,
    succeeded: bool,
}

fn git_ts_files(root: &Path) -> Option<GitTsFiles> {
    let loc = GitLoc::for_worktree(root);
    // off-loop: callers are the crawl's blocking task and CLI/MCP processes.
    #[expect(clippy::disallowed_methods)]
    let out = loc.git_command(&["ls-files", "-z"]).output().ok()?;
    if !out.status.success() {
        return Some(GitTsFiles {
            files: Vec::new(),
            succeeded: false,
        });
    }
    Some(GitTsFiles {
        files: out
            .stdout
            .split(|&b| b == 0)
            .filter(|raw| !raw.is_empty())
            .filter_map(|raw| crate::platform::path_from_git_bytes(raw).ok())
            .filter(|rel| Lang::from_path(&rel.to_string_lossy()).is_some())
            .collect(),
        succeeded: true,
    })
}

/// Crawl `root`'s git-listed tree-sitter files into the entity index, capped at
/// `cap` files. Idempotent: unchanged files (by `source_hash`) are skipped, so a
/// re-crawl is cheap and safe to run inline or repeatedly. Best-effort — an
/// unreadable file is skipped, never fatal.
pub fn crawl_worktree(root: &Path, cap: usize, db: &Db) -> CrawlOutcome {
    let cap = cap.max(1);
    let root_s = crate::platform::path_index_key(root);
    let listing = git_ts_files(root);
    let listed = listing.is_some();
    let succeeded = listing.as_ref().is_some_and(|listing| listing.succeeded);
    let files = listing.map_or_else(Vec::new, |listing| listing.files);
    let ts_files = files.len();
    let partial = ts_files > cap;
    let whole_listing: HashSet<String> = files
        .iter()
        .map(|rel| crate::platform::path_index_key(&root.join(rel)))
        .collect();

    let mut outcome = CrawlOutcome {
        changed: false,
        ts_files,
        indexed: 0,
        partial,
        listed,
        succeeded,
    };

    for rel in files.into_iter().take(cap) {
        let Some(lang) = Lang::from_path(&rel.to_string_lossy()) else {
            continue;
        };
        let abs = root.join(&rel);
        let abs_s = crate::platform::path_index_key(&abs);
        let Ok(src) = std::fs::read_to_string(&abs) else {
            continue;
        };
        outcome.indexed += 1;
        let hash = source_hash(&src);
        // Incremental skip: unchanged source ⇒ its rows are already current
        // (whether written here or by the blast-radius builder — same hash).
        if db.file_source_hash(&abs_s).ok().flatten().as_deref() == Some(hash.as_str()) {
            continue;
        }
        let entities = semantic::parse_entities(&src, lang);
        let rows: Vec<SemEntityRow> = entities
            .iter()
            .map(|e| SemEntityRow {
                id: entity_id(&root_s, &abs_s, &e.name, e.kind),
                file: abs_s.clone(),
                name: e.name.clone(),
                kind: e.kind,
                start_line: e.start_line,
                end_line: e.end_line,
                source_hash: hash.clone(),
            })
            .collect();
        // best-effort: the index is derived state (a fresh DB rebuilds it).
        // A file with no entities still records its hash, or every crawl would
        // re-parse it and report a change.
        let written = if rows.is_empty() {
            db.replace_file_without_entities(&abs_s, &hash)
        } else {
            db.replace_file_entities(&abs_s, &rows)
        };
        if written.is_ok() {
            outcome.changed = true;
        }
    }
    if succeeded {
        match db.prune_unlisted_semantic_files(&root_s, &whole_listing) {
            Ok(pruned) if pruned > 0 => outcome.changed = true,
            Ok(_) => {}
            Err(error) => tracing::debug!(
                target: "thegn::semantic",
                %error,
                "failed to prune unlisted semantic files"
            ),
        }
    }
    outcome
}

/// The read side: build the ranked repo map for `root` from the index, running
/// a capped inline crawl first when the index is empty (the CLI/MCP process's
/// own time — a compositor would have crawled already). `file_filter` narrows to
/// one file's outline (path relative to `root`).
///
/// Returns the [`RepoMap`] plus whether the worktree has **any**
/// tree-sitter-served files at all, so a caller can say "no indexable files"
/// distinctly from "empty map".
pub struct MapLoad {
    pub map: RepoMap,
    /// The worktree has ≥1 tree-sitter-served file in its git listing.
    pub has_ts_files: bool,
}

pub fn load_repo_map(root: &Path, cap: usize, db: &Db, file_filter: Option<&str>) -> MapLoad {
    let root_s = crate::platform::path_index_key(root);

    // Inline first-use crawl when the index is empty for this worktree.
    let mut rows = db.entities_under(&root_s).unwrap_or_default();
    let mut ts_files = git_ts_files(root).map_or(0, |listing| listing.files.len());
    if rows.is_empty() && ts_files > 0 {
        let outcome = crawl_worktree(root, cap, db);
        ts_files = outcome.ts_files;
        rows = db.entities_under(&root_s).unwrap_or_default();
    }
    load_map_from_rows(root, cap, db, file_filter, rows, Some(ts_files))
}

/// Read a repo map without writing to the persisted state database. A cold
/// index is built in an isolated in-memory database and discarded after the
/// map has been rendered.
pub fn load_repo_map_read_only(
    root: &Path,
    cap: usize,
    db: Option<&Db>,
    file_filter: Option<&str>,
) -> anyhow::Result<MapLoad> {
    if let Some(db) = db {
        match db.entities_under(&crate::platform::path_index_key(root)) {
            Ok(rows) if !rows.is_empty() => {
                return Ok(load_map_from_rows(root, cap, db, file_filter, rows, None));
            }
            Ok(_) => {}
            Err(error) if missing_sem_entity_table(&error) => {}
            Err(error) => return Err(error),
        }
    }

    let scratch = Db::open_memory()?;
    let outcome = crawl_worktree(root, cap, &scratch);
    let rows = scratch.entities_under(&crate::platform::path_index_key(root))?;
    Ok(load_map_from_rows(
        root,
        cap,
        &scratch,
        file_filter,
        rows,
        Some(outcome.ts_files),
    ))
}

fn missing_sem_entity_table(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<rusqlite::Error>()
            .is_some_and(|error| match error {
                rusqlite::Error::SqliteFailure(_, Some(message)) => {
                    message == "no such table: sem_entity"
                }
                _ => false,
            })
    })
}

fn load_map_from_rows(
    root: &Path,
    cap: usize,
    db: &Db,
    file_filter: Option<&str>,
    rows: Vec<SemEntityRow>,
    listed_ts_files: Option<usize>,
) -> MapLoad {
    let root_s = crate::platform::path_index_key(root);
    let ts_files = listed_ts_files
        .unwrap_or_else(|| git_ts_files(root).map_or(0, |listing| listing.files.len()));
    let partial = ts_files > cap.max(1);
    let degrees: std::collections::HashMap<String, u32> = db
        .caller_degrees()
        .unwrap_or_default()
        .into_iter()
        .collect();

    let root_display = root.to_string_lossy();
    let root_prefix = format!("{}/", root_display.trim_end_matches('/'));
    let want_file = file_filter.map(|f| f.trim_start_matches("./").to_string());
    let mut entities: Vec<MapEntity> = Vec::new();
    for r in rows {
        let display_file = crate::platform::path_from_index_key(&r.file)
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|_| r.file.clone());
        let rel = display_file
            .strip_prefix(&root_prefix)
            .unwrap_or(&display_file)
            .to_string();
        if let Some(want) = &want_file
            && &rel != want
        {
            continue;
        }
        entities.push(MapEntity {
            kind: r.kind,
            name: r.name,
            file: rel,
            line: r.start_line,
            degree: degrees.get(&r.id).copied().unwrap_or(0),
        });
    }
    MapLoad {
        map: RepoMap::new(entities, partial),
        has_ts_files: ts_files > 0,
    }
}

// ── Loop-side trigger ────────────────────────────────────────────────────────

/// Debounce between full crawls of the same root — cheap because unchanged
/// files are skipped, so this only guards rapid successive refreshes. Longer
/// than the blast-radius builder's (1.5s): a worktree-wide walk is heavier than
/// re-parsing the diff's files, and committed source changes far less often.
const CRAWL_DEBOUNCE: std::time::Duration = std::time::Duration::from_secs(20);

thread_local! {
    /// Per-root last-crawl time (the loop is single-threaded). A root absent
    /// here has never been crawled this session ⇒ crawl immediately (first
    /// open); present-and-recent ⇒ skip (debounce). Kept here, not in `run.rs`,
    /// so the loop hook is one call.
    static LAST_CRAWL: std::cell::RefCell<std::collections::HashMap<PathBuf, std::time::Instant>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    /// Print captured by the latest attempt, including failed attempts. This
    /// distinguishes a print-less startup attempt from a failed live attempt.
    static LAST_ATTEMPT_PRINT: std::cell::RefCell<std::collections::HashMap<PathBuf, Option<crate::diff_watch::WatchPrint>>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// The change print at which each root's crawl last COMPLETED. The crawl reads
/// the git file listing and every indexed file's content, so its inputs are
/// exactly what the watcher's generation covers (index writes, file edits): an
/// unchanged print needs no crawl, however long ago the last one was. Without a
/// live watcher the 20 s debounce is the only gate, as before.
static CRAWLED: crate::diff_watch::Seen = crate::diff_watch::Seen::new();

/// Whether a pass may be recorded as the root's completed crawl: only one whose
/// git listing succeeded (an empty listing included).
fn completed_crawl(outcome: &CrawlOutcome) -> bool {
    outcome.succeeded
}

/// Roots with a crawl task running. Inserted on the loop, cleared by the
/// blocking task, so it is shared rather than thread-local.
static IN_FLIGHT: std::sync::Mutex<Option<HashSet<PathBuf>>> = std::sync::Mutex::new(None);

fn crawl_in_flight(root: &Path) -> bool {
    IN_FLIGHT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .is_some_and(|set| set.contains(root))
}

/// Holds `root` in [`IN_FLIGHT`] for the life of one crawl task; dropping it
/// (task end or panic) releases the root.
struct InFlightCrawl {
    root: PathBuf,
}

impl InFlightCrawl {
    /// `None` when a crawl of `root` is already in flight.
    fn begin(root: &Path) -> Option<Self> {
        let mut guard = IN_FLIGHT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .get_or_insert_with(HashSet::new)
            .insert(root.to_path_buf())
            .then(|| Self {
                root: root.to_path_buf(),
            })
    }
}

impl Drop for InFlightCrawl {
    fn drop(&mut self) {
        if let Some(set) = IN_FLIGHT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
        {
            set.remove(&self.root);
        }
    }
}

/// Whether the active root is due for a crawl: never crawled this session, or
/// its debounce elapsed (and, under a live watcher, something changed since the
/// last completed crawl). Records the decision (marks it crawled now) so the same
/// tick's repeat refreshes don't re-trigger. Returns the print to record once
/// the crawl completes.
fn due(root: &Path) -> Option<Option<crate::diff_watch::WatchPrint>> {
    let (print, unchanged) = CRAWLED.check(root);
    due_for_print(root, print, unchanged)
}

fn due_for_print(
    root: &Path,
    print: Option<crate::diff_watch::WatchPrint>,
    unchanged: bool,
) -> Option<Option<crate::diff_watch::WatchPrint>> {
    if unchanged {
        return None;
    }
    // Catch up immediately only when transitioning from a print-less attempt
    // to the first live watcher print. Failed attempts under that live print
    // still respect the normal retry debounce.
    let catch_up = print.is_some()
        && LAST_ATTEMPT_PRINT.with(|m| m.borrow().get(root).is_some_and(Option::is_none));
    let due_by_clock = LAST_CRAWL.with(|m| {
        let mut m = m.borrow_mut();
        let now = std::time::Instant::now();
        match m.get(root) {
            Some(t) if now.duration_since(*t) < CRAWL_DEBOUNCE => false,
            _ => {
                m.insert(root.to_path_buf(), now);
                true
            }
        }
    });
    if !due_by_clock && !catch_up {
        return None;
    }
    if !due_by_clock {
        LAST_CRAWL.with(|m| {
            m.borrow_mut()
                .insert(root.to_path_buf(), std::time::Instant::now());
        });
    }
    LAST_ATTEMPT_PRINT.with(|m| {
        m.borrow_mut().insert(root.to_path_buf(), print);
    });
    Some(print)
}

/// Loop-side trigger: crawl the active worktree's entity index off the event
/// loop when `should` (the index is enabled ∧ the model refreshed), throttled
/// per root. Kept out of `run.rs` (god-file ratchet); the loop calls this in one
/// statement. Pulses the waker only when the index actually changed (so the
/// focused file's fallback outline re-hydrates) — never on an idle no-op, so the
/// 0%-idle contract holds.
pub(crate) fn maybe_spawn_crawl(
    should: bool,
    cwd: Option<PathBuf>,
    cap: usize,
    waker: &TerminalWaker,
) {
    if !should {
        return;
    }
    let Some(cwd) = cwd else {
        return;
    };
    // A crawl of this root is still running (a huge worktree can outlast the
    // debounce): starting another would write and prune the same rows twice.
    if crawl_in_flight(&cwd) {
        return;
    }
    let Some(print) = due(&cwd) else {
        return;
    };
    let Some(in_flight) = InFlightCrawl::begin(&cwd) else {
        return;
    };
    let waker = waker.clone();
    tokio::task::spawn_blocking(move || {
        // Cleared when the task ends, however it ends.
        let _in_flight = in_flight;
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
        let Ok(db) = Db::open() else {
            return;
        };
        let outcome = crawl_worktree(&cwd, cap, &db);
        // A listing that could not be read, or a git that exited nonzero,
        // yields an empty pass, which is not a completed crawl: leave it
        // unrecorded so the next due tick (the debounce throttles it) retries.
        if completed_crawl(&outcome) {
            CRAWLED.mark(&cwd, print);
        }
        if outcome.changed {
            let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    });
}

/// Query the entity index for symbols whose name contains `query`
/// (case-insensitive), for the LSP-less symbol-search fallback. Returns up to
/// `max` `(relative_path, 1-based line, name, kind_label)` tuples. Pure DB read;
/// the caller runs it off the loop.
pub fn index_symbol_matches(
    root: &Path,
    query: &str,
    max: usize,
    db: &Db,
) -> Vec<(String, u64, String, &'static str)> {
    let root_s = crate::platform::path_index_key(root);
    let root_display = root.to_string_lossy();
    let root_prefix = format!("{}/", root_display.trim_end_matches('/'));
    let needle = query.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut seen: HashSet<(String, u32)> = HashSet::new();
    for r in db.entities_under(&root_s).unwrap_or_default() {
        if out.len() >= max {
            break;
        }
        if !needle.is_empty() && !r.name.to_ascii_lowercase().contains(&needle) {
            continue;
        }
        let display_file = crate::platform::path_from_index_key(&r.file)
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|_| r.file.clone());
        let rel = display_file
            .strip_prefix(&root_prefix)
            .unwrap_or(&display_file)
            .to_string();
        if seen.insert((rel.clone(), r.start_line)) {
            out.push((rel, r.start_line as u64, r.name, r.kind.label()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::ExitStatus;

    fn git(root: &Path, args: &[&str]) -> ExitStatus {
        #[expect(clippy::disallowed_methods)]
        let status = thegn_core::util::git_cmd(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .status();
        status.unwrap()
    }

    #[test]
    fn crawl_prunes_git_removed_file_and_keeps_other_entities() {
        let temp = tempfile::tempdir().unwrap();
        assert!(git(temp.path(), &["init", "-q"]).success());
        let root = fs::canonicalize(temp.path()).unwrap();
        assert!(git(&root, &["config", "user.name", "Semantic Test"]).success());
        assert!(git(&root, &["config", "user.email", "semantic@example.invalid"]).success());
        fs::write(root.join("a.rs"), "pub fn alpha() {}\n").unwrap();
        fs::write(root.join("b.rs"), "pub fn beta() {}\n").unwrap();
        assert!(git(&root, &["add", "a.rs", "b.rs"]).success());
        assert!(git(&root, &["commit", "-qm", "seed"]).success());

        let db = Db::open_memory().unwrap();
        let first = crawl_worktree(&root, 100, &db);
        assert!(first.listed);
        assert!(completed_crawl(&first));
        assert_eq!(first.indexed, 2);
        let initial = db.entities_under(&root.to_string_lossy()).unwrap();
        assert!(initial.iter().any(|entity| entity.file.ends_with("/a.rs")));
        assert!(initial.iter().any(|entity| entity.file.ends_with("/b.rs")));

        assert!(git(&root, &["rm", "-q", "b.rs"]).success());
        assert!(git(&root, &["commit", "-qm", "remove b"]).success());
        let second = crawl_worktree(&root, 100, &db);
        assert!(
            second.changed,
            "pruning must pulse the crawl's change outcome"
        );
        let remaining = db.entities_under(&root.to_string_lossy()).unwrap();
        assert!(
            !remaining
                .iter()
                .any(|entity| entity.file.ends_with("/b.rs"))
        );
        assert!(
            remaining
                .iter()
                .any(|entity| entity.file.ends_with("/a.rs"))
        );
    }

    #[test]
    fn read_only_map_crawls_when_legacy_schema_has_no_semantic_tables() {
        let temp = tempfile::tempdir().unwrap();
        assert!(git(temp.path(), &["init", "-q"]).success());
        let root = fs::canonicalize(temp.path()).unwrap();
        assert!(git(&root, &["config", "user.name", "Semantic Test"]).success());
        assert!(git(&root, &["config", "user.email", "semantic@example.invalid"]).success());
        fs::write(root.join("lib.rs"), "pub fn legacy_entity() {}\n").unwrap();
        assert!(git(&root, &["add", "lib.rs"]).success());
        assert!(git(&root, &["commit", "-qm", "seed"]).success());

        let legacy_path = temp.path().join("legacy.db");
        drop(thegn_core::db::Db::open_at(&legacy_path).unwrap());
        {
            let legacy = rusqlite::Connection::open(&legacy_path).unwrap();
            legacy
                .pragma_update(None, "journal_mode", "DELETE")
                .unwrap();
            legacy
                .execute_batch("DROP TABLE sem_edge; DROP TABLE sem_entity;")
                .unwrap();
            legacy.pragma_update(None, "user_version", 41).unwrap();
        }
        let legacy = thegn_core::db::Db::open_read_only_at(&legacy_path)
            .unwrap()
            .unwrap();
        let loaded = load_repo_map_read_only(&root, 32, Some(&legacy), None).unwrap();

        assert!(loaded.has_ts_files);
        assert_eq!(loaded.map.total(), 1);
        assert_eq!(loaded.map.rows(100)[0].name, "legacy_entity");
    }

    #[test]
    fn read_only_map_preserves_unrelated_semantic_query_errors() {
        let temp = tempfile::tempdir().unwrap();
        let legacy_path = temp.path().join("malformed.db");
        {
            let malformed = rusqlite::Connection::open(&legacy_path).unwrap();
            malformed
                .execute_batch("CREATE TABLE sem_entity (id TEXT);")
                .unwrap();
            malformed.pragma_update(None, "user_version", 41).unwrap();
        }
        let malformed = thegn_core::db::Db::open_read_only_at(&legacy_path)
            .unwrap()
            .unwrap();

        let error = match load_repo_map_read_only(temp.path(), 32, Some(&malformed), None) {
            Err(error) => error,
            Ok(_) => panic!("an unrelated semantic schema error must propagate"),
        };
        assert!(!missing_sem_entity_table(&error));
    }

    /// THE-3359: a tree-sitter file with no entities must record its hash so an
    /// unchanged re-crawl neither re-parses it nor reports a change (wake).
    #[test]
    fn crawl_skips_unchanged_file_with_zero_entities() {
        let temp = tempfile::tempdir().unwrap();
        assert!(git(temp.path(), &["init", "-q"]).success());
        let root = fs::canonicalize(temp.path()).unwrap();
        fs::write(root.join("mod.rs"), "").unwrap();
        assert!(git(&root, &["add", "mod.rs"]).success());

        let db = Db::open_memory().unwrap();
        let first = crawl_worktree(&root, 100, &db);
        assert!(first.listed);
        assert_eq!(first.indexed, 1);
        assert!(first.changed, "the first crawl records the empty file");
        assert!(
            db.entities_under(&root.to_string_lossy())
                .unwrap()
                .is_empty(),
            "the hash marker is not an entity"
        );

        let second = crawl_worktree(&root, 100, &db);
        assert!(
            !second.changed,
            "an unchanged zero-entity file must not wake the UI on every crawl"
        );
    }

    /// THE-3520: a git that runs but exits nonzero (here: not a repository)
    /// must not count as a completed crawl, or a live watcher would skip the
    /// root as unchanged though nothing was indexed.
    #[test]
    fn failed_listing_is_not_a_completed_crawl() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        fs::write(root.join("lib.rs"), "pub fn orphan() {}\n").unwrap();

        let db = Db::open_memory().unwrap();
        let outcome = crawl_worktree(&root, 100, &db);
        assert!(outcome.listed, "git itself ran");
        assert!(
            !completed_crawl(&outcome),
            "a nonzero ls-files is not a completed crawl"
        );
        assert_eq!(outcome.indexed, 0);
    }

    #[test]
    fn failed_live_attempt_retries_after_debounce_not_on_every_refresh() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let print = crate::diff_watch::WatchPrint::for_test(17, 3);
        LAST_CRAWL.with(|times| {
            times
                .borrow_mut()
                .insert(root.clone(), std::time::Instant::now());
        });
        LAST_ATTEMPT_PRINT.with(|prints| {
            prints.borrow_mut().insert(root.clone(), None);
        });

        assert_eq!(due_for_print(&root, Some(print), false), Some(Some(print)));
        assert_eq!(
            due_for_print(&root, Some(print), false),
            None,
            "a failed attempt under this live print remains debounced"
        );
        LAST_CRAWL.with(|times| {
            times.borrow_mut().insert(
                root.clone(),
                std::time::Instant::now() - CRAWL_DEBOUNCE - std::time::Duration::from_secs(1),
            );
        });
        assert_eq!(
            due_for_print(&root, Some(print), false),
            Some(Some(print)),
            "the same print becomes retryable after the throttle"
        );
    }

    /// THE-3520: a tracked non-UTF-8 path is read through its raw bytes rather
    /// than a lossy U+FFFD name that does not exist on disk.
    #[test]
    fn crawl_indexes_non_utf8_tracked_path() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        assert!(git(temp.path(), &["init", "-q"]).success());
        let root = fs::canonicalize(temp.path()).unwrap();
        let name = crate::platform::path_from_git_bytes(b"\xff.rs").unwrap();
        fs::write(root.join(&name), "pub fn latin1_named() {}\n").unwrap();
        #[expect(clippy::disallowed_methods)]
        let added = thegn_core::util::git_cmd(&root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .arg("add")
            .arg(&name)
            .status()
            .unwrap();
        assert!(added.success());

        let db = Db::open_memory().unwrap();
        let outcome = crawl_worktree(&root, 100, &db);
        assert!(outcome.succeeded);
        assert_eq!(outcome.ts_files, 1);
        assert_eq!(outcome.indexed, 1, "the non-UTF-8 file was read");
        let rows = db.entities_under(&root.to_string_lossy()).unwrap();
        assert!(rows.iter().any(|row| row.name == "latin1_named"));
    }

    #[test]
    fn crawl_keeps_distinct_non_utf8_paths_through_the_missing_file_sweep() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        assert!(git(temp.path(), &["init", "-q"]).success());
        let root = fs::canonicalize(temp.path()).unwrap();
        let first = crate::platform::path_from_git_bytes(b"\xff.rs").unwrap();
        let second = crate::platform::path_from_git_bytes(b"\xfe.rs").unwrap();
        fs::write(root.join(&first), "pub fn first_path() {}\n").unwrap();
        fs::write(root.join(&second), "pub fn second_path() {}\n").unwrap();
        #[expect(clippy::disallowed_methods)]
        let added = thegn_core::util::git_cmd(&root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .arg("add")
            .arg(&first)
            .arg(&second)
            .status()
            .unwrap();
        assert!(added.success());

        let db = Db::open_memory().unwrap();
        use thegn_core::store::WorkspaceStore;
        let root_text = root.to_string_lossy().into_owned();
        db.put_worktree("test", &root_text, &root_text, "main", None, None)
            .unwrap();
        let first_pass = crawl_worktree(&root, 100, &db);
        assert_eq!(first_pass.indexed, 2);
        db.prune_stale_cache_slice(0, 512).unwrap();
        let rows = db
            .entities_under(&crate::platform::path_index_key(&root))
            .unwrap();
        assert!(rows.iter().any(|row| row.name == "first_path"));
        assert!(rows.iter().any(|row| row.name == "second_path"));
        assert_eq!(rows.len(), 2);
    }

    /// THE-3520: a crawl longer than the debounce must not let a second crawl
    /// of the same root start until the first one's task ends.
    #[test]
    fn production_trigger_refuses_an_in_flight_root() {
        let root = PathBuf::from("/build-host-1/in-flight-root");
        let other = PathBuf::from("/build-host-1/other-root");
        let first = InFlightCrawl::begin(&root).expect("first crawl starts");
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        maybe_spawn_crawl(true, Some(root.clone()), 100, &waker);
        assert!(
            crawl_in_flight(&root),
            "the production trigger did not release it"
        );
        let unrelated = InFlightCrawl::begin(&other).expect("other roots are independent");
        drop(first);
        assert!(!crawl_in_flight(&root));
        assert!(InFlightCrawl::begin(&root).is_some());
        drop(unrelated);
    }

    #[test]
    fn readers_relativize_rows_for_a_trailing_slash_root() {
        use thegn_core::semantic::EntityKind;

        let temp = tempfile::tempdir().unwrap();
        let canonical = fs::canonicalize(temp.path()).unwrap();
        let root = PathBuf::from(format!("{}/", canonical.display()));
        let file = canonical.join("src/lib.rs").to_string_lossy().into_owned();
        let db = Db::open_memory().unwrap();
        db.upsert_entity(&SemEntityRow {
            id: "lib-fn".into(),
            file,
            name: "library_fn".into(),
            kind: EntityKind::Function,
            start_line: 7,
            end_line: 7,
            source_hash: "hash".into(),
        })
        .unwrap();

        let filtered = load_repo_map(&root, 100, &db, Some("src/lib.rs"));
        assert_eq!(filtered.map.rows(10)[0].file, "src/lib.rs");
        let symbols = index_symbol_matches(&root, "library_fn", 10, &db);
        assert_eq!(symbols[0].0, "src/lib.rs");
    }
}
