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
use std::fmt;
use std::path::{Path, PathBuf};

use thegn_core::db::Db;
use thegn_core::remote::GitLoc;
use thegn_core::repo_map::{MapEntity, RepoMap};
use thegn_core::semantic::{self, Lang};
use thegn_core::semantic_graph::entity_id_at;
use thegn_core::store::{SemEntityRow, SemanticStore};

use termwiz::terminal::TerminalWaker;

/// A cheap, stable content hash for the source-changed skip check. The crawler
/// and graph builder wrap it in distinct state markers because only the latter
/// has completed LSP reference resolution.
fn source_hash(src: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    src.hash(&mut h);
    format!("{:016x}", h.finish())
}

/// The result of one crawl pass.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CrawlOutcome {
    /// Entity rows were written or pruned this pass (⇒ pulse the waker).
    pub changed: bool,
    /// Tree-sitter-served files present in the git listing (before the cap).
    pub ts_files: usize,
    /// Files actually parsed this pass (≤ the cap).
    pub indexed: usize,
    /// The listing exceeded the cap: the index is honestly partial.
    pub partial: bool,
    /// `git ls-files` ran (even if it listed nothing): the pass is complete, as
    /// opposed to a git that could not be run, which must be retried.
    pub listed: bool,
    /// Git could not provide a complete representable listing.
    pub unavailable: Option<GitListUnavailable>,
}

/// Why a git path listing cannot be used as a complete index input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitListUnavailable {
    GitUnavailable(String),
    CommandFailed,
    UnsupportedRoot,
    UnsupportedPath(String),
    InvalidListing(String),
}

impl fmt::Display for GitListUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GitUnavailable(reason) => write!(f, "git ls-files unavailable: {reason}"),
            Self::CommandFailed => f.write_str("git ls-files exited unsuccessfully"),
            Self::UnsupportedRoot => f.write_str("worktree root is not valid UTF-8"),
            Self::UnsupportedPath(reason) | Self::InvalidListing(reason) => f.write_str(reason),
        }
    }
}

/// The git-listed, tree-sitter-served files under `root`, as paths relative to
/// it. Tracked files only (`git ls-files`), so `.gitignore`d / vendored trees
/// are excluded by construction — the "walk the git listing, never readdir"
/// contract. NUL-separated so paths with spaces need no unquoting. `None` means
/// Git could not be run; command and parser failures carry diagnostics and are
/// distinct from a valid empty listing.
struct GitTsFiles {
    files: Vec<PathBuf>,
    succeeded: bool,
    error: Option<GitListUnavailable>,
}

const MAX_GIT_TS_FILE_RECORDS: usize = 100_000;
const MAX_GIT_TS_FILE_PATH_BYTES: usize = 32 * 1024;
const MAX_GIT_TS_FILE_OUTPUT_BYTES: usize = 64 * 1024 * 1024;

/// Parse the NUL-framed `git ls-files -z` response without lossy path decoding.
/// The semantic index stores file identities as UTF-8 SQLite text, so a path
/// outside that surface makes this listing unavailable instead of aliasing it
/// to another path through U+FFFD replacement.
fn parse_git_ts_files(stdout: &[u8]) -> anyhow::Result<Vec<PathBuf>> {
    anyhow::ensure!(
        stdout.len() <= MAX_GIT_TS_FILE_OUTPUT_BYTES,
        "git ls-files output exceeds the path-list byte limit"
    );
    if stdout.is_empty() {
        return Ok(Vec::new());
    }
    anyhow::ensure!(
        stdout.last() == Some(&0),
        "git ls-files returned a truncated NUL-framed path list"
    );

    let mut files = Vec::new();
    let mut seen = HashSet::new();
    for record in stdout[..stdout.len() - 1].split(|byte| *byte == 0) {
        anyhow::ensure!(!record.is_empty(), "git ls-files returned an empty path");
        anyhow::ensure!(
            record.len() <= MAX_GIT_TS_FILE_PATH_BYTES,
            "git ls-files path exceeds the path byte limit"
        );
        anyhow::ensure!(
            files.len() < MAX_GIT_TS_FILE_RECORDS,
            "git ls-files returned too many paths"
        );
        let path = std::str::from_utf8(record).map_err(|_| {
            anyhow::anyhow!(
                "git ls-files returned a non-UTF-8 path; semantic indexing cannot represent it losslessly"
            )
        })?;
        anyhow::ensure!(
            valid_git_relative_path(path),
            "git ls-files returned a non-relative or malformed path"
        );
        anyhow::ensure!(
            seen.insert(path.to_owned()),
            "git ls-files returned a duplicate path"
        );
        files.push(PathBuf::from(path));
    }
    Ok(files)
}

fn valid_git_relative_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        && !(cfg!(windows) && (path.contains('\\') || path.as_bytes().get(1) == Some(&b':')))
}

fn git_ts_files(root: &Path) -> Option<GitTsFiles> {
    if root.to_str().is_none() {
        return Some(GitTsFiles {
            files: Vec::new(),
            succeeded: false,
            error: Some(GitListUnavailable::UnsupportedRoot),
        });
    }
    let loc = match GitLoc::for_worktree_checked(root) {
        Ok(loc) => loc,
        Err(error) => {
            return Some(GitTsFiles {
                files: Vec::new(),
                succeeded: false,
                error: Some(GitListUnavailable::GitUnavailable(error)),
            });
        }
    };
    // off-loop: callers are the crawl's blocking task and CLI/MCP processes.
    let mut policy = thegn_core::git_run::GitPolicy::read(thegn_core::remote::GITLOC_READ_DEADLINE);
    policy.stdout_cap = MAX_GIT_TS_FILE_OUTPUT_BYTES + 1;
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let stdout = match loc.git_run(&["ls-files", "-z", "--deduplicate"], &policy, &cancel) {
        thegn_core::git_run::GitOutcome::Ok(bytes)
            if bytes.len() <= MAX_GIT_TS_FILE_OUTPUT_BYTES =>
        {
            bytes
        }
        thegn_core::git_run::GitOutcome::EmptyOk => Vec::new(),
        thegn_core::git_run::GitOutcome::Exit { .. } => {
            return Some(GitTsFiles {
                files: Vec::new(),
                succeeded: false,
                error: Some(GitListUnavailable::CommandFailed),
            });
        }
        _ => return None,
    };
    let files = match parse_git_ts_files(&stdout) {
        Ok(files) => files,
        Err(error) => {
            let reason = error.to_string();
            let error = if reason.contains("non-UTF-8 path")
                || reason.contains("non-relative or malformed path")
            {
                GitListUnavailable::UnsupportedPath(reason)
            } else {
                GitListUnavailable::InvalidListing(reason)
            };
            return Some(GitTsFiles {
                files: Vec::new(),
                succeeded: false,
                error: Some(error),
            });
        }
    };
    Some(GitTsFiles {
        files: files
            .into_iter()
            .filter(|rel| rel.to_str().and_then(Lang::from_path).is_some())
            .collect(),
        succeeded: true,
        error: None,
    })
}

/// Crawl `root`'s git-listed tree-sitter files into the entity index, capped at
/// `cap` files. Idempotent: unchanged files (by `source_hash`) are skipped, so a
/// re-crawl is cheap and safe to run inline or repeatedly. Best-effort — an
/// unreadable file is skipped, never fatal.
pub fn crawl_worktree(root: &Path, cap: usize, db: &Db) -> CrawlOutcome {
    let cap = cap.max(1);
    let Some(root_s) = root.to_str() else {
        return CrawlOutcome {
            changed: false,
            ts_files: 0,
            indexed: 0,
            partial: false,
            listed: false,
            unavailable: Some(GitListUnavailable::UnsupportedRoot),
        };
    };
    let listing = git_ts_files(root);
    let listed = listing.is_some();
    let succeeded = listing.as_ref().is_some_and(|listing| listing.succeeded);
    let unavailable = match &listing {
        Some(listing) => listing.error.clone(),
        None => Some(GitListUnavailable::GitUnavailable(
            "execution was unavailable".to_string(),
        )),
    };
    let files = listing.map_or_else(Vec::new, |listing| listing.files);
    let ts_files = files.len();
    let partial = ts_files > cap;
    let whole_listing: HashSet<String> = files
        .iter()
        .filter_map(|rel| root.join(rel).to_str().map(str::to_owned))
        .collect();

    let mut outcome = CrawlOutcome {
        changed: false,
        ts_files,
        indexed: 0,
        partial,
        listed,
        unavailable,
    };

    for rel in files.into_iter().take(cap) {
        let Some(lang) = rel.to_str().and_then(Lang::from_path) else {
            continue;
        };
        let abs = root.join(&rel);
        let Some(abs_s) = abs.to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(src) = std::fs::read_to_string(&abs) else {
            continue;
        };
        outcome.indexed += 1;
        // The version prefix invalidates rows written with the previous entity
        // ID algorithm, even when their source text has not changed.
        let content_hash = source_hash(&src);
        let hash = format!("semantic-index-v2:{content_hash}");
        let graph_hash = format!("semantic-graph-v4:{content_hash}");
        // The crawler's marker is deliberately distinct from the graph
        // builder's completion marker: the crawler does not query LSP. It can
        // still skip rows already completed by the builder for the same text.
        if db
            .file_source_hash(&abs_s)
            .ok()
            .flatten()
            .is_some_and(|stored| stored == hash || stored == graph_hash)
        {
            continue;
        }
        let entities = semantic::parse_entities(&src, lang);
        let rows: Vec<SemEntityRow> = entities
            .iter()
            .map(|e| SemEntityRow {
                id: entity_id_at(root_s, &abs_s, &e.name, e.kind, e.start_line),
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
        match db.prune_unlisted_semantic_files(root_s, &whole_listing) {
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
    /// Git could not provide a complete representable file listing.
    pub unavailable: Option<GitListUnavailable>,
}

pub fn load_repo_map(root: &Path, cap: usize, db: &Db, file_filter: Option<&str>) -> MapLoad {
    let Some(root_s) = root.to_str() else {
        return MapLoad {
            map: RepoMap::new(Vec::new(), false),
            has_ts_files: false,
            unavailable: Some(GitListUnavailable::UnsupportedRoot),
        };
    };

    // Inline first-use crawl when the index is empty for this worktree.
    let mut rows = db.entities_under(root_s).unwrap_or_default();
    let listing = git_ts_files(root);
    let unavailable = match &listing {
        Some(listing) => listing.error.clone(),
        None => Some(GitListUnavailable::GitUnavailable(
            "execution was unavailable".to_string(),
        )),
    };
    let mut ts_files = listing
        .as_ref()
        .filter(|listing| listing.succeeded)
        .map_or(0, |listing| listing.files.len());
    if rows.is_empty() && ts_files > 0 {
        let outcome = crawl_worktree(root, cap, db);
        ts_files = outcome.ts_files;
        rows = db.entities_under(root_s).unwrap_or_default();
    }
    load_map_from_rows(
        root_s,
        cap,
        db,
        file_filter,
        rows,
        Some(ts_files),
        unavailable,
    )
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
    let root_s = root
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("worktree root is not valid UTF-8"))?;
    if let Some(db) = db {
        match db.entities_under(root_s) {
            Ok(rows) if !rows.is_empty() => {
                let listing = git_ts_files(root);
                let unavailable = match &listing {
                    Some(listing) => listing.error.clone(),
                    None => Some(GitListUnavailable::GitUnavailable(
                        "execution was unavailable".to_string(),
                    )),
                };
                let count = listing
                    .as_ref()
                    .filter(|listing| listing.succeeded)
                    .map(|listing| listing.files.len());
                return Ok(load_map_from_rows(
                    root_s,
                    cap,
                    db,
                    file_filter,
                    rows,
                    count,
                    unavailable,
                ));
            }
            Ok(_) => {}
            Err(error) if missing_sem_entity_table(&error) => {}
            Err(error) => return Err(error),
        }
    }

    let scratch = Db::open_memory()?;
    let outcome = crawl_worktree(root, cap, &scratch);
    let rows = scratch.entities_under(root_s)?;
    Ok(load_map_from_rows(
        root_s,
        cap,
        &scratch,
        file_filter,
        rows,
        Some(outcome.ts_files),
        outcome.unavailable,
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
    root_s: &str,
    cap: usize,
    db: &Db,
    file_filter: Option<&str>,
    rows: Vec<SemEntityRow>,
    listed_ts_files: Option<usize>,
    unavailable: Option<GitListUnavailable>,
) -> MapLoad {
    let ts_files = listed_ts_files.unwrap_or(0);
    let partial = ts_files > cap.max(1);
    let degrees: std::collections::HashMap<String, u32> = db
        .caller_degrees()
        .unwrap_or_default()
        .into_iter()
        .collect();

    let root_prefix = format!("{}/", root_s.trim_end_matches('/'));
    let want_file = file_filter.map(|f| f.trim_start_matches("./").to_string());
    let mut entities: Vec<MapEntity> = Vec::new();
    for r in rows {
        let rel = r
            .file
            .strip_prefix(&root_prefix)
            .unwrap_or(&r.file)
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
    let has_ts_files = ts_files > 0 || (unavailable.is_some() && !entities.is_empty());
    MapLoad {
        map: RepoMap::new(entities, partial),
        has_ts_files,
        unavailable,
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
}

/// The change print at which each root's crawl last COMPLETED. The crawl reads
/// the git file listing and every indexed file's content, so its inputs are
/// exactly what the watcher's generation covers (index writes, file edits): an
/// unchanged print needs no crawl, however long ago the last one was. Without a
/// live watcher the 20 s debounce is the only gate, as before.
static CRAWLED: crate::diff_watch::Seen = crate::diff_watch::Seen::new();

/// Whether the active root is due for a crawl: never crawled this session, or
/// its debounce elapsed (and, under a live watcher, something changed since the
/// last completed crawl). Records the decision (marks it crawled now) so the same
/// tick's repeat refreshes don't re-trigger. Returns the print to record once
/// the crawl completes.
fn due(root: &Path) -> Option<Option<crate::diff_watch::WatchPrint>> {
    let (print, unchanged) = CRAWLED.check(root);
    if unchanged {
        return None;
    }
    // The first crawl under a live print is the catch-up for the print-less
    // startup crawl (see `Seen::marked`): due now, whatever the debounce says.
    let catch_up = print.is_some() && !CRAWLED.marked(root);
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
    let Some(print) = due(&cwd) else {
        return;
    };
    let waker = waker.clone();
    tokio::task::spawn_blocking(move || {
        let _qos = crate::platform::qos::scoped(crate::platform::qos::Qos::Background);
        let Ok(db) = Db::open() else {
            return;
        };
        let outcome = crawl_worktree(&cwd, cap, &db);
        // A listing that could not be read yields an empty pass, which is not a
        // completed crawl: leave it unrecorded so the next due tick retries.
        if outcome.listed {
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
    let Some(root_s) = root.to_str() else {
        return Vec::new();
    };
    let root_prefix = format!("{}/", root_s.trim_end_matches('/'));
    let needle = query.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut seen: HashSet<(String, u32)> = HashSet::new();
    for r in db.entities_under(root_s).unwrap_or_default() {
        if out.len() >= max {
            break;
        }
        if !needle.is_empty() && !r.name.to_ascii_lowercase().contains(&needle) {
            continue;
        }
        let rel = r
            .file
            .strip_prefix(&root_prefix)
            .unwrap_or(&r.file)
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

    #[test]
    fn ls_files_parser_keeps_delimiters_and_rejects_unsupported_records() {
        assert_eq!(
            parse_git_ts_files(b"src/a\nb.rs\0src/c\td.rs\0").unwrap(),
            vec![PathBuf::from("src/a\nb.rs"), PathBuf::from("src/c\td.rs")]
        );

        for (output, expected) in [
            (&b"src/file.rs"[..], "truncated NUL-framed"),
            (&b"src/file.rs\0\0"[..], "empty path"),
            (&b"src/file.rs\0src/file.rs\0"[..], "duplicate path"),
            (&b"src/bad-\xff.rs\0"[..], "non-UTF-8 path"),
            (&b"../outside.rs\0"[..], "non-relative"),
            (&b"src/../outside.rs\0"[..], "non-relative"),
            (&b"/absolute.rs\0"[..], "non-relative"),
        ] {
            let error = parse_git_ts_files(output).unwrap_err().to_string();
            assert!(error.contains(expected), "{output:?}: {error}");
        }
    }

    #[test]
    fn ls_files_parser_enforces_path_and_record_budgets() {
        let mut long_path = vec![b'x'; MAX_GIT_TS_FILE_PATH_BYTES + 1];
        long_path.push(0);
        assert!(
            parse_git_ts_files(&long_path)
                .unwrap_err()
                .to_string()
                .contains("path exceeds")
        );

        let mut within_limit = Vec::with_capacity(MAX_GIT_TS_FILE_RECORDS * 16);
        for index in 0..MAX_GIT_TS_FILE_RECORDS {
            within_limit.extend_from_slice(format!("path-{index:06}.rs\0").as_bytes());
        }
        assert_eq!(
            parse_git_ts_files(&within_limit).unwrap().len(),
            MAX_GIT_TS_FILE_RECORDS
        );
        within_limit.extend_from_slice(b"path-over-limit.rs\0");
        assert!(
            parse_git_ts_files(&within_limit)
                .unwrap_err()
                .to_string()
                .contains("too many paths")
        );

        let oversized = vec![b'x'; MAX_GIT_TS_FILE_OUTPUT_BYTES + 1];
        assert!(
            parse_git_ts_files(&oversized)
                .unwrap_err()
                .to_string()
                .contains("byte limit")
        );
    }

    #[cfg(unix)]
    #[test]
    fn unsupported_native_path_reaches_map_consumer_and_preserves_cached_rows() {
        use std::os::unix::ffi::OsStringExt;
        use thegn_core::semantic::EntityKind;

        let temp = tempfile::tempdir().unwrap();
        assert!(git(temp.path(), &["init", "-q"]).success());
        let root = fs::canonicalize(temp.path()).unwrap();
        let unsupported = root.join(std::ffi::OsString::from_vec(b"bad-\xff.rs".to_vec()));
        fs::write(&unsupported, "pub fn unsupported() {}\n").unwrap();
        fs::write(root.join("cached.rs"), "pub fn cached() {}\n").unwrap();
        assert!(git(&root, &["add", "-A"]).success());

        let db = Db::open_memory().unwrap();
        let cached_file = root.join("cached.rs").to_string_lossy().into_owned();
        db.upsert_entity(&SemEntityRow {
            id: "cached-row".into(),
            file: cached_file,
            name: "cached_entity".into(),
            kind: EntityKind::Function,
            start_line: 1,
            end_line: 1,
            source_hash: "cached-hash".into(),
        })
        .unwrap();

        let outcome = crawl_worktree(&root, 100, &db);
        assert!(outcome.listed);
        assert!(!outcome.changed);
        let loaded = load_repo_map(&root, 100, &db, None);
        assert!(
            loaded
                .unavailable
                .as_ref()
                .is_some_and(|reason| matches!(reason, GitListUnavailable::UnsupportedPath(_)))
        );
        assert_eq!(loaded.map.rows(10)[0].name, "cached_entity");
        assert_eq!(db.entities_under(&root.to_string_lossy()).unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn crawl_keeps_delimiter_bearing_paths_as_distinct_rows() {
        let temp = tempfile::tempdir().unwrap();
        assert!(git(temp.path(), &["init", "-q"]).success());
        let root = fs::canonicalize(temp.path()).unwrap();
        let first = PathBuf::from("src/line\nbreak.rs");
        let second = PathBuf::from("src/tab\tname.rs");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join(&first), "pub fn first_entity() {}\n").unwrap();
        fs::write(root.join(&second), "pub fn second_entity() {}\n").unwrap();
        assert!(git(&root, &["add", "-A"]).success());

        let db = Db::open_memory().unwrap();
        let outcome = crawl_worktree(&root, 100, &db);
        assert_eq!(outcome.indexed, 2);
        let rows = db.entities_under(&root.to_string_lossy()).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .any(|row| row.file.ends_with("/src/line\nbreak.rs"))
        );
        assert!(
            rows.iter()
                .any(|row| row.file.ends_with("/src/tab\tname.rs"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn invalid_native_root_cannot_alias_a_valid_replacement_character_root() {
        use std::os::unix::ffi::OsStringExt;
        use thegn_core::semantic::EntityKind;

        let temp = tempfile::tempdir().unwrap();
        let valid = temp.path().join("root-\u{fffd}");
        let invalid = temp
            .path()
            .join(std::ffi::OsString::from_vec(b"root-\xff".to_vec()));
        fs::create_dir(&valid).unwrap();
        fs::create_dir(&invalid).unwrap();
        assert_eq!(valid.to_string_lossy(), invalid.to_string_lossy());

        let db = Db::open_memory().unwrap();
        db.upsert_entity(&SemEntityRow {
            id: "valid-root-row".into(),
            file: valid.join("cached.rs").to_string_lossy().into_owned(),
            name: "valid_root_entity".into(),
            kind: EntityKind::Function,
            start_line: 1,
            end_line: 1,
            source_hash: "seeded".into(),
        })
        .unwrap();

        let valid_map = load_repo_map(&valid, 10, &db, None);
        let invalid_map = load_repo_map(&invalid, 10, &db, None);
        assert_eq!(valid_map.map.rows(10)[0].name, "valid_root_entity");
        assert!(matches!(
            invalid_map.unavailable,
            Some(GitListUnavailable::UnsupportedRoot)
        ));
        assert!(invalid_map.map.is_empty());
    }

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
