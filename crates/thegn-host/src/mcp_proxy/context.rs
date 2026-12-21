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
    let toplevel_path = git_path(cwd, &["rev-parse", "--show-toplevel"]);
    let branch = git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])
        .filter(|b| b != "HEAD")
        .or_else(|| git(cwd, &["symbolic-ref", "--short", "HEAD"]));
    // The shared object store's parent is the primary checkout → the "repo".
    let common_path = git_path(
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    );
    context_from_paths(toplevel_path, common_path, branch)
}

fn context_from_paths(
    toplevel_path: Option<std::path::PathBuf>,
    common_path: Option<std::path::PathBuf>,
    branch: Option<String>,
) -> WorktreeContext {
    let common = common_path.as_deref().and_then(Path::to_str);
    let toplevel = toplevel_path.as_deref().and_then(Path::to_str);
    let repo_root = common_path
        .as_deref()
        .and_then(Path::parent)
        .and_then(Path::to_str)
        .or(toplevel)
        .map(str::to_owned);

    // workspace = the repo's name; worktree = this worktree's own dir name.
    let workspace = repo_root
        .as_deref()
        .map(Path::new)
        .or(toplevel.map(Path::new))
        .and_then(basename);
    let worktree = toplevel.map(Path::new).and_then(basename);

    // Partition identities require the exact absolute paths Git reported.
    // Keep the repo-root placeholder's historical toplevel fallback separate:
    // a missing common-dir probe must withhold workspace scope.
    let repo_common_dir = common.map(str::to_owned);

    WorktreeContext {
        workspace,
        worktree,
        repo_root,
        branch,
        repo_common_dir,
        worktree_root: toplevel.map(str::to_owned),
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

fn git_path(cwd: &Path, args: &[&str]) -> Option<std::path::PathBuf> {
    thegn_core::util::git_out_path(cwd, args).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::mcp::config::ProxyScope;
    use thegn_core::mcp::proxy::partition::{expand_placeholders, partition_key};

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

    #[test]
    fn trailing_space_paths_keep_distinct_keys_and_exact_root_expansion() {
        let tmp = tempfile::tempdir().unwrap();
        let plain = tmp.path().join("acme");
        let trailing_space = tmp.path().join("acme ");
        init_repo(&plain);
        init_repo(&trailing_space);

        let plain_context = resolve(&plain);
        let spaced_context = resolve(&trailing_space);
        assert_ne!(
            partition_key(ProxyScope::Workspace, &plain_context).unwrap(),
            partition_key(ProxyScope::Workspace, &spaced_context).unwrap()
        );
        assert_ne!(
            partition_key(ProxyScope::Worktree, &plain_context).unwrap(),
            partition_key(ProxyScope::Worktree, &spaced_context).unwrap()
        );
        assert_eq!(
            expand_placeholders("{worktree_root}", &spaced_context).unwrap(),
            trailing_space.to_str().unwrap()
        );
    }

    #[test]
    fn missing_common_dir_probe_does_not_fall_back_to_toplevel_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let toplevel = tmp.path().join("repo");
        init_repo(&toplevel);

        let context = context_from_paths(Some(toplevel.clone()), None, None);
        assert_eq!(context.worktree_root.as_deref(), toplevel.to_str());
        assert!(context.repo_common_dir.is_none());
        assert!(partition_key(ProxyScope::Workspace, &context).is_err());
        // The placeholder fallback remains useful independently of partition identity.
        assert_eq!(context.repo_root.as_deref(), toplevel.to_str());
    }

    #[test]
    fn unborn_branch_resolves_from_symbolic_head() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("fresh-repo");
        init_repo(&repo);

        let context = resolve(&repo);

        assert_eq!(context.branch.as_deref(), Some("main"));
    }

    #[cfg(unix)]
    #[test]
    fn unrepresentable_git_paths_withhold_absolute_identities() {
        use std::os::unix::ffi::OsStringExt;

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp
            .path()
            .join(std::ffi::OsString::from_vec(b"repo-\xff".to_vec()));
        init_repo(&path);

        let context = resolve(&path);
        assert!(context.repo_common_dir.is_none());
        assert!(context.worktree_root.is_none());
        assert!(partition_key(ProxyScope::Workspace, &context).is_err());
        assert!(partition_key(ProxyScope::Worktree, &context).is_err());
    }

    #[test]
    fn nested_shim_cwd_resolves_absolute_worktree_root() {
        let dir = tempfile::tempdir().expect("temporary worktree root");
        let root = dir.path();
        init_repo(root);
        let nested = root.join("nested").join("shim");
        std::fs::create_dir_all(&nested).expect("nested shim directory");

        let context = resolve(&nested);
        assert_eq!(context.worktree_root.as_deref(), root.to_str());
    }
}
