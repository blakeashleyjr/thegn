//! `thegn map` — a ranked, line-budgeted **repo map** of a worktree: the
//! tree-sitter-indexed entities (functions, types, …) grouped by file,
//! most-referenced first. The outline coding agents inject for context, exposed
//! outside the interactive Symbols panel — over the CLI here, and over MCP
//! (`semantic.map`).
//!
//! Reads the worktree entity index (`crate::repo_index`); when it is empty and
//! no compositor has crawled the worktree, the verb builds a capped index inline
//! (its own process's time). Pure rendering lives in
//! [`thegn_core::repo_map`] — this shell only resolves the worktree, reads the
//! store, and prints.

use anyhow::Result;
use std::path::{Path, PathBuf};
use thegn_core::config::Config;
use thegn_core::outln;

use super::{emit_json, resolve_worktree};

/// Run `thegn map`.
pub fn run(
    cfg: &Config,
    worktree: Option<String>,
    budget: Option<usize>,
    file: Option<String>,
    json: bool,
) -> Result<()> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let root = index_root(resolve_worktree(worktree), &cwd);
    let budget = budget.unwrap_or_else(|| cfg.semantic.budget()).max(1);
    let cap = cfg.semantic.file_cap();

    let db = thegn_core::db::Db::open()?;
    let load = crate::repo_index::load_repo_map(&root, cap, &db, file.as_deref());

    if json {
        let rows = load.map.rows(budget);
        emit_json(&serde_json::json!({
            "worktree": root.to_string_lossy(),
            "has_indexable_files": load.has_ts_files,
            "available": load.unavailable.is_none(),
            "message": load.unavailable.as_ref().map(ToString::to_string),
            "partial": load.map.partial(),
            "total": load.map.total(),
            "shown": rows.len(),
            "rows": rows,
        }))?;
        return Ok(());
    }

    if let Some(message) = load.unavailable {
        anyhow::bail!("semantic map unavailable: {message}");
    }

    if !load.has_ts_files {
        outln!(
            "no tree-sitter-served files in {} (rust/ts/tsx/js/py/go)",
            root.display()
        );
        return Ok(());
    }
    if load.map.is_empty() {
        // Has indexable files but none carry a named entity (e.g. all config /
        // data modules) — say so rather than printing a bare map.
        outln!("no named entities indexed in {}", root.display());
        return Ok(());
    }
    outln!("{}", load.map.render(budget));
    Ok(())
}

/// The worktree key the entity index is stored under: absolute and resolved
/// through the filesystem when it exists, so parent segments are interpreted
/// after symlink traversal instead of being collapsed lexically.
/// `--worktree ~/wt/foo/` (shell completion) or `--worktree .` otherwise built
/// a `<root>//%` or `./%` index prefix that never matched the stored rows, so
/// the map came back empty and every run re-crawled.
fn index_root(root: PathBuf, cwd: &Path) -> PathBuf {
    let absolute = if root.is_absolute() {
        root
    } else {
        cwd.join(root)
    };
    absolute
        .canonicalize()
        .unwrap_or_else(|_| absolute.components().collect())
}

#[cfg(test)]
mod tests {
    use super::index_root;
    use std::path::{Path, PathBuf};
    use thegn_core::store::SemanticStore;

    #[test]
    fn index_root_matches_the_stored_worktree_key() {
        let cwd = Path::new("/home/build-host-1/wt/foo");
        for (arg, want) in [
            ("/home/build-host-1/wt/foo/", "/home/build-host-1/wt/foo"),
            ("/home/build-host-1/wt//foo", "/home/build-host-1/wt/foo"),
            (".", "/home/build-host-1/wt/foo"),
            ("./", "/home/build-host-1/wt/foo"),
            ("sub/", "/home/build-host-1/wt/foo/sub"),
            ("/home/build-host-1/wt/foo", "/home/build-host-1/wt/foo"),
        ] {
            assert_eq!(
                index_root(PathBuf::from(arg), cwd),
                Path::new(want),
                "{arg}"
            );
            assert!(
                !index_root(PathBuf::from(arg), cwd)
                    .to_string_lossy()
                    .ends_with('/')
            );
        }
    }

    #[test]
    fn parent_and_dot_spellings_reuse_preloaded_map_rows() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let root = root.canonicalize().unwrap();
        let cwd = root.join("sub");
        let db = thegn_core::db::Db::open_memory().unwrap();
        for (file, id, name) in [
            (root.join("a.rs"), "root-entity", "root-indexed"),
            (cwd.join("b.rs"), "sub-entity", "sub-indexed"),
        ] {
            db.replace_file_entities(
                &file.to_string_lossy(),
                &[thegn_core::store::SemEntityRow {
                    id: id.into(),
                    file: file.to_string_lossy().into_owned(),
                    name: name.into(),
                    kind: thegn_core::semantic::EntityKind::Function,
                    start_line: 1,
                    end_line: 1,
                    source_hash: "hash".into(),
                }],
            )
            .unwrap();
        }

        let trailing_root = format!("{}/", root.display());
        // The parent root covers both preloaded rows; `.` only the subdirectory's.
        for (spelling, expected_total, expected_name) in [
            ("..", 2, "root-indexed"),
            (".", 1, "sub-indexed"),
            (trailing_root.as_str(), 2, "root-indexed"),
        ] {
            let indexed_root = index_root(PathBuf::from(spelling), &cwd);
            let load = crate::repo_index::load_repo_map(&indexed_root, 10, &db, None);
            assert_eq!(load.map.total(), expected_total, "{spelling}");
            assert!(
                load.map
                    .rows(10)
                    .iter()
                    .any(|row| row.name == expected_name),
                "{spelling}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn parent_resolution_follows_symlinks_before_dot_dot() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let alias_root = temp.path().join("repo");
        let target = temp.path().join("target");
        let target_sub = target.join("sub");
        std::fs::create_dir_all(&alias_root).unwrap();
        std::fs::create_dir_all(&target_sub).unwrap();
        symlink(&target_sub, alias_root.join("link")).unwrap();

        assert_eq!(
            index_root(PathBuf::from(".."), &alias_root.join("link")),
            target.canonicalize().unwrap()
        );
    }
}
