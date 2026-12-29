//! Semantic blast-radius graph (schema **v42**): `sem_entity` (id → file / name /
//! kind / span / source_hash) + `sem_edge` (caller `src_id` → callee `dst_id`).
//!
//! The embedded-SQLite implementation of the [`SemanticStore`] seam. A sibling
//! `impl` block (using the `pub(crate) conn()` accessor) so the pinned `db.rs`
//! carries only the DDL + version bump. The graph is pure derived state — a
//! fresh DB rebuilds it from the fs-watcher — so writes are best-effort caches.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::db::Db;
use crate::semantic::EntityKind;
use crate::store::{SemEdgeRow, SemEntityRow, SemanticStore};

/// `sem_entity.kind` of the hash-only marker row for a file that parsed to zero
/// entities. Not an `EntityKind` string, so entity readers drop it.
const FILE_HASH_KIND: &str = "file_source_hash";

/// Serialize a 1-based inclusive line span as "start-end".
fn span_str(start: u32, end: u32) -> String {
    format!("{start}-{end}")
}

/// Parse a "start-end" span back to `(start, end)`, defaulting to `(0, 0)` on a
/// malformed value (a stale row — harmless, the graph is derived state).
fn parse_span(s: &str) -> (u32, u32) {
    let mut it = s.splitn(2, '-');
    let start = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let end = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    (start, end)
}

#[cfg(test)]
thread_local! {
    static PATH_IDENTITY_RESOLUTIONS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// Move all incident edges from an obsolete entity ID to its replacement.
fn remap_semantic_edges(tx: &rusqlite::Connection, old_id: &str, new_id: &str) -> Result<()> {
    tx.prepare_cached(
        "INSERT OR IGNORE INTO sem_edge (src_id, dst_id, kind) \
         SELECT ?1, dst_id, kind FROM sem_edge WHERE src_id=?2",
    )?
    .execute(params![new_id, old_id])?;
    tx.prepare_cached(
        "INSERT OR IGNORE INTO sem_edge (src_id, dst_id, kind) \
         SELECT src_id, ?1, kind FROM sem_edge WHERE dst_id=?2",
    )?
    .execute(params![new_id, old_id])?;
    tx.prepare_cached("DELETE FROM sem_edge WHERE src_id=?1")?
        .execute(params![old_id])?;
    tx.prepare_cached("DELETE FROM sem_edge WHERE dst_id=?1")?
        .execute(params![old_id])?;
    Ok(())
}

impl SemanticStore for Db {
    /// Replace file entities and remove edges for ids that vanished in the parse.
    fn replace_file_entities(&self, file: &str, entities: &[SemEntityRow]) -> Result<()> {
        self.transaction_immediate(|db| {
            let tx = db.conn();
            // Preserve edges when a surviving declaration's line-based ID moves.
            // Pair declarations by name/kind and source order, then migrate both
            // edge directions before removing rows that truly disappeared.
            let retained_ids: HashSet<&str> =
                entities.iter().map(|entity| entity.id.as_str()).collect();
            let old_rows = {
                let mut stmt = tx.prepare(
                    "SELECT id, name, kind, span FROM sem_entity WHERE file=?1 AND kind != ?2",
                )?;
                let rows = stmt.query_map(params![file, FILE_HASH_KIND], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            let mut old_by_name: HashMap<(String, String), Vec<(String, u32)>> = HashMap::new();
            for (id, name, kind, span) in old_rows {
                old_by_name
                    .entry((name, kind))
                    .or_default()
                    .push((id, parse_span(&span).0));
            }
            for old in old_by_name.values_mut() {
                old.sort_by_key(|(_, line)| *line);
            }
            let mut new_by_name: HashMap<(String, String), Vec<&SemEntityRow>> = HashMap::new();
            for entity in entities {
                new_by_name
                    .entry((entity.name.clone(), entity.kind.as_db_str().to_string()))
                    .or_default()
                    .push(entity);
            }
            for new in new_by_name.values_mut() {
                new.sort_by_key(|entity| entity.start_line);
            }
            for (key, old) in old_by_name {
                if let Some(new) = new_by_name.get(&key) {
                    for ((old_id, _), entity) in old.iter().zip(new.iter()) {
                        if old_id != &entity.id {
                            remap_semantic_edges(tx, old_id, &entity.id)?;
                        }
                    }
                }
            }
            let vanished_ids = {
                let mut stmt = tx.prepare("SELECT id FROM sem_entity WHERE file=?1")?;
                let rows = stmt.query_map(params![file], |row| row.get::<_, String>(0))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            let vanished_ids: Vec<String> = vanished_ids
                .into_iter()
                .filter(|id| !retained_ids.contains(id.as_str()))
                .collect();
            if !vanished_ids.is_empty() {
                let mut delete_src = tx.prepare("DELETE FROM sem_edge WHERE src_id=?1")?;
                let mut delete_dst = tx.prepare("DELETE FROM sem_edge WHERE dst_id=?1")?;
                for id in vanished_ids {
                    delete_src.execute(params![id])?;
                    delete_dst.execute(params![id])?;
                }
            }
            tx.execute("DELETE FROM sem_entity WHERE file=?1", params![file])?;
            if !entities.is_empty() {
                let mut insert = tx.prepare(
                    r#"INSERT OR REPLACE INTO sem_entity
                     (id, file, name, kind, span, source_hash)
                   VALUES(?1,?2,?3,?4,?5,?6)"#,
                )?;
                for e in entities {
                    insert.execute(params![
                        e.id,
                        e.file,
                        e.name,
                        e.kind.as_db_str(),
                        span_str(e.start_line, e.end_line),
                        e.source_hash
                    ])?;
                }
            }
            Ok(())
        })
    }

    fn upsert_entity(&self, e: &SemEntityRow) -> Result<()> {
        self.transaction_immediate(|db| {
            let tx = db.conn();
            let old_ids = {
                let mut stmt = tx.prepare(
                    "SELECT id FROM sem_entity WHERE file=?1 AND name=?2 AND kind=?3 AND id != ?4",
                )?;
                let rows = stmt
                    .query_map(params![e.file, e.name, e.kind.as_db_str(), e.id], |row| {
                        row.get::<_, String>(0)
                    })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            if let [old_id] = old_ids.as_slice() {
                remap_semantic_edges(tx, old_id, &e.id)?;
                tx.execute("DELETE FROM sem_entity WHERE id=?1", params![old_id])?;
            }
            tx.execute(
                r#"INSERT OR REPLACE INTO sem_entity
                 (id, file, name, kind, span, source_hash)
               VALUES(?1,?2,?3,?4,?5,?6)"#,
                params![
                    e.id,
                    e.file,
                    e.name,
                    e.kind.as_db_str(),
                    span_str(e.start_line, e.end_line),
                    e.source_hash
                ],
            )?;
            Ok(())
        })
    }

    fn replace_file_without_entities(&self, file: &str, source_hash: &str) -> Result<()> {
        self.transaction_immediate(|db| {
            let tx = db.conn();
            let vanished_ids = {
                let mut stmt = tx.prepare("SELECT id FROM sem_entity WHERE file=?1")?;
                let rows = stmt.query_map(params![file], |row| row.get::<_, String>(0))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            if !vanished_ids.is_empty() {
                let mut delete_src = tx.prepare("DELETE FROM sem_edge WHERE src_id=?1")?;
                let mut delete_dst = tx.prepare("DELETE FROM sem_edge WHERE dst_id=?1")?;
                for id in vanished_ids {
                    delete_src.execute(params![id])?;
                    delete_dst.execute(params![id])?;
                }
            }
            tx.execute("DELETE FROM sem_entity WHERE file=?1", params![file])?;
            // The marker lives in `sem_entity` (no schema change): its kind is not
            // an `EntityKind`, so every entity reader skips it, while the file-keyed
            // delete/prune paths drop it together with the file.
            tx.execute(
                r#"INSERT OR REPLACE INTO sem_entity
                 (id, file, name, kind, span, source_hash)
               VALUES(?1,?2,'',?3,'0-0',?4)"#,
                params![
                    format!("{FILE_HASH_KIND}:{file}"),
                    file,
                    FILE_HASH_KIND,
                    source_hash
                ],
            )?;
            Ok(())
        })
    }

    fn file_source_hash(&self, file: &str) -> Result<Option<String>> {
        let got = self
            .conn()
            .query_row(
                // Real entity rows win over a stale marker should a caller
                // upsert land in a file last recorded as empty.
                "SELECT source_hash FROM sem_entity WHERE file=?1 \
                 ORDER BY kind=?2 LIMIT 1",
                params![file, FILE_HASH_KIND],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        Ok(got)
    }

    fn replace_edges_for_dsts(&self, dst_ids: &[String], edges: &[SemEdgeRow]) -> Result<()> {
        self.transaction_immediate(|db| {
            let tx = db.conn();
            if !dst_ids.is_empty() {
                let mut delete_dst = tx.prepare("DELETE FROM sem_edge WHERE dst_id=?1")?;
                for dst in dst_ids {
                    delete_dst.execute(params![dst])?;
                }
            }
            if !edges.is_empty() {
                let mut insert = tx.prepare(
                    r#"INSERT OR REPLACE INTO sem_edge (src_id, dst_id, kind)
                   VALUES(?1,?2,?3)"#,
                )?;
                for e in edges {
                    insert.execute(params![e.src_id, e.dst_id, e.kind])?;
                }
            }
            Ok(())
        })
    }

    fn edges_from_file(&self, file: &str) -> Result<Vec<(SemEdgeRow, String)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            r#"SELECT g.src_id, g.dst_id, g.kind, d.name
               FROM sem_edge g
               JOIN sem_entity s ON s.id = g.src_id
               JOIN sem_entity d ON d.id = g.dst_id
               WHERE s.file = ?1"#,
        )?;
        let rows = stmt.query_map(params![file], |r| {
            Ok((
                SemEdgeRow {
                    src_id: r.get(0)?,
                    dst_id: r.get(1)?,
                    kind: r.get(2)?,
                },
                r.get::<_, String>(3)?,
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn delete_edges(&self, edges: &[(String, String)]) -> Result<()> {
        self.transaction_immediate(|db| {
            let tx = db.conn();
            if !edges.is_empty() {
                let mut delete =
                    tx.prepare("DELETE FROM sem_edge WHERE src_id=?1 AND dst_id=?2")?;
                for (src, dst) in edges {
                    delete.execute(params![src, dst])?;
                }
            }
            Ok(())
        })
    }

    fn callers_of(&self, dst_id: &str) -> Result<Vec<SemEntityRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            r#"SELECT DISTINCT e.id, e.file, e.name, e.kind, e.span, e.source_hash
               FROM sem_edge g
               JOIN sem_entity e ON e.id = g.src_id
               WHERE g.dst_id = ?1"#,
        )?;
        let rows = stmt.query_map(params![dst_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, file, name, kind, span, source_hash) = row?;
            // Drop rows with an unrecognized (stale/newer-schema) kind.
            let Some(kind) = EntityKind::from_db_str(&kind) else {
                continue;
            };
            let (start_line, end_line) = parse_span(&span);
            out.push(SemEntityRow {
                id,
                file,
                name,
                kind,
                start_line,
                end_line,
                source_hash,
            });
        }
        Ok(out)
    }

    fn entities_under(&self, root_prefix: &str) -> Result<Vec<SemEntityRow>> {
        let conn = self.conn();
        // Prefix-anchor on a path boundary: `<root>/…` never captures a sibling
        // `<root>2/…`. A byte-wise range (not `LIKE`, which folds ASCII case and
        // treats `%`/`_` as wildcards) so `/Proj` never captures `/proj/…`. The
        // existing `idx_sem_entity_file` serves it.
        let (lower, upper) = path_prefix_bounds(trim_root(root_prefix));
        let mut stmt = conn.prepare(
            r#"SELECT id, file, name, kind, span, source_hash
               FROM sem_entity
               WHERE file >= ?1 AND file < ?2"#,
        )?;
        let rows = stmt.query_map(params![lower, upper], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, file, name, kind, span, source_hash) = row?;
            let Some(kind) = EntityKind::from_db_str(&kind) else {
                continue;
            };
            let (start_line, end_line) = parse_span(&span);
            out.push(SemEntityRow {
                id,
                file,
                name,
                kind,
                start_line,
                end_line,
                source_hash,
            });
        }
        Ok(out)
    }

    fn caller_degrees(&self) -> Result<Vec<(String, u32)>> {
        let conn = self.conn();
        // In-degree = distinct callers per callee. `idx_sem_edge_dst` serves the
        // group-by. A caller reaching a callee twice (a `ref` and a `test` edge)
        // counts once — the ranking signal is "how many entities depend on this".
        let mut stmt = conn.prepare(
            r#"SELECT dst_id, COUNT(DISTINCT src_id)
               FROM sem_edge
               GROUP BY dst_id"#,
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u32))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}

impl Db {
    /// Remove indexed files omitted from a successful worktree listing, but
    /// only when the file is gone and this root owns it (no nested worktree).
    pub fn prune_unlisted_semantic_files(
        &self,
        root: &str,
        listed: &HashSet<String>,
    ) -> Result<usize> {
        self.transaction_immediate(|db| {
            // A crawl root spelled with a trailing slash (or other non-canonical
            // separators) must still match its files and its registered owner.
            let root_identity = path_identity(Path::new(trim_root(root)));
            let files = {
                let mut stmt = self
                    .conn()
                    .prepare("SELECT DISTINCT file FROM sem_entity")?;
                let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            let roots = {
                let mut stmt = self
                    .conn()
                    .prepare("SELECT worktree FROM worktrees WHERE worktree != ''")?;
                let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            let listed: HashSet<std::path::PathBuf> = listed
                .iter()
                .map(|path| path_identity(Path::new(path)))
                .collect();
            let mut registered_roots: Option<Vec<(String, std::path::PathBuf)>> = None;
            let mut stale = Vec::new();
            for file in files {
                let identity = path_identity(Path::new(&file));
                if !identity.starts_with(&root_identity)
                    || listed.contains(&identity)
                    || !file_is_gone(Path::new(&file))
                {
                    continue;
                }
                let owners = registered_roots.get_or_insert_with(|| {
                    roots
                        .iter()
                        .map(|registered| {
                            (
                                registered.clone(),
                                path_identity(Path::new(trim_root(registered))),
                            )
                        })
                        .collect()
                });
                if owning_root(owners, Path::new(&file), &identity)
                    .is_none_or(|(_, owner)| owner == &root_identity)
                {
                    stale.push(file);
                }
            }
            if stale.is_empty() {
                return Ok(0);
            }
            let tx = db.conn();
            {
                let mut delete_edges = tx.prepare(
                    r#"DELETE FROM sem_edge
                   WHERE src_id IN (SELECT id FROM sem_entity WHERE file=?1)
                      OR dst_id IN (SELECT id FROM sem_entity WHERE file=?1)"#,
                )?;
                let mut delete_entities = tx.prepare("DELETE FROM sem_entity WHERE file=?1")?;
                for file in &stale {
                    delete_edges.execute(params![file])?;
                    delete_entities.execute(params![file])?;
                }
            }
            Ok(stale.len())
        })
    }

    /// Sweep one bounded slice of semantic entities whose source files are gone.
    /// A missing file under the longest matching registered root is pruned only
    /// when that root is locally live (`.git` exists); remote or unavailable
    /// roots stay protected. When the worker reaches the terminal slice
    /// (`scanned == 0`), this also triggers the bounded orphan-worktree cache
    /// sweep (up to `crate::db_workspace::ORPHAN_CACHE_SWEEP_MAX_KEYS` keys);
    /// see `db.rs`'s worker loop.
    pub(crate) fn prune_missing_semantic_files(
        &self,
        after_rowid: i64,
        limit: usize,
    ) -> Result<(usize, i64)> {
        self.transaction_immediate(|db| {
            let tx = db.conn();
            let roots: Vec<(String, std::path::PathBuf)> = {
                let mut stmt = self
                    .conn()
                    .prepare("SELECT worktree FROM worktrees WHERE worktree != ''")?;
                let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
                    .into_iter()
                    .map(|root| {
                        let identity = path_identity(Path::new(trim_root(&root)));
                        (root, identity)
                    })
                    .collect()
            };
            let candidates = {
                let mut stmt = tx.prepare(
                    "SELECT rowid, id, file FROM sem_entity WHERE rowid>?1 ORDER BY rowid LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![after_rowid, limit as i64], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            let scanned = candidates.len();
            let next_rowid = candidates
                .last()
                .map_or(after_rowid, |(rowid, _, _)| *rowid);
            let candidate_files: std::collections::BTreeSet<&str> = candidates
                .iter()
                .map(|(_, _, file)| file.as_str())
                .collect();
            let mut root_liveness: HashMap<&str, bool> = HashMap::new();
            let stale_files: Vec<&str> = candidate_files
                .into_iter()
                .filter(|file| {
                    let path = Path::new(file);
                    if !file_is_gone(path) {
                        return false;
                    }
                    let matching_root = owning_root(&roots, path, &path_identity(path));
                    matching_root.is_none_or(|(root, _)| {
                        *root_liveness.entry(root.as_str()).or_insert_with(|| {
                            let root_path = Path::new(root);
                            root_path.is_dir() && root_path.join(".git").exists()
                        })
                    })
                })
                .collect();
            if !stale_files.is_empty() {
                let stale_file_set: std::collections::BTreeSet<&str> =
                    stale_files.into_iter().collect();
                {
                    let mut delete_edges =
                        tx.prepare("DELETE FROM sem_edge WHERE src_id=?1 OR dst_id=?1")?;
                    let mut delete_entities = tx.prepare("DELETE FROM sem_entity WHERE id=?1")?;
                    for (_, id, file) in &candidates {
                        if !stale_file_set.contains(file.as_str()) {
                            continue;
                        }
                        delete_edges.execute(params![id])?;
                        delete_entities.execute(params![id])?;
                    }
                }
            }
            if scanned == 0 {
                self.prune_orphan_worktree_caches(
                    crate::db_workspace::ORPHAN_CACHE_SWEEP_MAX_KEYS,
                )?;
            }
            Ok((scanned, next_rowid))
        })
    }
}

/// Most-specific registered worktree owning `file`: a root matches either the
/// canonical identity or the stored lexical spelling, so a symlink alias does
/// not let a live outer root claim a nested worktree's file.
fn owning_root<'a>(
    roots: &'a [(String, std::path::PathBuf)],
    file: &Path,
    identity: &Path,
) -> Option<&'a (String, std::path::PathBuf)> {
    roots
        .iter()
        .filter(|(root, canonical)| {
            identity.starts_with(canonical) || file.starts_with(trim_root(root))
        })
        .max_by_key(|(_, canonical)| canonical.as_os_str().len())
}

/// `true` only when the file is positively absent. `Path::exists()` folds
/// EACCES/EIO into "missing", which would prune a live file that sits in a
/// temporarily unreadable directory; an undeterminable path keeps its rows.
fn file_is_gone(path: &Path) -> bool {
    matches!(path.try_exists(), Ok(false))
}

/// Resolve existing ancestors so absent files reached through a symlink share
/// the canonical identity of their worktree root.
fn path_identity(path: &Path) -> std::path::PathBuf {
    #[cfg(test)]
    PATH_IDENTITY_RESOLUTIONS.with(|count| count.set(count.get() + 1));
    let mut ancestor = path;
    let mut suffix = Vec::new();
    loop {
        match ancestor.try_exists() {
            Ok(true) => break,
            Ok(false) => {}
            Err(_) => return path.to_path_buf(),
        }
        let Some(name) = ancestor.file_name() else {
            return path.to_path_buf();
        };
        suffix.push(name.to_os_string());
        let Some(parent) = ancestor.parent() else {
            return path.to_path_buf();
        };
        ancestor = parent;
    }
    let Ok(mut identity) = ancestor.canonicalize() else {
        return path.to_path_buf();
    };
    for component in suffix.into_iter().rev() {
        identity.push(component);
    }
    identity
}

#[cfg(test)]
fn reset_path_identity_resolutions() {
    PATH_IDENTITY_RESOLUTIONS.with(|count| count.set(0));
}

#[cfg(test)]
fn path_identity_resolutions() -> usize {
    PATH_IDENTITY_RESOLUTIONS.with(|count| count.get())
}

/// A worktree root without trailing separators, so `/wt/` and `/wt` select and
/// own the same files. The filesystem root `/` trims to `""`, whose prefix
/// bounds still anchor on it.
fn trim_root(root: &str) -> &str {
    root.trim_end_matches('/')
}

/// Half-open byte range `[<root>/, <root>0)` holding exactly the paths under
/// `root`: `'0'` is the byte after `'/'`, and SQLite compares TEXT byte-wise
/// (BINARY collation), so the range is case-sensitive and wildcard-free.
fn path_prefix_bounds(root: &str) -> (String, String) {
    (format!("{root}/"), format!("{root}0"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic_graph::entity_id;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    fn count_auth(
        db: &mut Db,
        classify: for<'a> fn(AuthAction<'a>) -> Option<&'static str>,
    ) -> Arc<Mutex<BTreeMap<&'static str, usize>>> {
        let counts = Arc::new(Mutex::new(BTreeMap::new()));
        let log = Arc::clone(&counts);
        db.conn_mut()
            .authorizer(Some(move |ctx: AuthContext<'_>| {
                if let Some(key) = classify(ctx.action) {
                    *log.lock().unwrap().entry(key).or_default() += 1;
                }
                Authorization::Allow
            }))
            .unwrap();
        counts
    }

    fn auth_count(counts: &Arc<Mutex<BTreeMap<&'static str, usize>>>, key: &str) -> usize {
        counts.lock().unwrap().get(key).copied().unwrap_or(0)
    }

    fn classify_semantic<'a>(action: AuthAction<'a>) -> Option<&'static str> {
        match action {
            AuthAction::Insert {
                table_name: "sem_entity",
            } => Some("entity_insert"),
            AuthAction::Insert {
                table_name: "sem_edge",
            } => Some("edge_insert"),
            AuthAction::Delete {
                table_name: "sem_edge",
            } => Some("edge_delete"),
            AuthAction::Delete {
                table_name: "sem_entity",
            } => Some("entity_delete"),
            _ => None,
        }
    }

    fn row(id: &str, file: &str, name: &str, kind: EntityKind, hash: &str) -> SemEntityRow {
        SemEntityRow {
            id: id.to_string(),
            file: file.to_string(),
            name: name.to_string(),
            kind,
            start_line: 1,
            end_line: 10,
            source_hash: hash.to_string(),
        }
    }

    #[test]
    fn round_trip_entities_edges_and_callers() {
        let db = Db::open_memory().unwrap();

        let callee_id = entity_id("/wt", "/wt/src/lib.rs", "target", EntityKind::Function);
        let caller_id = entity_id("/wt", "/wt/src/use.rs", "user", EntityKind::Function);
        let test_id = entity_id(
            "/wt",
            "/wt/tests/it.rs",
            "test_target",
            EntityKind::Function,
        );

        // Replace the changed file's entities (the callee).
        db.replace_file_entities(
            "/wt/src/lib.rs",
            &[row(
                &callee_id,
                "/wt/src/lib.rs",
                "target",
                EntityKind::Function,
                "h1",
            )],
        )
        .unwrap();
        // Upsert caller entities that live in other files.
        db.upsert_entity(&row(
            &caller_id,
            "/wt/src/use.rs",
            "user",
            EntityKind::Function,
            "h2",
        ))
        .unwrap();
        db.upsert_entity(&row(
            &test_id,
            "/wt/tests/it.rs",
            "test_target",
            EntityKind::Function,
            "h3",
        ))
        .unwrap();

        // Skip key.
        assert_eq!(
            db.file_source_hash("/wt/src/lib.rs").unwrap(),
            Some("h1".to_string())
        );
        assert_eq!(db.file_source_hash("/wt/nope.rs").unwrap(), None);

        // Edges caller→callee and test→callee.
        db.replace_edges_for_dsts(
            std::slice::from_ref(&callee_id),
            &[
                SemEdgeRow {
                    src_id: caller_id.clone(),
                    dst_id: callee_id.clone(),
                    kind: "ref".to_string(),
                },
                SemEdgeRow {
                    src_id: test_id.clone(),
                    dst_id: callee_id.clone(),
                    kind: "test".to_string(),
                },
            ],
        )
        .unwrap();

        let mut callers = db.callers_of(&callee_id).unwrap();
        callers.sort_by(|a, b| a.file.cmp(&b.file));
        assert_eq!(callers.len(), 2);
        assert_eq!(callers[0].name, "user");
        assert_eq!(callers[1].name, "test_target");
        assert_eq!(callers[1].kind, EntityKind::Function);

        // Re-replacing the callee's edges clears the old set.
        db.replace_edges_for_dsts(
            std::slice::from_ref(&callee_id),
            &[SemEdgeRow {
                src_id: caller_id.clone(),
                dst_id: callee_id.clone(),
                kind: "ref".to_string(),
            }],
        )
        .unwrap();
        assert_eq!(db.callers_of(&callee_id).unwrap().len(), 1);
    }

    #[test]
    fn upsert_migrates_a_legacy_caller_id_and_its_edge() {
        let db = Db::open_memory().unwrap();
        let file = "/wt/src/use.rs";
        let legacy_id = entity_id("/wt", file, "caller", EntityKind::Function);
        let current_id =
            crate::semantic_graph::entity_id_at("/wt", file, "caller", EntityKind::Function, 1);
        let callee_id = entity_id("/wt", "/wt/src/lib.rs", "callee", EntityKind::Function);
        db.upsert_entity(&row(
            &legacy_id,
            file,
            "caller",
            EntityKind::Function,
            "legacy-hash",
        ))
        .unwrap();
        db.upsert_entity(&row(
            &callee_id,
            "/wt/src/lib.rs",
            "callee",
            EntityKind::Function,
            "hash",
        ))
        .unwrap();
        db.replace_edges_for_dsts(
            std::slice::from_ref(&callee_id),
            &[SemEdgeRow {
                src_id: legacy_id,
                dst_id: callee_id.clone(),
                kind: "ref".to_string(),
            }],
        )
        .unwrap();

        db.upsert_entity(&row(
            &current_id,
            file,
            "caller",
            EntityKind::Function,
            "current-hash",
        ))
        .unwrap();

        let rows = db.entities_under("/wt").unwrap();
        assert_eq!(rows.iter().filter(|entity| entity.file == file).count(), 1);
        assert_eq!(db.callers_of(&callee_id).unwrap()[0].id, current_id);
    }

    #[test]
    fn edges_from_file_lists_outgoing_edges_and_delete_edges_is_exact() {
        let db = Db::open_memory().unwrap();
        let f = entity_id("/wt", "/wt/a.rs", "f", EntityKind::Function);
        let g = entity_id("/wt", "/wt/b.rs", "g", EntityKind::Function);
        let h = entity_id("/wt", "/wt/b.rs", "h", EntityKind::Function);
        db.upsert_entity(&row(&f, "/wt/a.rs", "f", EntityKind::Function, "h1"))
            .unwrap();
        db.replace_file_entities(
            "/wt/b.rs",
            &[
                row(&g, "/wt/b.rs", "g", EntityKind::Function, "h1"),
                row(&h, "/wt/b.rs", "h", EntityKind::Function, "h1"),
            ],
        )
        .unwrap();
        let edge = |src: &str, dst: &str| SemEdgeRow {
            src_id: src.to_string(),
            dst_id: dst.to_string(),
            kind: "ref".to_string(),
        };
        db.replace_edges_for_dsts(
            &[g.clone(), h.clone(), f.clone()],
            &[edge(&f, &g), edge(&f, &h), edge(&g, &f)],
        )
        .unwrap();

        let mut out = db.edges_from_file("/wt/a.rs").unwrap();
        out.sort_by(|a, b| a.1.cmp(&b.1));
        assert_eq!(
            out,
            vec![
                (edge(&f, &g), "g".to_string()),
                (edge(&f, &h), "h".to_string())
            ]
        );

        db.delete_edges(&[(f.clone(), g.clone())]).unwrap();
        let out = db.edges_from_file("/wt/a.rs").unwrap();
        assert_eq!(out, vec![(edge(&f, &h), "h".to_string())]);
        // The reverse edge g → f is untouched.
        assert_eq!(db.callers_of(&f).unwrap().len(), 1);
    }

    #[test]
    fn replace_file_entities_drops_vanished() {
        let db = Db::open_memory().unwrap();
        let a = entity_id("/wt", "/wt/f.rs", "a", EntityKind::Function);
        let b = entity_id("/wt", "/wt/f.rs", "b", EntityKind::Function);
        let x = entity_id("/wt", "/wt/g.rs", "x", EntityKind::Function);
        let y = entity_id("/wt", "/wt/h.rs", "y", EntityKind::Function);
        db.replace_file_entities(
            "/wt/f.rs",
            &[
                row(&a, "/wt/f.rs", "a", EntityKind::Function, "h1"),
                row(&b, "/wt/f.rs", "b", EntityKind::Function, "h1"),
            ],
        )
        .unwrap();
        db.upsert_entity(&row(&x, "/wt/g.rs", "x", EntityKind::Function, "h1"))
            .unwrap();
        db.upsert_entity(&row(&y, "/wt/h.rs", "y", EntityKind::Function, "h1"))
            .unwrap();
        db.replace_edges_for_dsts(
            &[x.clone(), b.clone(), a.clone()],
            &[
                SemEdgeRow {
                    src_id: b.clone(),
                    dst_id: x.clone(),
                    kind: "call".to_string(),
                },
                SemEdgeRow {
                    src_id: x.clone(),
                    dst_id: b.clone(),
                    kind: "call".to_string(),
                },
                SemEdgeRow {
                    src_id: a.clone(),
                    dst_id: x.clone(),
                    kind: "call".to_string(),
                },
                SemEdgeRow {
                    src_id: y.clone(),
                    dst_id: a.clone(),
                    kind: "call".to_string(),
                },
            ],
        )
        .unwrap();
        // Re-parse: only `a` remains.
        db.replace_file_entities(
            "/wt/f.rs",
            &[row(&a, "/wt/f.rs", "a", EntityKind::Function, "h2")],
        )
        .unwrap();
        assert_eq!(
            db.file_source_hash("/wt/f.rs").unwrap(),
            Some("h2".to_string())
        );
        let degrees = db.caller_degrees().unwrap();
        assert_eq!(
            degrees.iter().find(|(id, _)| id == &x).map(|(_, n)| *n),
            Some(1)
        );
        let dangling_b_edges: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM sem_edge WHERE src_id=?1 OR dst_id=?1",
                params![b],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(dangling_b_edges, 0);
        for (src_id, dst_id) in [(&a, &x), (&y, &a)] {
            let edge_count: i64 = db
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM sem_edge WHERE src_id=?1 AND dst_id=?2",
                    params![src_id, dst_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(edge_count, 1, "edge {src_id} -> {dst_id} should survive");
        }
    }

    #[test]
    fn missing_file_sweep_removes_dead_rows_and_keeps_registered_roots() {
        use crate::store::WorkspaceStore;

        let db = Db::open_memory().unwrap();
        db.put_worktree("live", "/repo", "/live", "main", None, None)
            .unwrap();
        db.put_worktree(
            "remote",
            "/repo",
            "/remote/wt",
            "remote-branch",
            Some(r#"{"path":"/remote/wt","host":"builder"}"#),
            None,
        )
        .unwrap();
        db.upsert_entity(&row(
            "dead",
            "/gone/src/lib.rs",
            "dead",
            EntityKind::Function,
            "h1",
        ))
        .unwrap();
        db.upsert_entity(&row(
            "live",
            "/live/src/lib.rs",
            "live",
            EntityKind::Function,
            "h2",
        ))
        .unwrap();
        db.upsert_entity(&row(
            "remote",
            "/remote/wt/src/lib.rs",
            "remote",
            EntityKind::Function,
            "h3",
        ))
        .unwrap();
        db.conn()
            .execute(
                "INSERT INTO pr_cache(worktree,branch,json,fetched_at) VALUES('/gone/wt','main','[]',1)",
                [],
            )
            .unwrap();

        let mut after_rowid = 0;
        let mut first_scanned = None;
        loop {
            let (scanned, next_rowid) = db.prune_missing_semantic_files(after_rowid, 512).unwrap();
            if first_scanned.is_none() {
                first_scanned = Some(scanned);
            }
            if scanned == 0 {
                break;
            }
            after_rowid = next_rowid;
        }

        assert_eq!(first_scanned.unwrap(), 3);
        assert!(db.file_source_hash("/gone/src/lib.rs").unwrap().is_none());
        assert_eq!(
            db.file_source_hash("/live/src/lib.rs").unwrap().as_deref(),
            Some("h2")
        );
        assert_eq!(
            db.file_source_hash("/remote/wt/src/lib.rs")
                .unwrap()
                .as_deref(),
            Some("h3")
        );
        let orphan_cache_count: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM pr_cache WHERE worktree='/gone/wt'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            orphan_cache_count, 0,
            "terminal sweep must prune orphan caches"
        );
    }

    #[test]
    fn missing_file_sweep_prunes_deleted_files_under_live_root() {
        use crate::store::WorkspaceStore;
        use std::fs;

        let db = Db::open_memory().unwrap();
        let live_root = tempfile::tempdir().unwrap();
        fs::create_dir(live_root.path().join(".git")).unwrap();
        fs::create_dir(live_root.path().join("src")).unwrap();
        let kept_file = live_root.path().join("src/kept.rs");
        fs::write(&kept_file, "pub fn kept() {}\n").unwrap();
        let live_root_path = live_root.path().to_str().unwrap();
        let kept_path = kept_file.to_str().unwrap();
        let gone_path = live_root.path().join("src/gone.rs");
        let gone_path = gone_path.to_str().unwrap();

        db.put_worktree("live", live_root_path, live_root_path, "main", None, None)
            .unwrap();

        let remote_root = tempfile::tempdir().unwrap();
        let remote_root_path = remote_root.path().to_str().unwrap();
        db.put_worktree(
            "remote",
            remote_root_path,
            remote_root_path,
            "remote-branch",
            Some(r#"{"path":"remote","host":"builder"}"#),
            None,
        )
        .unwrap();
        let remote_missing = remote_root.path().join("src/missing.rs");
        let remote_missing = remote_missing.to_str().unwrap();

        let nested_root = live_root.path().join("nested");
        let nested_root_path = nested_root.to_str().unwrap();
        db.put_worktree(
            "nested",
            live_root_path,
            nested_root_path,
            "nested",
            None,
            None,
        )
        .unwrap();
        let nested_missing = nested_root.join("src/missing.rs");
        let nested_missing = nested_missing.to_str().unwrap();

        db.upsert_entity(&row("kept", kept_path, "kept", EntityKind::Function, "h1"))
            .unwrap();
        db.upsert_entity(&row("gone", gone_path, "gone", EntityKind::Function, "h2"))
            .unwrap();
        db.upsert_entity(&row(
            "remote-missing",
            remote_missing,
            "remote_missing",
            EntityKind::Function,
            "h3",
        ))
        .unwrap();
        db.upsert_entity(&row(
            "nested-missing",
            nested_missing,
            "nested_missing",
            EntityKind::Function,
            "h4",
        ))
        .unwrap();
        db.conn()
            .execute(
                "INSERT INTO sem_edge(src_id,dst_id,kind) VALUES('kept','gone','call')",
                [],
            )
            .unwrap();

        let mut after_rowid = 0;
        loop {
            let (scanned, next_rowid) = db.prune_missing_semantic_files(after_rowid, 512).unwrap();
            if scanned == 0 {
                break;
            }
            after_rowid = next_rowid;
        }

        assert!(db.file_source_hash(gone_path).unwrap().is_none());
        assert_eq!(
            db.file_source_hash(kept_path).unwrap().as_deref(),
            Some("h1")
        );
        assert_eq!(
            db.file_source_hash(remote_missing).unwrap().as_deref(),
            Some("h3")
        );
        assert_eq!(
            db.file_source_hash(nested_missing).unwrap().as_deref(),
            Some("h4")
        );
        let edge_count: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM sem_edge", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            edge_count, 0,
            "pruning a missing entity also prunes its edges"
        );
    }

    #[test]
    fn entities_under_prefix_anchors_on_path_boundary() {
        let db = Db::open_memory().unwrap();
        // Two worktrees whose roots share a prefix: `/wt` and `/wt2`.
        let a = entity_id("/wt", "/wt/src/a.rs", "a", EntityKind::Function);
        let sib = entity_id("/wt2", "/wt2/src/b.rs", "b", EntityKind::Function);
        db.upsert_entity(&row(&a, "/wt/src/a.rs", "a", EntityKind::Function, "h1"))
            .unwrap();
        db.upsert_entity(&row(&sib, "/wt2/src/b.rs", "b", EntityKind::Function, "h2"))
            .unwrap();

        let under = db.entities_under("/wt").unwrap();
        // Only `/wt/…`, never the sibling `/wt2/…`.
        assert_eq!(under.len(), 1, "{under:?}");
        assert_eq!(under[0].file, "/wt/src/a.rs");
        // The sibling resolves on its own root.
        assert_eq!(db.entities_under("/wt2").unwrap().len(), 1);
        // A root with no rows yields nothing.
        assert!(db.entities_under("/nowhere").unwrap().is_empty());
    }

    #[test]
    fn prune_unlisted_semantic_files_respects_disk_listing_and_nested_roots() {
        use crate::store::WorkspaceStore;
        use std::fs;

        let db = Db::open_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let nested = root.join("nested");
        fs::create_dir(&nested).unwrap();
        let kept = root.join("kept.rs");
        fs::write(&kept, "pub fn kept() {}\n").unwrap();
        let gone = root.join("gone.rs");
        let listed_missing = root.join("listed.rs");
        let nested_missing = nested.join("missing.rs");
        let sibling = Path::new(&format!("{}2/x.rs", root.to_string_lossy())).to_path_buf();
        let path = |path: &Path| path.to_string_lossy().into_owned();
        let root_s = path(&root);
        let kept_s = path(&kept);
        let gone_s = path(&gone);
        let listed_s = path(&listed_missing);
        let nested_s = path(&nested_missing);
        let sibling_s = path(&sibling);

        db.put_worktree("root", &root_s, &root_s, "main", None, None)
            .unwrap();
        db.put_worktree("nested", &root_s, &path(&nested), "nested", None, None)
            .unwrap();
        for (id, file) in [
            ("kept", kept_s.as_str()),
            ("gone", gone_s.as_str()),
            ("listed", listed_s.as_str()),
            ("nested", nested_s.as_str()),
            ("sibling", sibling_s.as_str()),
        ] {
            db.upsert_entity(&row(id, file, id, EntityKind::Function, "h1"))
                .unwrap();
        }
        db.replace_edges_for_dsts(
            &["kept".to_string()],
            &[SemEdgeRow {
                src_id: "gone".to_string(),
                dst_id: "kept".to_string(),
                kind: "call".to_string(),
            }],
        )
        .unwrap();

        let listed = HashSet::from([listed_s.clone()]);
        assert_eq!(
            db.prune_unlisted_semantic_files(&root_s, &listed).unwrap(),
            1
        );
        let remaining: HashSet<String> = db
            .entities_under(&root_s)
            .unwrap()
            .into_iter()
            .map(|entity| entity.file)
            .collect();
        assert!(remaining.contains(&kept_s));
        assert!(!remaining.contains(&gone_s));
        assert!(remaining.contains(&listed_s));
        assert!(remaining.contains(&nested_s));
        assert_eq!(
            db.file_source_hash(&sibling_s).unwrap().as_deref(),
            Some("h1"),
            "a sibling prefix is outside the requested root"
        );
        let edges: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM sem_edge", [], |row| row.get(0))
            .unwrap();
        assert_eq!(edges, 0, "pruned file edges must be removed too");
    }

    #[test]
    fn entities_under_escapes_like_wildcards() {
        let db = Db::open_memory().unwrap();
        // A path containing a `%` (a LIKE wildcard) must match literally, not as
        // "any characters".
        let pct = entity_id("/w%t", "/w%t/a.rs", "a", EntityKind::Function);
        let other = entity_id("/wXt", "/wXt/a.rs", "a", EntityKind::Function);
        db.upsert_entity(&row(&pct, "/w%t/a.rs", "a", EntityKind::Function, "h1"))
            .unwrap();
        db.upsert_entity(&row(&other, "/wXt/a.rs", "a", EntityKind::Function, "h2"))
            .unwrap();
        let under = db.entities_under("/w%t").unwrap();
        assert_eq!(under.len(), 1, "{under:?}");
        assert_eq!(under[0].file, "/w%t/a.rs");
    }

    #[test]
    fn caller_degrees_counts_distinct_callers_per_callee() {
        let db = Db::open_memory().unwrap();
        let callee = entity_id("/wt", "/wt/a.rs", "target", EntityKind::Function);
        let c1 = entity_id("/wt", "/wt/u1.rs", "u1", EntityKind::Function);
        let c2 = entity_id("/wt", "/wt/u2.rs", "u2", EntityKind::Function);
        db.replace_edges_for_dsts(
            std::slice::from_ref(&callee),
            &[
                // c1 reaches the callee via BOTH a ref and a test edge — counts once.
                SemEdgeRow {
                    src_id: c1.clone(),
                    dst_id: callee.clone(),
                    kind: "ref".to_string(),
                },
                SemEdgeRow {
                    src_id: c1.clone(),
                    dst_id: callee.clone(),
                    kind: "test".to_string(),
                },
                SemEdgeRow {
                    src_id: c2.clone(),
                    dst_id: callee.clone(),
                    kind: "ref".to_string(),
                },
            ],
        )
        .unwrap();
        let degrees = db.caller_degrees().unwrap();
        assert_eq!(degrees.len(), 1);
        assert_eq!(degrees[0].0, callee);
        assert_eq!(degrees[0].1, 2, "distinct callers, not edges");
        // Empty graph → no degrees.
        assert!(
            Db::open_memory()
                .unwrap()
                .caller_degrees()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn entities_under_is_case_sensitive() {
        // SQLite `LIKE` folds ASCII case, which made `/Proj` capture the
        // distinct directory `/proj/…` on a case-sensitive filesystem.
        let db = Db::open_memory().unwrap();
        let upper = entity_id("/Proj", "/Proj/a.rs", "a", EntityKind::Function);
        let lower = entity_id("/proj", "/proj/a.rs", "a", EntityKind::Function);
        db.upsert_entity(&row(&upper, "/Proj/a.rs", "a", EntityKind::Function, "h1"))
            .unwrap();
        db.upsert_entity(&row(&lower, "/proj/a.rs", "a", EntityKind::Function, "h2"))
            .unwrap();
        let under = db.entities_under("/Proj").unwrap();
        assert_eq!(under.len(), 1, "{under:?}");
        assert_eq!(under[0].file, "/Proj/a.rs");
        let under = db.entities_under("/proj").unwrap();
        assert_eq!(under.len(), 1, "{under:?}");
        assert_eq!(under[0].file, "/proj/a.rs");
    }

    #[test]
    fn prune_unlisted_semantic_files_ignores_a_case_variant_root() {
        // Pruning `/case-root` must not reach a missing file under the
        // unregistered, differently-cased `/CASE-ROOT`.
        let db = Db::open_memory().unwrap();
        db.upsert_entity(&row(
            "other",
            "/CASE-ROOT/missing.rs",
            "other",
            EntityKind::Function,
            "h1",
        ))
        .unwrap();
        assert_eq!(
            db.prune_unlisted_semantic_files("/case-root", &HashSet::new())
                .unwrap(),
            0
        );
        assert_eq!(
            db.file_source_hash("/CASE-ROOT/missing.rs")
                .unwrap()
                .as_deref(),
            Some("h1")
        );
    }

    #[test]
    fn path_prefix_bounds_cover_exactly_the_subtree() {
        let (lower, upper) = path_prefix_bounds("/wt");
        let inside = |p: &str| p >= lower.as_str() && p < upper.as_str();
        assert!(inside("/wt/a.rs"));
        assert!(inside("/wt/deep/\u{e9}.rs"));
        assert!(!inside("/wt"));
        assert!(!inside("/wt2/a.rs"));
        assert!(!inside("/wt-x/a.rs"));
        assert!(!inside("/WT/a.rs"));
    }

    /// THE-3359: a file that parsed to zero entities keeps a source hash so the
    /// crawler's skip-on-unchanged check works, without surfacing as an entity.
    #[test]
    fn file_without_entities_keeps_its_source_hash() {
        let db = Db::open_memory().unwrap();
        let id = entity_id("/wt", "/wt/src/mod.rs", "gone", EntityKind::Function);
        db.replace_file_entities(
            "/wt/src/mod.rs",
            &[row(
                &id,
                "/wt/src/mod.rs",
                "gone",
                EntityKind::Function,
                "h1",
            )],
        )
        .unwrap();
        db.replace_file_without_entities("/wt/src/mod.rs", "h2")
            .unwrap();
        assert_eq!(
            db.file_source_hash("/wt/src/mod.rs").unwrap().as_deref(),
            Some("h2")
        );
        assert!(db.entities_under("/wt").unwrap().is_empty());

        // Re-parsing to real entities replaces the marker.
        db.replace_file_entities(
            "/wt/src/mod.rs",
            &[row(
                &id,
                "/wt/src/mod.rs",
                "back",
                EntityKind::Function,
                "h3",
            )],
        )
        .unwrap();
        assert_eq!(
            db.file_source_hash("/wt/src/mod.rs").unwrap().as_deref(),
            Some("h3")
        );
        assert_eq!(db.entities_under("/wt").unwrap().len(), 1);
        let rows: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM sem_entity", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 1, "the marker must not outlive a real parse");
    }

    /// THE-3359: a path whose existence cannot be determined (here ENOTDIR, a
    /// root-proof stand-in for EACCES/EIO) is not treated as deleted by either
    /// sweep.
    #[test]
    fn missing_file_sweeps_keep_rows_whose_existence_is_unknown() {
        use crate::store::WorkspaceStore;
        use std::fs;

        let db = Db::open_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        // `blocker` is a regular file, so stat(`blocker/a.rs`) fails with an
        // error other than NotFound.
        fs::write(root.join("blocker"), "").unwrap();
        let root_s = root.to_string_lossy().into_owned();
        let unknown = format!("{root_s}/blocker/a.rs");
        let gone = format!("{root_s}/gone.rs");
        assert!(Path::new(&unknown).try_exists().is_err());
        db.put_worktree("root", &root_s, &root_s, "main", None, None)
            .unwrap();
        for (id, file) in [("unknown", &unknown), ("gone", &gone)] {
            db.upsert_entity(&row(id, file, id, EntityKind::Function, "h1"))
                .unwrap();
        }

        assert_eq!(
            db.prune_unlisted_semantic_files(&root_s, &HashSet::new())
                .unwrap(),
            1
        );
        assert!(db.file_source_hash(&unknown).unwrap().is_some());
        assert!(db.file_source_hash(&gone).unwrap().is_none());

        db.upsert_entity(&row("gone", &gone, "gone", EntityKind::Function, "h1"))
            .unwrap();
        let (scanned, _) = db.prune_missing_semantic_files(0, 512).unwrap();
        assert_eq!(scanned, 2);
        assert!(db.file_source_hash(&unknown).unwrap().is_some());
        assert!(db.file_source_hash(&gone).unwrap().is_none());
    }

    /// THE-3359: a crawl root or registered root spelled with a trailing slash
    /// still selects and owns its files.
    #[test]
    fn prune_unlisted_and_entities_under_normalise_trailing_slash_roots() {
        use crate::store::WorkspaceStore;
        use std::fs;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let root_s = root.to_string_lossy().into_owned();
        let gone = format!("{root_s}/gone.rs");
        let slashed = format!("{root_s}/");
        fs::create_dir(root.join("live")).unwrap();

        for (crawl, registered) in [(&slashed, &root_s), (&root_s, &slashed)] {
            let db = Db::open_memory().unwrap();
            db.put_worktree("root", &root_s, registered, "main", None, None)
                .unwrap();
            db.upsert_entity(&row("gone", &gone, "gone", EntityKind::Function, "h1"))
                .unwrap();
            assert_eq!(db.entities_under(crawl).unwrap().len(), 1);
            assert_eq!(
                db.prune_unlisted_semantic_files(crawl, &HashSet::new())
                    .unwrap(),
                1,
                "crawl root {crawl:?} must own files of registered root {registered:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn prune_unlisted_through_symlink_uses_canonical_nested_worktree_ownership() {
        use crate::store::WorkspaceStore;
        use std::fs;
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let alias = dir.path().join("alias");
        let nested = real.join("nested");
        fs::create_dir_all(&nested).unwrap();
        symlink(&real, &alias).unwrap();
        let real = real.canonicalize().unwrap();
        let nested = nested.canonicalize().unwrap();
        let gone = real.join("gone.rs").to_string_lossy().into_owned();
        let nested_gone = nested.join("gone.rs").to_string_lossy().into_owned();
        let real_s = real.to_string_lossy().into_owned();
        let alias_s = alias.to_string_lossy().into_owned();
        let nested_s = nested.to_string_lossy().into_owned();
        let db = Db::open_memory().unwrap();
        db.put_worktree("root", &real_s, &real_s, "main", None, None)
            .unwrap();
        db.put_worktree("nested", &real_s, &nested_s, "nested", None, None)
            .unwrap();
        db.upsert_entity(&row("gone", &gone, "gone", EntityKind::Function, "h1"))
            .unwrap();
        db.upsert_entity(&row(
            "nested-gone",
            &nested_gone,
            "nested_gone",
            EntityKind::Function,
            "h1",
        ))
        .unwrap();

        assert_eq!(
            db.prune_unlisted_semantic_files(&alias_s, &HashSet::new())
                .unwrap(),
            1
        );
        assert!(db.file_source_hash(&gone).unwrap().is_none());
        assert!(db.file_source_hash(&nested_gone).unwrap().is_some());
    }

    #[test]
    fn failed_empty_file_marker_insert_preserves_previous_entities() {
        let db = Db::open_memory().unwrap();
        db.replace_file_entities(
            "/wt/src/lib.rs",
            &[row(
                "existing",
                "/wt/src/lib.rs",
                "existing",
                EntityKind::Function,
                "old-hash",
            )],
        )
        .unwrap();
        db.conn()
            .execute_batch(
                "CREATE TRIGGER fail_file_hash BEFORE INSERT ON sem_entity \
                 WHEN NEW.kind='file_source_hash' BEGIN \
                   SELECT RAISE(ABORT, 'forced marker failure'); END;",
            )
            .unwrap();

        assert!(
            db.replace_file_without_entities("/wt/src/lib.rs", "new-hash")
                .is_err()
        );
        assert_eq!(
            db.file_source_hash("/wt/src/lib.rs").unwrap().as_deref(),
            Some("old-hash")
        );
    }

    #[test]
    fn semantic_batch_prepares_entity_insert_once() {
        let mut db = Db::open_memory().unwrap();
        let counts = count_auth(&mut db, classify_semantic);
        let entities = [
            row("a", "/wt/a.rs", "a", EntityKind::Function, "h"),
            row("b", "/wt/a.rs", "b", EntityKind::Function, "h"),
            row("c", "/wt/a.rs", "c", EntityKind::Function, "h"),
        ];

        db.replace_file_entities("/wt/a.rs", &entities).unwrap();
        assert_eq!(auth_count(&counts, "entity_insert"), 1);
        assert_eq!(
            auth_count(&counts, "edge_delete"),
            0,
            "a fresh file must not prepare unused edge deletes"
        );

        // Replacing a file whose entity IDs all survive prepares no edge deletes.
        db.replace_file_entities("/wt/a.rs", &entities).unwrap();
        assert_eq!(auth_count(&counts, "entity_insert"), 2);
        assert_eq!(auth_count(&counts, "edge_delete"), 0);
    }

    #[test]
    fn semantic_edge_rewrites_prepare_statements_once() {
        let mut db = Db::open_memory().unwrap();
        let counts = count_auth(&mut db, classify_semantic);
        let edge = |src: &str, dst: &str| SemEdgeRow {
            src_id: src.to_string(),
            dst_id: dst.to_string(),
            kind: "ref".to_string(),
        };
        let dsts = vec!["d1".to_string(), "d2".to_string(), "d3".to_string()];
        db.replace_edges_for_dsts(&dsts, &[edge("s", "d1"), edge("s", "d2"), edge("s", "d3")])
            .unwrap();
        assert_eq!(auth_count(&counts, "edge_insert"), 1);
        assert_eq!(auth_count(&counts, "edge_delete"), 1);

        counts.lock().unwrap().clear();
        db.replace_edges_for_dsts(&dsts, &[]).unwrap();
        assert_eq!(auth_count(&counts, "edge_delete"), 1);
        assert_eq!(
            auth_count(&counts, "edge_insert"),
            0,
            "an empty edge batch must not prepare an INSERT"
        );

        counts.lock().unwrap().clear();
        db.delete_edges(&[("s".into(), "d1".into()), ("s".into(), "d2".into())])
            .unwrap();
        assert_eq!(auth_count(&counts, "edge_delete"), 1);
    }

    #[test]
    fn replace_file_without_entities_prepares_edge_deletes_once() {
        let mut db = Db::open_memory().unwrap();
        db.conn()
            .execute(
                "INSERT INTO sem_entity(id,file,name,kind,span,source_hash) VALUES
                 ('a','/wt/a.rs','a','function','1-1','h'),
                 ('b','/wt/a.rs','b','function','2-2','h')",
                [],
            )
            .unwrap();
        let counts = count_auth(&mut db, classify_semantic);

        db.replace_file_without_entities("/wt/a.rs", "h").unwrap();
        assert_eq!(
            auth_count(&counts, "edge_delete"),
            2,
            "both edge deletes should be prepared once, not once per row"
        );

        counts.lock().unwrap().clear();
        db.replace_file_without_entities("/wt/empty.rs", "h")
            .unwrap();
        assert_eq!(
            auth_count(&counts, "edge_delete"),
            0,
            "a file with no old entities must not prepare edge deletes"
        );
    }

    #[test]
    fn repeated_edge_remaps_prepare_each_statement_once() {
        let mut db = Db::open_memory().unwrap();
        db.conn()
            .execute_batch(
                "INSERT INTO sem_entity(id,file,name,kind,span,source_hash) VALUES
                   ('old-a','/wt/a.rs','a','function','1-1','h'),
                   ('old-b','/wt/a.rs','b','function','2-2','h'),
                   ('x','/wt/x.rs','x','function','1-1','h'),
                   ('y','/wt/y.rs','y','function','1-1','h');
                 INSERT INTO sem_edge(src_id,dst_id,kind) VALUES
                   ('x','old-a','call'),
                   ('old-a','old-b','call'),
                   ('old-b','y','call');",
            )
            .unwrap();
        let counts = count_auth(&mut db, classify_semantic);

        db.upsert_entity(&row("new-a", "/wt/a.rs", "a", EntityKind::Function, "h"))
            .unwrap();
        db.upsert_entity(&row("new-b", "/wt/a.rs", "b", EntityKind::Function, "h"))
            .unwrap();
        assert_eq!(auth_count(&counts, "edge_insert"), 2);
        assert_eq!(auth_count(&counts, "edge_delete"), 2);

        let edges: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM sem_edge WHERE (src_id,dst_id) IN
                   (VALUES('x','new-a'),('new-a','new-b'),('new-b','y'))",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(edges, 3);
        let total: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM sem_edge", [], |r| r.get(0))
            .unwrap();
        assert_eq!(total, 3);
    }

    #[test]
    fn prune_unlisted_resolves_registered_roots_lazily_once() {
        use crate::store::WorkspaceStore;
        use std::fs;

        let db = Db::open_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let root_s = root.to_string_lossy().into_owned();
        db.put_worktree("root", &root_s, &root_s, "main", None, None)
            .unwrap();
        for index in 0..2 {
            let other = tempfile::tempdir().unwrap();
            let other_s = other.path().to_string_lossy().into_owned();
            db.put_worktree(
                &format!("other{index}"),
                &other_s,
                &other_s,
                "main",
                None,
                None,
            )
            .unwrap();
        }
        let present = root.join("present.rs");
        fs::write(&present, "fn present() {}\n").unwrap();
        let present_s = present.to_string_lossy().into_owned();
        db.upsert_entity(&row(
            "present",
            &present_s,
            "present",
            EntityKind::Function,
            "h",
        ))
        .unwrap();

        // No stale candidate: only the root and file identities resolve.
        reset_path_identity_resolutions();
        assert_eq!(
            db.prune_unlisted_semantic_files(&root_s, &HashSet::new())
                .unwrap(),
            0
        );
        assert_eq!(path_identity_resolutions(), 2);

        // A missing file that is still listed skips the ownership check too.
        let listed_s = root.join("listed.rs").to_string_lossy().into_owned();
        db.upsert_entity(&row(
            "listed",
            &listed_s,
            "listed",
            EntityKind::Function,
            "h",
        ))
        .unwrap();
        reset_path_identity_resolutions();
        let listed = HashSet::from([listed_s]);
        assert_eq!(
            db.prune_unlisted_semantic_files(&root_s, &listed).unwrap(),
            0
        );
        assert_eq!(path_identity_resolutions(), 4);

        // Multiple stale candidates resolve the registered roots once per prune.
        for name in ["a.rs", "b.rs"] {
            let file = root.join(name).to_string_lossy().into_owned();
            db.upsert_entity(&row(name, &file, name, EntityKind::Function, "h"))
                .unwrap();
        }
        reset_path_identity_resolutions();
        assert_eq!(
            db.prune_unlisted_semantic_files(&root_s, &HashSet::new())
                .unwrap(),
            3
        );
        // Root (1) + four files (4) + three registered roots resolved once (3).
        assert_eq!(path_identity_resolutions(), 8);
    }

    #[test]
    fn prune_unlisted_prepares_delete_statements_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("gone");
        let file_a = root.join("a.rs").to_string_lossy().into_owned();
        let file_b = root.join("b.rs").to_string_lossy().into_owned();
        let mut db = Db::open_memory().unwrap();
        db.conn()
            .execute(
                "INSERT INTO sem_entity(id,file,name,kind,span,source_hash) VALUES
                 ('a',?1,'a','function','1-1','h'),
                 ('b',?2,'b','function','1-1','h')",
                params![file_a, file_b],
            )
            .unwrap();
        let counts = count_auth(&mut db, classify_semantic);

        let root_s = root.to_string_lossy().into_owned();
        assert_eq!(
            db.prune_unlisted_semantic_files(&root_s, &HashSet::new())
                .unwrap(),
            2
        );
        assert_eq!(auth_count(&counts, "entity_delete"), 1);
    }

    #[test]
    fn prune_missing_prepares_delete_statements_once() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone");
        let file_a = gone.join("a.rs").to_string_lossy().into_owned();
        let file_b = gone.join("b.rs").to_string_lossy().into_owned();
        let mut db = Db::open_memory().unwrap();
        db.conn()
            .execute(
                "INSERT INTO sem_entity(id,file,name,kind,span,source_hash) VALUES
                 ('a',?1,'a','function','1-1','h'),
                 ('b',?2,'b','function','1-1','h')",
                params![file_a, file_b],
            )
            .unwrap();
        let counts = count_auth(&mut db, classify_semantic);

        let (scanned, _) = db.prune_missing_semantic_files(0, 10).unwrap();
        assert_eq!(scanned, 2);
        assert_eq!(auth_count(&counts, "entity_delete"), 1);
    }

    #[test]
    fn semantic_writes_join_an_open_transaction() {
        let db = Db::open_memory().unwrap();
        let callee = entity_id("/wt", "/wt/a.rs", "target", EntityKind::Function);
        let caller = entity_id("/wt", "/wt/u.rs", "user", EntityKind::Function);
        db.transaction_immediate(|db| -> Result<()> {
            db.replace_file_entities(
                "/wt/a.rs",
                &[row(
                    &callee,
                    "/wt/a.rs",
                    "target",
                    EntityKind::Function,
                    "h1",
                )],
            )?;
            db.upsert_entity(&row(
                &caller,
                "/wt/u.rs",
                "user",
                EntityKind::Function,
                "h2",
            ))?;
            db.replace_edges_for_dsts(
                std::slice::from_ref(&callee),
                &[SemEdgeRow {
                    src_id: caller.clone(),
                    dst_id: callee.clone(),
                    kind: "ref".to_string(),
                }],
            )?;
            assert_eq!(db.callers_of(&callee).unwrap().len(), 1);
            db.delete_edges(&[(caller.clone(), callee.clone())])?;
            db.replace_file_without_entities("/wt/u.rs", "h3")?;
            Ok(())
        })
        .unwrap();
        assert!(db.conn().is_autocommit());
        assert!(db.callers_of(&callee).unwrap().is_empty());
    }

    #[test]
    fn callers_of_returns_each_caller_entity_once_across_edge_kinds() {
        let db = Db::open_memory().unwrap();
        let callee = entity_id("/wt", "/wt/a.rs", "target", EntityKind::Function);
        let caller = entity_id("/wt", "/wt/u.rs", "user", EntityKind::Function);
        db.upsert_entity(&row(
            &caller,
            "/wt/u.rs",
            "user",
            EntityKind::Function,
            "h1",
        ))
        .unwrap();
        db.upsert_entity(&row(
            &callee,
            "/wt/a.rs",
            "target",
            EntityKind::Function,
            "h2",
        ))
        .unwrap();
        db.replace_edges_for_dsts(
            std::slice::from_ref(&callee),
            &[
                SemEdgeRow {
                    src_id: caller.clone(),
                    dst_id: callee.clone(),
                    kind: "ref".to_string(),
                },
                SemEdgeRow {
                    src_id: caller.clone(),
                    dst_id: callee.clone(),
                    kind: "test".to_string(),
                },
            ],
        )
        .unwrap();
        let callers = db.callers_of(&callee).unwrap();
        assert_eq!(callers.len(), 1);
        assert_eq!(callers[0].id, caller);
    }

    #[cfg(unix)]
    #[test]
    fn missing_file_sweep_resolves_nested_ownership_through_symlink_alias() {
        use crate::store::WorkspaceStore;
        use std::fs;
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let nested = real.join("nested");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir(real.join(".git")).unwrap();
        let alias = dir.path().join("alias");
        symlink(&real, &alias).unwrap();
        let real = real.canonicalize().unwrap();
        let nested = nested.canonicalize().unwrap();
        let live_root = real.to_string_lossy().into_owned();
        let nested_alias = alias.join("nested").to_string_lossy().into_owned();
        let nested_gone = nested.join("gone.rs").to_string_lossy().into_owned();

        let db = Db::open_memory().unwrap();
        db.put_worktree("root", &live_root, &live_root, "main", None, None)
            .unwrap();
        db.put_worktree("nested", &live_root, &nested_alias, "nested", None, None)
            .unwrap();
        db.upsert_entity(&row(
            "nested-gone",
            &nested_gone,
            "nested_gone",
            EntityKind::Function,
            "h1",
        ))
        .unwrap();

        let (scanned, _) = db.prune_missing_semantic_files(0, 512).unwrap();
        assert_eq!(scanned, 1);
        assert_eq!(
            db.file_source_hash(&nested_gone).unwrap().as_deref(),
            Some("h1"),
            "the nested registration owns its subtree even when spelled through a symlink"
        );
    }

    #[cfg(unix)]
    #[test]
    fn missing_file_sweep_preserves_nested_lexical_owner_through_symlink() {
        use crate::store::WorkspaceStore;
        use std::fs;
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outer = dir.path().canonicalize().unwrap().join("outer");
        let nested = outer.join("nested");
        fs::create_dir_all(outer.join("src")).unwrap();
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir(outer.join(".git")).unwrap();
        symlink(outer.join("src"), nested.join("link")).unwrap();
        let outer_s = outer.to_string_lossy().into_owned();
        let nested_s = nested.to_string_lossy().into_owned();
        let gone = format!("{nested_s}/link/gone.rs");

        let db = Db::open_memory().unwrap();
        db.put_worktree("outer", &outer_s, &outer_s, "main", None, None)
            .unwrap();
        db.put_worktree("nested", &outer_s, &nested_s, "nested", None, None)
            .unwrap();
        db.upsert_entity(&row("gone", &gone, "gone", EntityKind::Function, "h1"))
            .unwrap();

        let (scanned, _) = db.prune_missing_semantic_files(0, 512).unwrap();
        assert_eq!(scanned, 1);
        assert_eq!(
            db.file_source_hash(&gone).unwrap().as_deref(),
            Some("h1"),
            "the unavailable nested owner keeps its lexically stored path despite the canonical alias"
        );
    }

    #[cfg(unix)]
    #[test]
    fn prune_unlisted_preserves_nested_lexical_owner_through_symlink() {
        use crate::store::WorkspaceStore;
        use std::fs;
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outer = dir.path().canonicalize().unwrap().join("outer");
        let nested = outer.join("nested");
        fs::create_dir_all(outer.join("src")).unwrap();
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir(outer.join(".git")).unwrap();
        symlink(outer.join("src"), nested.join("link")).unwrap();
        let outer_s = outer.to_string_lossy().into_owned();
        let nested_s = nested.to_string_lossy().into_owned();
        let gone = format!("{nested_s}/link/gone.rs");

        let db = Db::open_memory().unwrap();
        db.put_worktree("outer", &outer_s, &outer_s, "main", None, None)
            .unwrap();
        db.put_worktree("nested", &outer_s, &nested_s, "nested", None, None)
            .unwrap();
        db.upsert_entity(&row("gone", &gone, "gone", EntityKind::Function, "h1"))
            .unwrap();

        assert_eq!(
            db.prune_unlisted_semantic_files(&outer_s, &HashSet::new())
                .unwrap(),
            0
        );
        assert_eq!(
            db.file_source_hash(&gone).unwrap().as_deref(),
            Some("h1"),
            "the nested owner is not pruned by an outer crawl through the symlink alias"
        );
    }

    #[test]
    fn semantic_prunes_join_an_open_transaction() {
        use crate::store::WorkspaceStore;
        use std::fs;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        let root_s = root.to_string_lossy().into_owned();
        let unlisted_gone = format!("{root_s}/unlisted_gone.rs");
        let missing_gone = format!("{root_s}/missing_gone.rs");

        let db = Db::open_memory().unwrap();
        db.put_worktree("root", &root_s, &root_s, "main", None, None)
            .unwrap();
        db.upsert_entity(&row(
            "unlisted",
            &unlisted_gone,
            "unlisted",
            EntityKind::Function,
            "h1",
        ))
        .unwrap();
        db.upsert_entity(&row(
            "missing",
            &missing_gone,
            "missing",
            EntityKind::Function,
            "h2",
        ))
        .unwrap();

        db.transaction_immediate(|db| -> Result<()> {
            assert_eq!(
                db.prune_unlisted_semantic_files(&root_s, &HashSet::new())?,
                2
            );
            Ok(())
        })
        .unwrap();
        assert!(db.file_source_hash(&unlisted_gone).unwrap().is_none());
        assert!(db.file_source_hash(&missing_gone).unwrap().is_none());

        db.upsert_entity(&row(
            "missing",
            &missing_gone,
            "missing",
            EntityKind::Function,
            "h2",
        ))
        .unwrap();
        db.transaction_immediate(|db| -> Result<()> {
            let (scanned, _) = db.prune_missing_semantic_files(0, 512)?;
            assert_eq!(scanned, 1);
            Ok(())
        })
        .unwrap();
        assert!(db.file_source_hash(&missing_gone).unwrap().is_none());
    }

    #[test]
    fn semantic_read_then_write_waits_for_the_write_lock() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("semantic.sqlite");
        let lock_owner = Db::open_at(&path).unwrap();
        let callee = entity_id("/wt", "/wt/a.rs", "target", EntityKind::Function);
        let mut waiter = Db::open_at(&path).unwrap();
        lock_owner.conn().execute_batch("BEGIN IMMEDIATE").unwrap();
        lock_owner
            .conn()
            .execute(
                "INSERT INTO ui_state(scope,key,value) VALUES('panel','unrelated','1')",
                [],
            )
            .unwrap();
        static BUSY_SEEN: AtomicBool = AtomicBool::new(false);
        BUSY_SEEN.store(false, Ordering::Release);
        fn note_busy(_: i32) -> bool {
            BUSY_SEEN.store(true, Ordering::Release);
            true
        }
        waiter.conn_mut().busy_handler(Some(note_busy)).unwrap();
        let written = std::thread::spawn(move || {
            waiter.replace_file_entities(
                "/wt/a.rs",
                &[row(
                    &callee,
                    "/wt/a.rs",
                    "target",
                    EntityKind::Function,
                    "h1",
                )],
            )
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !BUSY_SEEN.load(Ordering::Acquire)
            && !written.is_finished()
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        lock_owner.conn().execute_batch("COMMIT").unwrap();
        written.join().unwrap().unwrap();
        assert!(BUSY_SEEN.load(Ordering::Acquire));
        assert_eq!(
            lock_owner.file_source_hash("/wt/a.rs").unwrap().as_deref(),
            Some("h1")
        );
    }
}
