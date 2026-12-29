//! Warn when a session prompt names files in a sandbox-private `/tmp`.

use std::path::{Path, PathBuf};

use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::remote::GitLoc;
use thegn_core::store::WorkspaceStore;

/// Print a non-blocking warning for prompt paths that will disappear with the
/// worker's private `/tmp`. All resolution is local and best-effort: a failure
/// to determine the effective sandbox leaves the launch unchanged and quiet.
#[expect(
    clippy::disallowed_macros,
    reason = "user-visible launch warning on stderr"
)]
pub(crate) fn warn_if_private_tmp(cfg: &Config, worktree: &str, prompt: &str) {
    let paths = thegn_core::sandbox_tmp_hint::tmp_paths_in(prompt);
    if paths.is_empty() {
        return;
    }
    let Some((env_name, spec)) = resolve_spec(cfg, worktree) else {
        return;
    };
    let paths = thegn_core::sandbox_tmp_hint::private_tmp_paths(&spec, &paths);
    if paths.is_empty() {
        return;
    }
    for line in safe_warning_lines(&env_name, &paths) {
        eprintln!("{line}");
        tracing::warn!(target: "thegn::session", "{line}");
    }
}

fn safe_warning_lines(env_name: &str, paths: &[String]) -> Vec<String> {
    let env_name = thegn_core::pipeline_report::display_cell(env_name);
    let paths = paths
        .iter()
        .map(|path| thegn_core::pipeline_report::display_cell(path))
        .collect::<Vec<_>>();
    thegn_core::sandbox_tmp_hint::warning_lines(&env_name, &paths)
}

fn resolve_spec(
    cfg: &Config,
    worktree: &str,
) -> Option<(String, thegn_core::sandbox::SandboxSpec)> {
    let path = Path::new(worktree);
    let (loc, opened_db) = GitLoc::for_worktree_op_shared(path, "session tmp warning").ok()?;
    // Resolving a remote GitLoc would run git through its transport. The
    // warning is deliberately a cheap offline hint, so leave those launches
    // silent rather than probing a remote environment from the CLI.
    if !matches!(&loc, GitLoc::Local(_)) {
        return None;
    }

    let db = match opened_db {
        Some(db) => db,
        None => Db::open().ok()?,
    };
    let repo_root = db
        .repo_root_for(worktree)
        .ok()
        .flatten()
        .filter(|root| !root.is_empty())
        .map(PathBuf::from)
        .or_else(|| crate::merge_ops::repo_root_of(path))?;
    let selection = db
        .effective_env_selection(worktree, &repo_root.to_string_lossy())
        .ok()?;
    let environment = cfg.resolve_env(&repo_root, &loc, path, &selection);
    if environment.unresolved_selection || environment.is_remote() {
        return None;
    }
    let env_name = environment.name.clone();
    let name = thegn_core::sandbox::container_name_for_config_profile(worktree, &cfg.profile);
    let spec = thegn_core::sandbox::resolve(&environment.sandbox, &loc, &name)
        .ok()
        .flatten()?;
    Some((env_name, spec))
}

#[cfg(test)]
mod tests {
    use super::{resolve_spec, safe_warning_lines};
    use thegn_core::config::Config;
    use thegn_core::db::Db;

    #[test]
    fn warning_paths_cannot_add_terminal_control_or_diagnostic_lines() {
        let lines = safe_warning_lines("local", &["/tmp/secret\u{1b}[31mforged".into()]);
        assert_eq!(lines.len(), 1);
        assert!(!lines[0].contains('\n'));
        assert!(!lines[0].contains('\u{1b}'));
    }

    #[test]
    fn warning_env_name_cannot_add_terminal_control_or_diagnostic_lines() {
        let lines =
            safe_warning_lines("hostile\u{1b}[31m\nforged\u{202e}", &["/tmp/secret".into()]);
        assert_eq!(lines.len(), 1);
        assert!(!lines[0].contains('\n'));
        assert!(!lines[0].contains('\u{1b}'));
        assert!(!lines[0].contains('\u{202e}'));
    }

    #[test]
    fn resolve_spec_opens_the_state_database_once() {
        let _state = crate::testenv::IsolatedState::new();
        drop(Db::open().expect("create isolated state database"));
        let worktree = tempfile::tempdir().expect("temporary worktree");
        let before = thegn_core::db_open_stats::total_opens();
        let resolved = resolve_spec(
            &Config::default(),
            worktree.path().to_str().expect("utf8 worktree path"),
        );
        assert!(
            resolved.is_none(),
            "an unregistered temp dir has no sandbox"
        );
        assert_eq!(thegn_core::db_open_stats::total_opens() - before, 1);
    }
}
