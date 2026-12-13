//! Resolve the connecting shim's [`WorktreeContext`] from its cwd.
//!
//! An agent launches `thegn mcp proxy` from inside its pane, so the cwd is the
//! worktree. We read the identity from git (bounded subprocess calls — this is
//! a CLI command, never the event loop). Any field that cannot be resolved is
//! left `None`; a scoped upstream then withholds itself (partition leakage is a
//! correctness bug, handled in core).

use std::path::Path;

use thegn_core::mcp::proxy::partition::WorktreeContext;

/// Resolve from the current directory.
pub fn resolve_from_cwd() -> WorktreeContext {
    let cwd = std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
    resolve(&cwd)
}

/// Resolve the worktree identity anchored at `cwd`.
pub fn resolve(cwd: &Path) -> WorktreeContext {
    let toplevel = git(cwd, &["rev-parse", "--show-toplevel"]);
    let branch = git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]).filter(|b| b != "HEAD");
    // The shared object store's parent is the primary checkout → the "repo".
    let common = git(
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    );
    let repo_root = common
        .as_deref()
        .map(Path::new)
        .and_then(Path::parent)
        .map(|p| p.to_string_lossy().into_owned());

    // workspace = the repo's name; worktree = this worktree's own dir name.
    let workspace = repo_root
        .as_deref()
        .map(Path::new)
        .or(toplevel.as_deref().map(Path::new))
        .and_then(basename);
    let worktree = toplevel.as_deref().map(Path::new).and_then(basename);

    // Absolute identities key the partitions (THE-3403): basenames collide
    // across repos, paths do not. A repo whose common dir cannot be read falls
    // back to its toplevel, matching `repo_root` above.
    let repo_common_dir = common.or_else(|| toplevel.clone());

    WorktreeContext {
        workspace,
        worktree,
        repo_root: repo_root.or_else(|| toplevel.clone()),
        branch,
        repo_common_dir,
        worktree_root: toplevel,
    }
}

fn basename(p: &Path) -> Option<String> {
    p.file_name().map(|n| n.to_string_lossy().into_owned())
}

/// Run a git command anchored at `cwd`, returning trimmed stdout on success.
#[expect(
    clippy::disallowed_methods,
    reason = "CLI/shim path (`thegn mcp proxy`, `mcp status`, doctor) — never the event loop; see the module doc"
)]
fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    let out = thegn_core::util::git_cmd(cwd).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::mcp::config::ProxyScope;
    use thegn_core::mcp::proxy::partition::partition_key;

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture builds a throwaway repo; not the event loop"
    )]
    fn init_repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        let ok = thegn_core::util::git_cmd(dir)
            .args(["init", "-q", "-b", "main"])
            .status()
            .unwrap()
            .success();
        assert!(ok, "git init {}", dir.display());
    }

    // THE-3403: two repos with the same basename (`/a/acme`, `/b/acme`) must
    // resolve to distinct workspace and worktree partition keys.
    #[test]
    fn same_named_repos_resolve_to_distinct_partition_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a").join("acme");
        let b = tmp.path().join("b").join("acme");
        init_repo(&a);
        init_repo(&b);
        let ca = resolve(&a);
        let cb = resolve(&b);
        assert_eq!(ca.workspace.as_deref(), Some("acme"));
        assert_eq!(ca.workspace, cb.workspace, "names collide by construction");
        for scope in [ProxyScope::Workspace, ProxyScope::Worktree] {
            assert_ne!(
                partition_key(scope, &ca).unwrap(),
                partition_key(scope, &cb).unwrap(),
                "{scope:?} key collided across same-named repos"
            );
        }
        // {worktree_root} is the worktree's absolute toplevel.
        let root = ca.worktree_root.expect("worktree_root");
        assert_eq!(
            Path::new(&root).canonicalize().unwrap(),
            a.canonicalize().unwrap()
        );
    }
}
