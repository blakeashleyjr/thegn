//! CLI composition for session forks.
//!
//! The daemon remains the only spawn owner. This module handles the optional
//! worktree-create step and formats the resulting control response.

use anyhow::{Context, Result, bail};
use std::path::{Component, Path, PathBuf};

use thegn_core::outln;
use thegn_svc::control::client::ControlClient;
use thegn_svc::control::{ForkSpec, WorktreeCreateReq};

/// Refuse a relative `--cwd` before anything is sent (THE-3310). The daemon
/// would open the child PTY relative to its *own* working directory, and the
/// `--fork-worktree` remap could never match it against the source root, so it
/// silently fell back to the new worktree root. Resolving it against the CLI's
/// cwd is wrong too: the daemon may be remote.
pub(crate) fn refuse_relative_cwd(cwd: &str) -> Result<()> {
    if Path::new(cwd).is_absolute() {
        return Ok(());
    }
    Err(crate::public_refusal(format!(
        "session fork --cwd must be an absolute path (got `{cwd}`)"
    )))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run(
    client: &ControlClient,
    session: String,
    harness: Option<String>,
    agent: Option<String>,
    cwd: Option<String>,
    worktree: Option<String>,
    scrollback: bool,
    fork_worktree: bool,
    tab: bool,
    json: bool,
) -> Result<()> {
    let mut final_cwd = cwd;
    let mut final_worktree = worktree;
    let mut created_worktree: Option<String> = None;

    if fork_worktree {
        if harness.is_some() {
            bail!("--fork-worktree applies only to a live daemon session");
        }
        let sessions = client.sessions().await?;
        let source = sessions
            .iter()
            .find(|info| info.id == session)
            .context("source session not found")?;
        if source.exited_at_ms.is_some() {
            bail!("source session has exited; use sessions.open for a cold start");
        }
        let source_wt = source
            .worktree
            .as_deref()
            .filter(|path| !path.is_empty())
            .context("source session has no worktree for --fork-worktree")?;
        let branch = format!("fork/{session}");
        let created = client
            .worktree_create(&WorktreeCreateReq {
                repo: Some(source_wt.to_string()),
                issue: None,
                branch: Some(branch),
                env_name: None,
            })
            .await
            .context("create fork worktree")?;
        let new_root = PathBuf::from(&created.path);
        let old_root = Path::new(source_wt);
        final_cwd = Some(match final_cwd {
            Some(path) => remap_cwd(old_root, &new_root, Path::new(&path)),
            None => created.path.clone(),
        });
        final_worktree = Some(created.path.clone());
        created_worktree = Some(created.path);
    }

    let info = match client
        .fork(&ForkSpec {
            session,
            harness,
            agent,
            cwd: final_cwd,
            worktree: final_worktree,
            scrollback,
            adopt: true,
            tab,
        })
        .await
    {
        Ok(info) => info,
        Err(error) => {
            if let Some(path) = created_worktree {
                bail!("{error}; fork worktree survives at {path}");
            }
            return Err(error);
        }
    };
    if json {
        // Through the chokepoint, which also makes this COMPACT like every
        // other `--json` in the CLI. It was the lone `to_string_pretty`, so a
        // consumer parsing the fleet of verbs got one differently-shaped
        // document from this one.
        super::emit_json(&info)?;
    } else {
        let lineage = info
            .forked_from
            .as_deref()
            .map(|source| format!(" (forked from {source})"))
            .unwrap_or_default();
        outln!("{}{}", info.id, lineage);
    }
    Ok(())
}

fn remap_cwd(old_root: &Path, new_root: &Path, cwd: &Path) -> String {
    cwd.strip_prefix(old_root)
        .ok()
        .filter(|relative| {
            !relative
                .components()
                .any(|component| component == Component::ParentDir)
        })
        .map(|relative| new_root.join(relative))
        .unwrap_or_else(|| new_root.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::{refuse_relative_cwd, remap_cwd};
    use std::path::Path;

    #[test]
    fn relative_cwd_is_refused_with_a_public_message() {
        let error = refuse_relative_cwd("src").expect_err("relative --cwd must be refused");
        let shown = crate::user_error_message(&error);
        assert!(shown.contains("--cwd must be an absolute path"), "{shown}");
        assert!(shown.contains("`src`"), "{shown}");
        let absolute = std::env::current_dir().unwrap().join("old/src");
        refuse_relative_cwd(absolute.to_str().expect("native absolute path"))
            .expect("absolute --cwd is accepted");
    }

    #[test]
    fn fork_worktree_conflicts_with_an_explicit_worktree() {
        use clap::Parser as _;

        let parse = |extra: &[&str]| {
            let mut argv = vec!["thegn", "session", "fork", "s1"];
            argv.extend_from_slice(extra);
            crate::Cli::try_parse_from(argv)
        };
        let error = parse(&["--fork-worktree", "--worktree", "/x"])
            .err()
            .expect("--fork-worktree must refuse an explicit --worktree");
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        assert!(parse(&["--fork-worktree"]).is_ok());
        assert!(parse(&["--worktree", "/x"]).is_ok());
    }

    #[test]
    fn remaps_a_cwd_inside_the_source_worktree() {
        assert_eq!(
            remap_cwd(Path::new("/old"), Path::new("/new"), Path::new("/old/src")),
            "/new/src"
        );
    }

    #[test]
    fn outside_cwd_falls_back_to_the_new_worktree_root() {
        assert_eq!(
            remap_cwd(
                Path::new("/old"),
                Path::new("/new"),
                Path::new("/elsewhere")
            ),
            "/new"
        );
    }

    #[test]
    fn cwd_with_parent_traversal_falls_back_to_the_new_worktree_root() {
        assert_eq!(
            remap_cwd(
                Path::new("/old"),
                Path::new("/new"),
                Path::new("/old/../outside")
            ),
            "/new"
        );
    }
}
