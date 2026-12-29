//! Semantic blast-radius graph **builder** (items 313/316) — the I/O half that
//! feeds the pure [`thegn_core::semantic_graph`] logic and persists the graph
//! behind the [`SemanticStore`] seam.
//!
//! Runs entirely off the event loop (`spawn_blocking`): for each changed entity
//! in the active worktree's `git diff HEAD`, it asks the warm LSP client for
//! `textDocument/references`, resolves each caller location back to the entity
//! that encloses it (tree-sitter spans), and writes `caller → callee` edges.
//! The footer and the `blast_radius` MCP tool only ever *read* the persisted
//! graph. Incremental: a file whose `source_hash` is unchanged is skipped.
//!
//! Strictly additive: with `[lsp]` off / no server / an unserved language, no
//! edges are written and every reader falls back — see the module tests and the
//! `semantic-graph` capability spec.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::Path;

use thegn_core::db::Db;
use thegn_core::remote::GitLoc;
use thegn_core::semantic::{self, Entity, EntitySummary, Lang};
#[cfg(test)]
use thegn_core::semantic_graph::entity_id;
use thegn_core::semantic_graph::{
    BlastRadius, CallerRef, ChangedEntity, compute_blast_radius, entity_id_at, is_test_entity,
};
use thegn_core::store::{SemEdgeRow, SemEntityRow, SemanticStore};
use thegn_svc::lsp::{CancelToken, LspError, Position, path_to_uri_os};

use termwiz::terminal::TerminalWaker;

use crate::lsp::LspInner;

/// Most changed files we process in one build (mirrors the hydration cap so a
/// sprawling change never balloons the LSP work).
const MAX_CHANGED_FILES: usize = 50;

type BlastInput = (
    Vec<ChangedEntity>,
    std::collections::BTreeMap<String, Vec<CallerRef>>,
);

/// A cheap, stable content hash for the source-changed skip check.
fn source_hash(src: &str) -> String {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    src.hash(&mut h);
    format!("{:016x}", h.finish())
}

/// Debounce between graph builds — cheap because unchanged-source files are
/// skipped, so this only guards against churn during rapid edits.
const BUILD_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(1500);

thread_local! {
    /// Last build time, kept here (not in `run.rs`) so the loop hook is one call
    /// with no extra loop-local state. The event loop is single-threaded.
    static LAST_BUILD: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
}

/// The change print at which each worktree's graph last finished building. The
/// build is a pure function of the tree (`git diff HEAD` + file contents, with
/// unchanged sources skipped), so an unchanged print needs no new build; the
/// loop's per-tick trigger used to fork `git diff HEAD` every 5 s regardless
/// (THE-718). A path with no live watcher never skips.
static BUILT: crate::diff_watch::Seen = crate::diff_watch::Seen::new();
static BUILD_CANCEL: std::sync::Mutex<Option<(std::path::PathBuf, CancelToken)>> =
    std::sync::Mutex::new(None);
static BUILD_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn supersede_build(root: &Path) -> Option<(CancelToken, u64)> {
    let mut current = BUILD_CANCEL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((previous_root, previous)) = current.as_ref()
        && previous_root == root
        && !previous.is_cancelled()
    {
        return None;
    }
    if let Some((_, previous)) = current.as_ref() {
        previous.cancel();
    }
    let token = CancelToken::new();
    let generation = BUILD_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    *current = Some((root.to_path_buf(), token.clone()));
    Some((token, generation))
}

fn finish_build(root: &Path, generation: u64) {
    let mut current = BUILD_CANCEL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if current.as_ref().is_some_and(|(current_root, _)| {
        current_root == root
            && BUILD_GENERATION.load(std::sync::atomic::Ordering::Relaxed)
                == generation.wrapping_add(1)
    }) {
        *current = None;
    }
}

/// Loop-side trigger: rebuild the active worktree's graph off the event loop
/// when `should` (LSP enabled ∧ its diff refreshed), throttled. Kept out of
/// `run.rs` (god-file ratchet); the loop calls this in one statement.
pub(crate) fn maybe_spawn_build(
    should: bool,
    cwd: Option<std::path::PathBuf>,
    lsp: std::sync::Arc<LspInner>,
    waker: &TerminalWaker,
) {
    if !should {
        return;
    }
    if LAST_BUILD
        .get()
        .is_some_and(|t| t.elapsed() < BUILD_DEBOUNCE)
    {
        return;
    }
    let Some(cwd) = cwd else {
        return;
    };
    let (print, unchanged) = BUILT.check(&cwd);
    if unchanged {
        return;
    }
    LAST_BUILD.set(Some(std::time::Instant::now()));
    spawn_graph_build(cwd, lsp, waker.clone(), print);
}

/// Spawn an off-loop build of the worktree's blast-radius graph. Best-effort:
/// pulses the waker only when the graph changed (so the footer re-hydrates).
pub(crate) fn spawn_graph_build(
    root: std::path::PathBuf,
    lsp: std::sync::Arc<LspInner>,
    waker: TerminalWaker,
    print: Option<crate::diff_watch::WatchPrint>,
) {
    let Some((cancel, generation)) = supersede_build(&root) else {
        return;
    };
    tokio::task::spawn_blocking(move || {
        // Released on unwind too: a panicking build must not leave its live
        // token in `BUILD_CANCEL`, which would refuse every later build of
        // this root.
        let _slot = BuildSlot {
            root: root.clone(),
            generation,
        };
        if let Ok(db) = Db::open() {
            // `None` = the diff could not be read: not a completed pass, so it is
            // not recorded and the next tick retries.
            if let Some(changed) = build_graph(&root, &lsp, &db, &cancel) {
                BUILT.mark(&root, print);
                if changed {
                    let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
                }
            }
        }
    });
}

/// One spawned build's claim on `BUILD_CANCEL`; dropping it finishes the build.
struct BuildSlot {
    root: std::path::PathBuf,
    generation: u64,
}

impl Drop for BuildSlot {
    fn drop(&mut self) {
        finish_build(&self.root, self.generation);
    }
}

fn invalidate_file_hash(db: &Db, root: &str, file: &str, entities: &[Entity]) {
    let rows = entity_rows(root, file, entities, "");
    if let Err(error) = db.replace_file_entities(file, &rows) {
        tracing::debug!(target: "thegn::blast_radius", %error, file, "failed to invalidate cancelled blast-radius file hash");
    }
}

fn invalidate_cancelled_file(
    db: &Db,
    cancel: &CancelToken,
    root: &str,
    file: &str,
    entities: &[Entity],
) -> bool {
    if !cancel.is_cancelled() {
        return false;
    }
    invalidate_file_hash(db, root, file, entities);
    true
}

/// The caller rows one changed file contributes, with repeats folded away.
///
/// A caller that references a callee N times (or several changed callees of
/// the file) comes back from the server as N locations. Each entity upsert is
/// its own SQLite transaction, so writing one per location made a hot symbol's
/// build cost one commit per reference instead of one per caller.
///
/// Upserts are folded per `(file, name, kind)` declaration group, keeping each
/// change of declaration id. `Db::upsert_entity` remaps and deletes the sole
/// other id in that group, so folding distinct same-named declarations by id
/// alone would change which declaration survives and can drop its edges.
#[derive(Default)]
struct CallerRows {
    upserts: Vec<SemEntityRow>,
    edges: Vec<SemEdgeRow>,
    last_caller_by_decl: HashMap<(String, String, &'static str), String>,
    seen_edges: std::collections::HashSet<(String, String)>,
}

impl CallerRows {
    /// Record one `caller → callee` reference found in `caller_file`.
    fn record(
        &mut self,
        root: &str,
        caller_file: &str,
        caller: &Entity,
        caller_hash: &str,
        callee_id: &str,
    ) {
        let caller_id = entity_id_at(
            root,
            caller_file,
            &caller.name,
            caller.kind,
            caller.start_line,
        );
        let decl_key = (
            caller_file.to_string(),
            caller.name.clone(),
            caller.kind.as_db_str(),
        );
        if self.last_caller_by_decl.get(&decl_key).map(String::as_str) != Some(caller_id.as_str()) {
            self.upserts.push(SemEntityRow {
                id: caller_id.clone(),
                file: caller_file.to_string(),
                name: caller.name.clone(),
                kind: caller.kind,
                start_line: caller.start_line,
                end_line: caller.end_line,
                source_hash: caller_hash.to_string(),
            });
            self.last_caller_by_decl.insert(decl_key, caller_id.clone());
        }
        if !self
            .seen_edges
            .insert((caller_id.clone(), callee_id.to_string()))
        {
            return;
        }
        let is_test = is_test_entity(caller_file, &caller.name);
        self.edges.push(SemEdgeRow {
            src_id: caller_id,
            dst_id: callee_id.to_string(),
            kind: if is_test { "test" } else { "ref" }.to_string(),
        });
    }
}

/// A parsed source file: its content hash + tree-sitter entities (full 1-based
/// inclusive line spans, used to resolve a caller line to its enclosing entity).
struct FileParse {
    hash: String,
    entities: Vec<Entity>,
}

/// Build (incrementally) the worktree's blast-radius graph from `git diff HEAD`.
/// Returns `Some(true)` if any edges were (re)written, `Some(false)` for a
/// completed pass that wrote none, and `None` when the diff could not be read.
fn build_graph(root: &Path, lsp: &LspInner, db: &Db, cancel: &CancelToken) -> Option<bool> {
    build_graph_with_file_persist_hook(root, lsp, db, cancel, || {})
}

fn build_graph_with_file_persist_hook(
    root: &Path,
    lsp: &LspInner,
    db: &Db,
    cancel: &CancelToken,
    after_file_persist: impl FnMut(),
) -> Option<bool> {
    let loc = GitLoc::for_worktree(root);
    build_graph_with_loc_and_file_persist_hook(root, &loc, lsp, db, cancel, after_file_persist)
}

fn build_graph_with_loc_and_file_persist_hook(
    root: &Path,
    loc: &GitLoc,
    lsp: &LspInner,
    db: &Db,
    cancel: &CancelToken,
    mut after_file_persist: impl FnMut(),
) -> Option<bool> {
    // The diff's changed paths name files on the location's machine; joining
    // them to the host-side root would read unrelated local source. A remote
    // or provider worktree completes as an empty graph pass.
    if !matches!(loc, GitLoc::Local(_)) {
        return Some(false);
    }
    let root_s = root.to_string_lossy().into_owned();
    let diff = head_diff_text(loc)?;
    let files = thegn_core::patch::parse_patch(&diff);
    if files.is_empty() || files.len() > MAX_CHANGED_FILES {
        return Some(false);
    }

    // Per-file parse cache, keyed by absolute path (caller files are re-used
    // across changed callees).
    let mut cache: HashMap<std::path::PathBuf, FileParse> = HashMap::new();
    let mut changed_any = false;

    for f in &files {
        if cancel.is_cancelled() {
            return None;
        }
        let Some(lang) = Lang::from_path(&f.new_path) else {
            continue;
        };
        let abs = root.join(&f.new_path);
        let abs_s = abs.to_string_lossy().into_owned();
        // The path comes from the diff of a repository we do not trust: a
        // tracked link (or a special file) must not be read through.
        let Some(src) = read_worktree_source(root, &abs, MAX_SOURCE_BYTES) else {
            continue;
        };
        let hash = source_hash(&src);
        // The prefix invalidates hashes written before outgoing edges were
        // reconciled. Those entries must pass through reconciliation once.
        let completed_hash = format!("semantic-graph-v4:{hash}");
        if db.file_source_hash(&abs_s).ok().flatten().as_deref() == Some(completed_hash.as_str()) {
            continue;
        }

        let file_entities = semantic::parse_entities(&src, lang);
        // Attribute the diff over the entities just parsed: one tree-sitter
        // parse per changed file, not two.
        let changed = semantic::entities_for_diff_in(&file_entities, &f.hunks);

        // Persist entities with an incomplete marker. The completed hash is
        // recorded only after all outgoing edges have been reconciled.
        let rows = entity_rows(&root_s, &abs_s, &file_entities, "");
        let _ = db.replace_file_entities(&abs_s, &rows); // best-effort: cache write: the symbol graph is derived state; the DB is a cache
        after_file_persist();
        if invalidate_cancelled_file(db, cancel, &root_s, &abs_s, &file_entities) {
            return None;
        }
        // Seed the cache with the just-parsed data (avoids a re-read below).
        cache.insert(
            abs.clone(),
            FileParse {
                // Caller upserts must not make a later changed-file turn look
                // reconciled before that file has had its own pass.
                hash: hash.clone(),
                entities: file_entities.clone(),
            },
        );

        // Outgoing edges from this re-parsed caller file to callees that are not
        // re-queried below would otherwise outlive a dropped call.
        match prune_stale_caller_edges(db, &root_s, &abs_s, &src, &file_entities) {
            Ok(removed) => changed_any |= removed,
            Err(error) => {
                tracing::debug!(target: "thegn::blast_radius", %error, file = %abs_s, "failed to reconcile outgoing semantic edges");
                return None;
            }
        }

        if changed.is_empty() {
            let rows = entity_rows(&root_s, &abs_s, &file_entities, &completed_hash);
            // A zero-entity file still records its hash so it is skipped while unchanged.
            let persisted = if rows.is_empty() {
                db.replace_file_without_entities(&abs_s, &completed_hash)
            } else {
                db.replace_file_entities(&abs_s, &rows)
            };
            if persisted.is_err() {
                return None;
            }
            continue;
        }

        // A server is required for edges; without one, entities+hash are still
        // recorded above so the footer's intra-diff summary is unaffected. The
        // semantic graph is tree-sitter-tier (the `Lang::from_path` guard above),
        // so the registry key here always maps to a grammar too.
        let Some(key) = lsp.resolve_key(&f.new_path) else {
            continue;
        };
        let client = match lsp.client_with_cancel(root, &key, Some(cancel)) {
            Ok(client) => client,
            Err(LspError::Cancelled) => {
                invalidate_cancelled_file(db, cancel, &root_s, &abs_s, &file_entities);
                return None;
            }
            Err(LspError::Overloaded) => {
                tracing::debug!(target: "thegn::lsp", file = %f.new_path, "blast radius skipped an overloaded LSP file");
                continue;
            }
            Err(_) => continue,
        };
        let uri = path_to_uri_os(&abs);
        let _ = client.did_open(&uri, &src); // best-effort: LSP did_open is advisory: a missed open just means the server discovers the file itself
        // Precise name (selectionRange) positions for the references query.
        let symbols = match client.document_symbols_with(&uri, cancel) {
            Ok(symbols) => symbols,
            Err(LspError::Cancelled) => {
                invalidate_cancelled_file(db, cancel, &root_s, &abs_s, &file_entities);
                return None;
            }
            Err(LspError::Overloaded) => {
                tracing::debug!(target: "thegn::lsp", file = %f.new_path, "blast radius skipped an overloaded LSP file");
                continue;
            }
            Err(_) => continue,
        };

        let mut callee_ids: Vec<String> = Vec::new();
        let mut callers = CallerRows::default();
        let mut file_overloaded = false;

        for ch in &changed {
            // The full-span entity for this change (same (name, start_line) key).
            let Some(ent) = file_entities
                .iter()
                .find(|e| e.name == ch.name && e.start_line == ch.start_line)
            else {
                continue;
            };
            let callee_id = entity_id_at(&root_s, &abs_s, &ent.name, ent.kind, ent.start_line);
            callee_ids.push(callee_id.clone());
            // Query position = the symbol's name; fall back is to skip (a
            // keyword-position query yields no references for most servers).
            let Some(pos) = symbol_pos(&symbols, &ent.name, ent.start_line, ent.end_line) else {
                continue;
            };
            if cancel.is_cancelled() {
                invalidate_cancelled_file(db, cancel, &root_s, &abs_s, &file_entities);
                return None;
            }
            let locs = match client.references_with(&uri, pos, cancel) {
                Ok(locs) => locs,
                Err(LspError::Cancelled) => {
                    invalidate_cancelled_file(db, cancel, &root_s, &abs_s, &file_entities);
                    return None;
                }
                Err(LspError::Overloaded) => {
                    file_overloaded = true;
                    continue;
                }
                Err(_) => continue,
            };
            for l in locs {
                if l.scope == thegn_svc::lsp::LocationScope::Outside {
                    continue;
                }
                let cline = l.line_1based();
                let cpath = l.path;
                // Skip self-references within the callee's own body.
                if cpath == abs && ent.contains(cline) {
                    continue;
                }
                ensure_parsed(&mut cache, root, &cpath);
                let Some(parse) = cache.get(&cpath) else {
                    continue;
                };
                let cfile = cpath.to_string_lossy().into_owned();
                // Innermost enclosing entity (last-by-start), mirroring the core
                // mapper's rule.
                let Some(caller) = parse.entities.iter().rev().find(|e| e.contains(cline)) else {
                    continue;
                };
                callers.record(&root_s, &cfile, caller, &parse.hash, &callee_id);
            }
        }

        if file_overloaded {
            tracing::debug!(target: "thegn::lsp", file = %f.new_path, "blast radius skipped overloaded references in an LSP file");
        }

        for c in &callers.upserts {
            let _ = db.upsert_entity(c); // best-effort: cache write: the symbol graph is derived state; the DB is a cache
        }
        let _ = db.replace_edges_for_dsts(&callee_ids, &callers.edges); // best-effort: cache write: the symbol graph is derived state; the DB is a cache
        let rows = entity_rows(&root_s, &abs_s, &file_entities, &completed_hash);
        // A zero-entity file still records its hash so it is skipped while unchanged.
        let persisted = if rows.is_empty() {
            db.replace_file_without_entities(&abs_s, &completed_hash)
        } else {
            db.replace_file_entities(&abs_s, &rows)
        };
        if persisted.is_err() {
            return None;
        }
        changed_any = true;
    }

    Some(changed_any)
}

/// Drop the outgoing edges of a just re-parsed caller file whose caller entity
/// no longer mentions the callee's name. `replace_edges_for_dsts` only rewrites
/// the incoming edges of callees in changed files, so without this a caller
/// that drops its call to an unchanged (or hash-skipped) callee keeps the old
/// edge. Edges whose caller still names the callee are kept: deleting them
/// would lose true callers of a callee this pass does not re-query. Returns
/// whether any edge was removed.
fn prune_stale_caller_edges(
    db: &Db,
    root: &str,
    abs_file: &str,
    src: &str,
    entities: &[Entity],
) -> anyhow::Result<bool> {
    let edges = db.edges_from_file(abs_file)?;
    prune_edge_rows(edges, root, abs_file, src, entities, |stale| {
        db.delete_edges(stale)
    })
}

fn prune_edge_rows(
    edges: Vec<(SemEdgeRow, String)>,
    root: &str,
    abs_file: &str,
    src: &str,
    entities: &[Entity],
    delete_edges: impl FnOnce(&[(String, String)]) -> anyhow::Result<()>,
) -> anyhow::Result<bool> {
    if edges.is_empty() {
        return Ok(false);
    }
    let lines: Vec<&str> = src.lines().collect();
    let by_id: HashMap<String, &Entity> = entities
        .iter()
        .map(|e| {
            (
                entity_id_at(root, abs_file, &e.name, e.kind, e.start_line),
                e,
            )
        })
        .collect();
    let stale: Vec<(String, String)> = edges
        .into_iter()
        .filter(|(edge, callee_name)| {
            by_id
                .get(&edge.src_id)
                .is_some_and(|caller| !entity_mentions(&lines, caller, callee_name))
        })
        .map(|(edge, _)| (edge.src_id, edge.dst_id))
        .collect();
    if stale.is_empty() {
        return Ok(false);
    }
    delete_edges(&stale)?;
    Ok(true)
}

/// Whether `entity`'s 1-based inclusive line span in `lines` contains `name`
/// as a whole identifier token.
fn entity_mentions(lines: &[&str], entity: &Entity, name: &str) -> bool {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    if name.is_empty() {
        return true;
    }
    let start = entity.start_line.saturating_sub(1) as usize;
    let end = (entity.end_line as usize).min(lines.len());
    lines
        .get(start..end)
        .unwrap_or_default()
        .iter()
        .any(|line| {
            line.match_indices(name).any(|(at, _)| {
                let before = line[..at].chars().next_back();
                let after = line[at + name.len()..].chars().next();
                !before.is_some_and(is_ident) && !after.is_some_and(is_ident)
            })
        })
}

/// Read the semantic graph's diff. A failing diff is an empty completed pass
/// when HEAD is unborn, or when the diff exceeds the probe's output bound (a
/// lockfile or generated-file change): retrying would re-fork the same oversized
/// diff on every refresh. Other failures must remain retryable.
fn head_diff_text(loc: &GitLoc) -> Option<String> {
    // Same sanitized flags the semantic footer uses so the patch parses cleanly.
    // off-loop: this runs inside `spawn_graph_build`'s blocking task.
    let out = crate::bounded_git_probe::capture(
        loc.git_command(&[
            "-c",
            "diff.noprefix=false",
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "-U3",
            "HEAD",
        ]),
        None,
        "blast-radius diff",
    );
    match out {
        Ok(stdout) => return Some(String::from_utf8_lossy(&stdout).trim().to_string()),
        Err(error) if error.kind() == crate::bounded_git_probe::ProbeErrorKind::OutputLimit => {
            tracing::debug!(target: "thegn::blast_radius", %error, "blast-radius diff exceeds the probe bound; skipping the graph pass");
            return Some(String::new());
        }
        Err(_) => {}
    }

    let head = crate::bounded_git_probe::capture_capability(
        loc.git_command(&["rev-parse", "--verify", "-q", "HEAD^{commit}"]),
        std::time::Duration::from_secs(5),
        16 * 1024,
    )
    .ok()?;
    if head.status.success() {
        None
    } else {
        Some(String::new())
    }
}

/// Largest source file the graph reads. A changed path names whatever the
/// worktree holds there, so the read is bounded like every other probe.
const MAX_SOURCE_BYTES: u64 = 8 * 1024 * 1024;

/// Read a source file for the graph only if it is a regular file that
/// resolves inside the worktree and is at most `max_bytes` long. The path is
/// repository-controlled (a diff's changed path, or a caller location): a
/// link out of the worktree, a device or FIFO, or an oversized file yields
/// `None`, so nothing outside the worktree is parsed, persisted or sent to the
/// language server and one path cannot exhaust memory or block the build.
fn read_worktree_source(root: &Path, abs: &Path, max_bytes: u64) -> Option<String> {
    read_worktree_source_with(root, abs, max_bytes, || {})
}

fn read_worktree_source_with(
    root: &Path,
    abs: &Path,
    max_bytes: u64,
    before_open: impl FnOnce(),
) -> Option<String> {
    let rel = abs.strip_prefix(root).ok()?;
    before_open();
    let file = match crate::platform::open_beneath::open_regular_beneath(root, rel) {
        Ok(file) => file,
        // Non-Unix targets have no pinned beneath-root lookup yet; keep local
        // graph reads working with the canonical containment check and the
        // nonblocking final-component open.
        Err(error) if error.kind() == std::io::ErrorKind::Unsupported => {
            return read_worktree_source_path_fallback(root, abs, max_bytes);
        }
        Err(_) => return None,
    };
    read_source_file(file, max_bytes)
}

fn read_worktree_source_path_fallback(root: &Path, abs: &Path, max_bytes: u64) -> Option<String> {
    let canonical_root = std::fs::canonicalize(root).ok()?;
    let canonical_file = std::fs::canonicalize(abs).ok()?;
    if !canonical_file.starts_with(&canonical_root) {
        return None;
    }
    let file = crate::platform::open_read_nonblocking_nofollow(&canonical_file).ok()?;
    read_source_file(file, max_bytes)
}

fn read_source_file(file: std::fs::File, max_bytes: u64) -> Option<String> {
    use std::io::Read;
    // Checked on the opened handle, so a swap cannot turn the read into an
    // endless or oversized one.
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    let mut src = String::new();
    let read = file
        .take(max_bytes.saturating_add(1))
        .read_to_string(&mut src)
        .ok()?;
    (read as u64 <= max_bytes).then_some(src)
}

/// Ensure `abs` (an absolute path) is parsed into the cache. Best-effort: an
/// unreadable / unsupported-language file simply leaves no entry.
fn ensure_parsed(cache: &mut HashMap<std::path::PathBuf, FileParse>, root: &Path, abs: &Path) {
    if cache.contains_key(abs) {
        return;
    }
    let abs_display = abs.to_string_lossy();
    if let Some(lang) = Lang::from_path(&abs_display)
        && let Some(src) = read_worktree_source(root, abs, MAX_SOURCE_BYTES)
    {
        let entities = semantic::parse_entities(&src, lang);
        cache.insert(
            abs.to_path_buf(),
            FileParse {
                hash: source_hash(&src),
                entities,
            },
        );
    }
}

/// Read the blast-radius for a diff's changed entities from the persisted graph
/// (no LSP at read time). Returns `None` — so the footer falls back to the
/// intra-diff summary — when the graph knows of no callers (LSP off, graph not
/// yet built, or the change genuinely has no dependents). Shared by the footer
/// (`build_panel`) and the `blast_radius` MCP tool's host-side callers.
pub(crate) fn read_blast(root: &Path, summary: &EntitySummary, db: &Db) -> Option<BlastRadius> {
    let (changed, callers_by) = match collect_changed_and_callers(root, summary, |id| {
        db.callers_of(id)
    }) {
        Ok(result) => result,
        Err(error) => {
            tracing::debug!(target: "thegn::blast_radius", %error, "semantic caller lookup failed");
            return None;
        }
    };
    let total_callers: usize = callers_by.values().map(Vec::len).sum();
    if total_callers == 0 {
        return None;
    }
    Some(compute_blast_radius(&changed, &callers_by))
}

/// Collect a diff summary's changed entities and each one's persisted callers
/// (no LSP at read time) — the shared input for both the aggregate
/// [`read_blast`] and the detailed [`blast_report_for_worktree`].
fn collect_changed_and_callers(
    root: &Path,
    summary: &EntitySummary,
    mut caller_lookup: impl FnMut(&str) -> anyhow::Result<Vec<SemEntityRow>>,
) -> anyhow::Result<BlastInput> {
    use std::collections::BTreeMap;
    let root_s = root.to_string_lossy().into_owned();
    let mut changed: Vec<ChangedEntity> = Vec::new();
    let mut callers_by: BTreeMap<String, Vec<CallerRef>> = BTreeMap::new();
    for (file, changes) in &summary.per_file {
        let abs = root.join(file).to_string_lossy().into_owned();
        for ch in changes {
            let id = entity_id_at(&root_s, &abs, &ch.name, ch.kind, ch.start_line);
            let callers: Vec<CallerRef> = caller_lookup(&id)
                .map_err(|error| anyhow::anyhow!("semantic caller lookup failed: {error}"))?
                .into_iter()
                .map(|r| CallerRef {
                    id: r.id,
                    file: r.file,
                    name: r.name,
                    kind: r.kind,
                })
                .collect();
            if !callers.is_empty() {
                callers_by.insert(id.clone(), callers);
            }
            changed.push(ChangedEntity {
                id,
                name: ch.name.clone(),
                kind: ch.kind,
                touch: ch.touch,
            });
        }
    }
    Ok((changed, callers_by))
}

/// The detailed, serializable blast-radius report for a worktree's current
/// changes — the host side of the `semantic.blast_radius` MCP tool. Computes the
/// entity summary from `git diff HEAD`, resolves each changed entity's callers
/// from the persisted graph, and returns the
/// [`BlastReport`](thegn_core::semantic_graph::BlastReport). `None` when the
/// graph contributes nothing (no changes with resolvable callers) — the tool
/// renders that as a clear "graph unavailable" result, per the spec.
pub(crate) fn blast_report_for_worktree(
    root: &Path,
    db: &Db,
) -> Option<thegn_core::semantic_graph::BlastReport> {
    use thegn_core::semantic_graph::compute_blast_report;
    let loc = GitLoc::for_worktree(root);
    let entries = crate::git_handle::get().diff_files(&loc, "HEAD").ok()?;
    let summary = crate::hydrate_semantic::compute_entity_summary(&loc, &entries)?;
    let (changed, callers_by) = match collect_changed_and_callers(root, &summary, |id| {
        db.callers_of(id)
    }) {
        Ok(result) => result,
        Err(error) => {
            tracing::debug!(target: "thegn::blast_radius", %error, "semantic caller lookup failed");
            return None;
        }
    };
    let total_callers: usize = callers_by.values().map(Vec::len).sum();
    if total_callers == 0 {
        return None;
    }
    Some(compute_blast_report(&changed, &callers_by))
}

/// Build `SemEntityRow`s for a file's entities.
fn entity_rows(repo: &str, abs_file: &str, entities: &[Entity], hash: &str) -> Vec<SemEntityRow> {
    entities
        .iter()
        .map(|e| SemEntityRow {
            id: entity_id_at(repo, abs_file, &e.name, e.kind, e.start_line),
            file: abs_file.to_string(),
            name: e.name.clone(),
            kind: e.kind,
            start_line: e.start_line,
            end_line: e.end_line,
            source_hash: hash.to_string(),
        })
        .collect()
}

/// The name-identifier position for `name`, chosen from the document symbols
/// whose selection line falls within `[start_line, end_line]` (1-based).
fn symbol_pos(
    symbols: &[thegn_svc::lsp::SymbolInfo],
    name: &str,
    start_line: u32,
    end_line: u32,
) -> Option<Position> {
    symbols
        .iter()
        .filter(|s| s.name == name)
        .map(|s| s.location.range.start)
        .find(|p| {
            let l = p.line.saturating_add(1);
            l >= start_line && l <= end_line
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_slot_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[test]
    fn a_same_root_build_does_not_cancel_an_in_flight_build() {
        let _lock = build_slot_test_lock();
        let root = Path::new("/wt/same-root");
        let (previous, generation) = supersede_build(root).unwrap();
        assert!(supersede_build(root).is_none());
        assert!(!previous.is_cancelled());
        finish_build(root, generation);
    }

    #[test]
    fn a_different_root_build_cancels_the_previous_token() {
        let _lock = build_slot_test_lock();
        let previous_root = Path::new("/wt/previous-root");
        let current_root = Path::new("/wt/current-root");
        let (previous, _) = supersede_build(previous_root).unwrap();
        let (current, generation) = supersede_build(current_root).unwrap();
        assert!(previous.is_cancelled());
        assert!(!current.is_cancelled());
        finish_build(current_root, generation);
    }

    /// Regression: a build that panicked never reached `finish_build`, so its
    /// un-cancelled token stayed current and no build of that root ran again.
    #[test]
    fn a_panicking_build_releases_its_root_for_the_next_build() {
        let _lock = build_slot_test_lock();
        let root = Path::new("/wt/panicking-root");
        let (_token, generation) = supersede_build(root).unwrap();
        let unwound = std::panic::catch_unwind(|| {
            let _slot = BuildSlot {
                root: root.to_path_buf(),
                generation,
            };
            panic!("injected build panic");
        });
        assert!(unwound.is_err());
        let (_next, generation) = supersede_build(root).expect("the root is buildable again");
        finish_build(root, generation);
    }

    #[test]
    fn build_graph_with_a_cancelled_token_returns_none() {
        fn git(root: &Path, args: &[&str]) {
            let mut command = thegn_core::util::git_cmd(root);
            command
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null");
            crate::bounded_git_probe::capture(command, None, "blast-radius cancellation fixture")
                .unwrap_or_else(|error| panic!("git {args:?} failed: {error}"));
        }

        let repo = tempfile::Builder::new()
            .prefix("thegn-blast-cancel-")
            .tempdir()
            .unwrap();
        git(repo.path(), &["init", "-q"]);
        git(repo.path(), &["config", "user.name", "Test"]);
        git(
            repo.path(),
            &["config", "user.email", "test@example.invalid"],
        );
        let source = repo.path().join("src/lib.rs");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, "pub fn target() {}\n").unwrap();
        git(repo.path(), &["add", "src/lib.rs"]);
        git(
            repo.path(),
            &["-c", "commit.gpgsign=false", "commit", "-qm", "seed"],
        );
        std::fs::write(&source, "pub fn target() { target_inner(); }\n").unwrap();

        let config = thegn_core::config::Config {
            lsp: thegn_core::config::LspConfig {
                enabled: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let supervisor = crate::lsp::LspSupervisor::from_config(&config);
        let lsp = supervisor.handle();
        let db = Db::open_memory().unwrap();
        let cancelled = CancelToken::new();
        cancelled.cancel();
        assert!(build_graph(repo.path(), &lsp, &db, &cancelled).is_none());

        let cancelled_after_persist = CancelToken::new();
        assert!(
            build_graph_with_file_persist_hook(
                repo.path(),
                &lsp,
                &db,
                &cancelled_after_persist,
                || cancelled_after_persist.cancel(),
            )
            .is_none()
        );
        let abs_source = source.to_string_lossy().into_owned();
        let current_hash = source_hash(&std::fs::read_to_string(&source).unwrap());
        assert_ne!(
            db.file_source_hash(&abs_source).unwrap().as_deref(),
            Some(current_hash.as_str())
        );

        let live = CancelToken::new();
        assert!(build_graph(repo.path(), &lsp, &db, &live).is_some());
    }

    /// Perf regression: every reference location used to become its own entity
    /// upsert (one SQLite transaction each) and its own edge row.
    #[test]
    fn repeated_references_from_one_caller_write_one_upsert_and_one_edge() {
        let root = "/wt/repo";
        let file = "/wt/repo/src/a.rs";
        let src = "fn caller() {\n    g();\n    g();\n}\nfn other() {\n    g();\n}\n";
        let entities = semantic::parse_entities(src, Lang::from_path(file).unwrap());
        let caller = entities.iter().find(|e| e.name == "caller").unwrap();
        let other = entities.iter().find(|e| e.name == "other").unwrap();
        let g = entity_id(root, "/wt/repo/src/b.rs", "g", caller.kind);
        let h = entity_id(root, "/wt/repo/src/b.rs", "h", caller.kind);

        let mut rows = CallerRows::default();
        // 200 reference locations inside the same caller body.
        for _ in 0..200 {
            rows.record(root, file, caller, "hash", &g);
        }
        assert_eq!(rows.upserts.len(), 1, "one upsert per caller entity");
        assert_eq!(rows.edges.len(), 1, "one edge per (caller, callee)");

        // A second callee of the same caller adds an edge, not an upsert; a
        // second caller adds both.
        rows.record(root, file, caller, "hash", &h);
        rows.record(root, file, other, "hash", &g);
        rows.record(root, file, other, "hash", &g);
        assert_eq!(rows.upserts.len(), 2);
        let edges: Vec<(&str, &str)> = rows
            .edges
            .iter()
            .map(|e| (e.src_id.as_str(), e.dst_id.as_str()))
            .collect();
        let caller_id = rows.upserts[0].id.as_str();
        let other_id = rows.upserts[1].id.as_str();
        assert_eq!(
            edges,
            vec![
                (caller_id, g.as_str()),
                (caller_id, h.as_str()),
                (other_id, g.as_str())
            ]
        );
        assert_eq!(rows.upserts[0].name, "caller");
        assert_eq!(rows.upserts[0].source_hash, "hash");
        assert!(rows.edges.iter().all(|e| e.kind == "ref"));
    }

    /// Regression: `Db::upsert_entity` remaps and deletes the sole other id
    /// sharing `(file, name, kind)`. Folding same-named callers by id alone can
    /// change which declaration survives and drop a caller that the original
    /// upsert sequence kept.
    #[test]
    fn interleaved_same_named_callers_keep_the_original_upsert_sequence() {
        let root = "/wt/repo";
        let file = "/wt/repo/src/a.rs";
        let src = "impl First { fn new() {} }\nimpl Second { fn new() {} }\n";
        let entities = semantic::parse_entities(src, Lang::from_path(file).unwrap());
        let methods: Vec<_> = entities.iter().filter(|e| e.name == "new").collect();
        assert_eq!(methods.len(), 2);
        let a = methods[0];
        let b = methods[1];
        let callee_file = "/wt/repo/src/b.rs";
        let g = entity_id_at(root, callee_file, "g", a.kind, 1);
        let h = entity_id_at(root, callee_file, "h", a.kind, 1);

        let mut rows = CallerRows::default();
        // g's references are [A]; h's are [B, A], so the original builder
        // upserted A, B, A (leaving A's row present).
        rows.record(root, file, a, "hash", &g);
        rows.record(root, file, b, "hash", &h);
        rows.record(root, file, a, "hash", &h);
        assert_eq!(rows.upserts.len(), 3, "A, B, A transitions are preserved");

        let db = Db::open_memory().unwrap();
        for c in &rows.upserts {
            db.upsert_entity(c).unwrap();
        }
        db.replace_edges_for_dsts(&[g.clone(), h.clone()], &rows.edges)
            .unwrap();

        let expected_id = entity_id_at(root, file, &a.name, a.kind, a.start_line);
        let callers = db.callers_of(&g).unwrap();
        assert_eq!(callers.len(), 1, "A remains visible as g's caller");
        assert_eq!(callers[0].id, expected_id);
        let h_callers: Vec<String> = db
            .callers_of(&h)
            .unwrap()
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(h_callers, vec![expected_id]);
    }

    #[test]
    fn source_hash_is_stable_and_sensitive() {
        assert_eq!(source_hash("abc"), source_hash("abc"));
        assert_ne!(source_hash("abc"), source_hash("abd"));
    }

    #[test]
    fn outside_references_are_skipped_before_their_path_is_parsed() {
        let source = include_str!("blast_radius.rs");
        let references = source
            .split_once("for l in locs {")
            .and_then(|(_, rest)| rest.split_once("if file_overloaded"))
            .map(|(loop_body, _)| loop_body)
            .expect("reference loop");
        let skip = references
            .find("if l.scope == thegn_svc::lsp::LocationScope::Outside")
            .expect("outside guard");
        let parse = references.find("ensure_parsed").expect("parse call");
        assert!(
            skip < parse,
            "outside paths must be rejected before parsing"
        );
    }

    #[cfg(unix)]
    #[test]
    fn ensure_parsed_rejects_an_in_worktree_symlink_to_an_outside_file() {
        let worktree = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("outside.rs");
        std::fs::write(&outside_file, "pub fn outside() {}\n").unwrap();
        let linked_file = worktree.path().join("linked.rs");
        std::os::unix::fs::symlink(&outside_file, &linked_file).unwrap();

        let mut cache = HashMap::new();
        ensure_parsed(&mut cache, worktree.path(), &linked_file);

        assert!(
            !cache.contains_key(&linked_file),
            "an in-tree link must not cause an outside file to be read"
        );
    }

    /// Regression: a changed path was read with a plain `read_to_string`, so a
    /// tracked link out of the worktree had its target parsed into the graph
    /// (and opened in the language server).
    #[cfg(unix)]
    #[test]
    fn a_changed_link_to_an_outside_file_is_not_read_into_the_graph() {
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("outside.rs");
        std::fs::write(&outside_file, "pub fn outside_secret() {}\n").unwrap();
        let repo = committed_repo(&[("src/lib.rs", "pub fn inside() {}\n")]);
        let linked = repo.path().join("src/leak.rs");
        std::os::unix::fs::symlink(&outside_file, &linked).unwrap();
        fixture_git(repo.path(), &["add", "src/leak.rs"]);
        std::fs::write(
            repo.path().join("src/lib.rs"),
            "pub fn inside() { let _ = 1; }\n",
        )
        .unwrap();

        let config = thegn_core::config::Config {
            lsp: thegn_core::config::LspConfig {
                enabled: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let supervisor = crate::lsp::LspSupervisor::from_config(&config);
        let lsp = supervisor.handle();
        let db = Db::open_memory().unwrap();
        assert!(
            build_graph_with_loc_and_file_persist_hook(
                repo.path(),
                &GitLoc::Local(repo.path().to_path_buf()),
                &lsp,
                &db,
                &CancelToken::new(),
                || {},
            )
            .is_some()
        );

        let inside = repo.path().join("src/lib.rs");
        assert!(
            db.file_source_hash(&inside.to_string_lossy())
                .unwrap()
                .is_some(),
            "the regular changed file is still indexed"
        );
        assert_eq!(
            db.file_source_hash(&linked.to_string_lossy()).unwrap(),
            None,
            "a link out of the worktree must not be indexed"
        );
    }

    #[test]
    fn read_worktree_source_is_bounded_and_takes_regular_files_only() {
        let worktree = tempfile::tempdir().unwrap();
        let file = worktree.path().join("a.rs");
        std::fs::write(&file, "pub fn a() {}\n").unwrap();
        assert_eq!(
            read_worktree_source(worktree.path(), &file, 64).as_deref(),
            Some("pub fn a() {}\n")
        );
        assert_eq!(
            read_worktree_source(worktree.path(), &file, 14).map(|s| s.len()),
            Some(14)
        );
        assert_eq!(read_worktree_source(worktree.path(), &file, 13), None);
        // A directory named like a source file is not a regular file.
        let dir = worktree.path().join("d.rs");
        std::fs::create_dir(&dir).unwrap();
        assert_eq!(read_worktree_source(worktree.path(), &dir, 64), None);
        assert_eq!(
            read_worktree_source(worktree.path(), &worktree.path().join("gone.rs"), 64),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_worktree_source_rejects_a_file_swapped_after_the_path_check() {
        let worktree = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("outside.rs");
        std::fs::write(&outside_file, "pub fn outside() {}\n").unwrap();
        let file = worktree.path().join("a.rs");
        std::fs::write(&file, "pub fn inside() {}\n").unwrap();
        let swapped = read_worktree_source_with(worktree.path(), &file, 64, || {
            std::fs::remove_file(&file).unwrap();
            std::os::unix::fs::symlink(&outside_file, &file).unwrap();
        });
        assert_eq!(swapped, None);

        let dir = worktree.path().join("src");
        std::fs::create_dir(&dir).unwrap();
        let nested = dir.join("b.rs");
        std::fs::write(&nested, "pub fn nested() {}\n").unwrap();
        let outside_dir = outside.path().join("src");
        std::fs::create_dir(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("b.rs"), "pub fn outside() {}\n").unwrap();
        let ancestor_swapped = read_worktree_source_with(worktree.path(), &nested, 64, || {
            std::fs::rename(&dir, worktree.path().join("src.orig")).unwrap();
            std::os::unix::fs::symlink(&outside_dir, &dir).unwrap();
        });
        assert_eq!(ancestor_swapped, None);
    }

    #[cfg(unix)]
    #[test]
    fn read_worktree_source_does_not_block_on_a_fifo_swapped_after_the_path_check() {
        let worktree = tempfile::tempdir().unwrap();
        let file = worktree.path().join("pipe.rs");
        std::fs::write(&file, "pub fn a() {}\n").unwrap();
        let root = worktree.path().to_path_buf();
        let target = file.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = read_worktree_source_with(&root, &target, 64, || {
                std::fs::remove_file(&target).unwrap();
                nix::unistd::mkfifo(&target, nix::sys::stat::Mode::from_bits_truncate(0o600))
                    .unwrap();
            });
            let _ = tx.send(result);
        });
        let result = rx.recv_timeout(std::time::Duration::from_secs(5));
        assert_eq!(
            result.ok(),
            Some(None),
            "a FIFO open must not block the read"
        );
    }

    /// Regression: `x.rs -> /dev/zero` in a diff was read without a bound.
    #[cfg(unix)]
    #[test]
    fn read_worktree_source_refuses_an_endless_device_behind_a_link() {
        let worktree = tempfile::tempdir().unwrap();
        let link = worktree.path().join("zero.rs");
        std::os::unix::fs::symlink("/dev/zero", &link).unwrap();
        assert_eq!(read_worktree_source(worktree.path(), &link, 64), None);
        // Even were the device inside the root, it is not a regular file.
        assert_eq!(
            read_worktree_source(Path::new("/dev"), Path::new("/dev/zero"), 64),
            None
        );
    }

    #[test]
    fn read_blast_falls_back_when_graph_empty_then_enriches() {
        use thegn_core::semantic::{EntityChange, EntityKind, EntitySummary, Touch};
        use thegn_core::store::{SemEdgeRow, SemEntityRow};

        let db = Db::open_memory().unwrap();
        let root = Path::new("/wt");
        let summary = EntitySummary::new(vec![(
            "src/lib.rs".to_string(),
            vec![EntityChange {
                kind: EntityKind::Function,
                name: "target".to_string(),
                added: 1,
                deleted: 0,
                touch: Touch::Modified,
                start_line: 10,
            }],
        )]);

        // Empty graph → no callers → None (footer keeps its intra-diff summary).
        assert!(read_blast(root, &summary, &db).is_none());

        // Seed a caller edge for the changed entity, then it enriches.
        let abs = root.join("src/lib.rs").to_string_lossy().into_owned();
        let callee = entity_id_at("/wt", &abs, "target", EntityKind::Function, 10);
        let caller = entity_id("/wt", "/wt/src/use.rs", "user", EntityKind::Function);
        db.upsert_entity(&SemEntityRow {
            id: caller.clone(),
            file: "/wt/src/use.rs".to_string(),
            name: "user".to_string(),
            kind: EntityKind::Function,
            start_line: 1,
            end_line: 5,
            source_hash: "h".to_string(),
        })
        .unwrap();
        db.replace_edges_for_dsts(
            std::slice::from_ref(&callee),
            &[SemEdgeRow {
                src_id: caller,
                dst_id: callee.clone(),
                kind: "ref".to_string(),
            }],
        )
        .unwrap();

        let br = read_blast(root, &summary, &db).expect("blast present");
        assert_eq!(br.changed, 1);
        assert_eq!(br.callers, 1);
        assert_eq!(br.untested, 1); // no test caller
    }

    #[test]
    fn caller_lookup_error_aborts_the_whole_blast_input() {
        use thegn_core::semantic::{EntityChange, EntityKind, EntitySummary, Touch};

        let summary = EntitySummary::new(vec![(
            "src/lib.rs".to_string(),
            ["first", "second"]
                .into_iter()
                .map(|name| EntityChange {
                    kind: EntityKind::Function,
                    name: name.to_string(),
                    added: 1,
                    deleted: 0,
                    touch: Touch::Modified,
                    start_line: 1,
                })
                .collect(),
        )]);
        let mut calls = 0;
        let result = collect_changed_and_callers(Path::new("/wt"), &summary, |_| {
            calls += 1;
            if calls == 2 {
                anyhow::bail!("injected lookup failure");
            }
            Ok(Vec::new())
        });

        assert!(
            result.is_err(),
            "a later DB error must abort the full report"
        );
        assert_eq!(calls, 2, "both changed entities must reach the lookup seam");
    }

    #[test]
    fn head_diff_only_treats_an_unborn_head_as_an_empty_pass() {
        let unborn = tempfile::tempdir().unwrap();
        fixture_git(unborn.path(), &["init", "-q"]);
        let loc = GitLoc::Local(unborn.path().to_path_buf());
        assert_eq!(head_diff_text(&loc).as_deref(), Some(""));

        let committed = tempfile::tempdir().unwrap();
        fixture_git(committed.path(), &["init", "-q"]);
        fixture_git(committed.path(), &["config", "user.name", "Test"]);
        fixture_git(
            committed.path(),
            &["config", "user.email", "test@example.invalid"],
        );
        std::fs::write(committed.path().join("tracked.txt"), "tracked\n").unwrap();
        fixture_git(committed.path(), &["add", "tracked.txt"]);
        fixture_git(
            committed.path(),
            &["-c", "commit.gpgsign=false", "commit", "-qm", "seed"],
        );
        std::fs::write(committed.path().join(".git/index"), b"not an index").unwrap();
        let loc = GitLoc::Local(committed.path().to_path_buf());
        assert_eq!(head_diff_text(&loc), None);
    }

    #[expect(clippy::disallowed_methods, reason = "test fixture git command")]
    fn fixture_git(root: &Path, args: &[&str]) {
        let mut cmd = thegn_core::util::git_cmd(root);
        cmd.args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null");
        let output = cmd
            .output()
            .unwrap_or_else(|error| panic!("git {args:?} failed to start: {error}"));
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn committed_repo(files: &[(&str, &str)]) -> tempfile::TempDir {
        let repo = tempfile::Builder::new()
            .prefix("thegn-blast-")
            .tempdir()
            .unwrap();
        fixture_git(repo.path(), &["init", "-q"]);
        fixture_git(repo.path(), &["config", "user.name", "Test"]);
        fixture_git(
            repo.path(),
            &["config", "user.email", "test@example.invalid"],
        );
        for (rel, body) in files {
            let path = repo.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, body).unwrap();
            fixture_git(repo.path(), &["add", rel]);
        }
        fixture_git(
            repo.path(),
            &["-c", "commit.gpgsign=false", "commit", "-qm", "seed"],
        );
        repo
    }

    #[test]
    fn head_diff_text_never_runs_a_repository_textconv() {
        let repo = committed_repo(&[
            ("sample.rs", "pub fn before() {}\n"),
            (".gitattributes", "*.rs diff=canary\n"),
        ]);
        let marker = repo.path().join("textconv-ran");
        let driver = repo.path().join("textconv.sh");
        std::fs::write(
            &driver,
            format!("#!/bin/sh\ntouch '{}'\ncat \"$1\"\n", marker.display()),
        )
        .unwrap();
        let textconv = format!("sh '{}'", driver.display());
        fixture_git(repo.path(), &["config", "diff.canary.textconv", &textconv]);
        std::fs::write(repo.path().join("sample.rs"), "pub fn after() {}\n").unwrap();

        fixture_git(repo.path(), &["diff", "--textconv", "HEAD"]);
        assert!(marker.exists(), "explicit textconv is the positive control");
        std::fs::remove_file(&marker).unwrap();

        let diff = head_diff_text(&GitLoc::Local(repo.path().to_path_buf())).expect("diff");
        assert!(diff.contains("pub fn after"), "{diff}");
        assert!(!marker.exists(), "head_diff_text must disable textconv");
    }

    #[test]
    fn a_provider_diff_does_not_index_a_host_file_at_the_same_path() {
        let env_repo = committed_repo(&[("src/lib.rs", "pub fn env_before() {}\n")]);
        std::fs::write(
            env_repo.path().join("src/lib.rs"),
            "pub fn env_after() {}\n",
        )
        .unwrap();
        let host_dir = tempfile::tempdir().unwrap();
        let host_source = host_dir.path().join("src/lib.rs");
        std::fs::create_dir_all(host_source.parent().unwrap()).unwrap();
        std::fs::write(&host_source, "pub fn host_only() {}\n").unwrap();
        let env_git = env_repo.path().join(".git");
        let loc = GitLoc::provider(
            vec![
                "env".into(),
                format!("GIT_DIR={}", env_git.display()),
                format!("GIT_WORK_TREE={}", env_repo.path().display()),
                "GIT_CONFIG_GLOBAL=/dev/null".into(),
                "GIT_CONFIG_SYSTEM=/dev/null".into(),
            ],
            host_dir.path().to_string_lossy().into_owned(),
        );
        let config = thegn_core::config::Config {
            lsp: thegn_core::config::LspConfig {
                enabled: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let supervisor = crate::lsp::LspSupervisor::from_config(&config);
        let lsp = supervisor.handle();
        let db = Db::open_memory().unwrap();
        assert_eq!(
            build_graph_with_loc_and_file_persist_hook(
                host_dir.path(),
                &loc,
                &lsp,
                &db,
                &CancelToken::new(),
                || {},
            ),
            Some(false)
        );
        assert_eq!(
            db.file_source_hash(&host_source.to_string_lossy()).unwrap(),
            None,
            "a remote diff must not read the host's same-named file"
        );
    }

    /// Regression (THE-3373): a `git diff HEAD` over the 2 MiB probe bound used
    /// to return `None` (HEAD exists), so BUILT was never marked and every
    /// refresh re-forked the same oversized diff.
    #[test]
    fn head_diff_over_the_probe_bound_is_an_empty_completed_pass() {
        let repo = committed_repo(&[("big.txt", "seed\n")]);
        let line = "x".repeat(99);
        let big: String = (0..30_000).map(|i| format!("{i} {line}\n")).collect();
        assert!(big.len() > 2 * 1024 * 1024);
        std::fs::write(repo.path().join("big.txt"), big).unwrap();
        let loc = GitLoc::Local(repo.path().to_path_buf());
        assert_eq!(head_diff_text(&loc).as_deref(), Some(""));
    }

    /// Regression (THE-3373): when only a caller file changes and drops its call
    /// to an unchanged callee, the old caller → callee edge must not survive,
    /// while a caller in the same file that still calls it keeps its edge.
    #[test]
    fn a_caller_file_that_drops_a_call_loses_its_stale_edge() {
        let a_old = "pub fn keeps() { g(); }\npub fn drops() { g(); }\n";
        let b_src = "pub fn g() {}\n";
        let repo = committed_repo(&[("src/a.rs", a_old), ("src/b.rs", b_src)]);
        std::fs::write(
            repo.path().join("src/a.rs"),
            "\npub fn keeps() { g(); }\npub fn drops() { gg(); }\n",
        )
        .unwrap();

        let root_s = repo.path().to_string_lossy().into_owned();
        let a = repo.path().join("src/a.rs").to_string_lossy().into_owned();
        let b = repo.path().join("src/b.rs").to_string_lossy().into_owned();
        let db = Db::open_memory().unwrap();
        let a_entities = semantic::parse_entities(a_old, Lang::from_path(&a).unwrap());
        db.replace_file_entities(&a, &entity_rows(&root_s, &a, &a_entities, "stale"))
            .unwrap();
        let b_entities = semantic::parse_entities(b_src, Lang::from_path(&b).unwrap());
        db.replace_file_entities(
            &b,
            &entity_rows(&root_s, &b, &b_entities, &source_hash(b_src)),
        )
        .unwrap();
        let g = entity_id_at(
            &root_s,
            &b,
            "g",
            thegn_core::semantic::EntityKind::Function,
            1,
        );
        let keeps = entity_id_at(
            &root_s,
            &a,
            "keeps",
            thegn_core::semantic::EntityKind::Function,
            1,
        );
        let drops = entity_id_at(
            &root_s,
            &a,
            "drops",
            thegn_core::semantic::EntityKind::Function,
            2,
        );
        // Edges were recorded against the indexed (old) entity ids; the edited
        // file moves both functions down a line.
        let edge = |src: &str| SemEdgeRow {
            src_id: src.to_string(),
            dst_id: g.clone(),
            kind: "ref".to_string(),
        };
        db.replace_edges_for_dsts(std::slice::from_ref(&g), &[edge(&keeps), edge(&drops)])
            .unwrap();
        assert_eq!(db.callers_of(&g).unwrap().len(), 2);

        let config = thegn_core::config::Config {
            lsp: thegn_core::config::LspConfig {
                enabled: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let supervisor = crate::lsp::LspSupervisor::from_config(&config);
        let lsp = supervisor.handle();
        assert_eq!(
            build_graph_with_loc_and_file_persist_hook(
                repo.path(),
                &GitLoc::Local(repo.path().to_path_buf()),
                &lsp,
                &db,
                &CancelToken::new(),
                || {},
            ),
            Some(true)
        );
        let callers: Vec<String> = db
            .callers_of(&g)
            .unwrap()
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(callers, vec!["keeps".to_string()]);
    }

    #[test]
    fn entity_mentions_matches_whole_identifiers_only() {
        let lines = ["fn f() {", "    gg(); g_x(); xg();", "    g();", "}"];
        let ent = |start, end| Entity {
            kind: thegn_core::semantic::EntityKind::Function,
            name: "f".into(),
            start_line: start,
            end_line: end,
        };
        assert!(!entity_mentions(&lines, &ent(1, 2), "g"));
        assert!(entity_mentions(&lines, &ent(1, 4), "g"));
        assert!(!entity_mentions(&lines, &ent(4, 9), "g"));
    }

    #[test]
    fn failed_outgoing_edge_deletion_stays_retryable() {
        let root = "/wt";
        let file = "/wt/src/a.rs";
        let src_id = entity_id_at(
            root,
            file,
            "caller",
            thegn_core::semantic::EntityKind::Function,
            1,
        );
        let edge = SemEdgeRow {
            src_id: src_id.clone(),
            dst_id: "callee-id".into(),
            kind: "ref".into(),
        };
        let stale = vec![(edge.clone(), "g".to_string())];
        let entity = Entity {
            kind: thegn_core::semantic::EntityKind::Function,
            name: "caller".into(),
            start_line: 1,
            end_line: 1,
        };

        let failed = prune_edge_rows(
            stale.clone(),
            root,
            file,
            "fn caller() { h(); }",
            std::slice::from_ref(&entity),
            |_| Err(anyhow::anyhow!("injected transient write failure")),
        );
        assert!(failed.is_err());

        let mut deleted = Vec::new();
        let retried = prune_edge_rows(
            stale,
            root,
            file,
            "fn caller() { h(); }",
            std::slice::from_ref(&entity),
            |edges| {
                deleted.extend_from_slice(edges);
                Ok(())
            },
        );
        assert!(matches!(retried, Ok(true)));
        assert_eq!(deleted, vec![(src_id, edge.dst_id)]);
    }

    #[test]
    fn symbol_pos_matches_name_within_span() {
        use thegn_svc::lsp::{Location, Position, Range, SymbolInfo, SymbolKind};
        let sym = |name: &str, line: u32, ch: u32| SymbolInfo {
            name: name.to_string(),
            kind: SymbolKind::Function,
            location: Location {
                path: "f.rs".into(),
                range: Range {
                    start: Position {
                        line,
                        character: ch,
                    },
                    end: Position {
                        line,
                        character: ch,
                    },
                },
                scope: thegn_svc::lsp::LocationScope::InWorktree,
            },
            container: None,
        };
        let syms = vec![sym("foo", 4, 3), sym("bar", 20, 3)];
        // foo's name is on 0-based line 4 → 1-based 5, within [3, 10].
        let p = symbol_pos(&syms, "foo", 3, 10).unwrap();
        assert_eq!(p.line, 4);
        assert_eq!(p.character, 3);
        // No symbol for a name outside any span.
        assert!(symbol_pos(&syms, "bar", 1, 5).is_none());
        assert!(symbol_pos(&syms, "missing", 1, 100).is_none());
    }
}
