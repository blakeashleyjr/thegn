//! CLI composition for session forks.
//!
//! The daemon remains the only spawn owner. This module handles the optional
//! worktree-create step and formats the resulting control response.

use anyhow::{Context, Result};
use std::path::{Component, Path, PathBuf};

use thegn_core::outln;
use thegn_svc::control::client::ControlClient;
use thegn_svc::control::{ForkSpec, WorktreeCreateReq};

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
            return Err(crate::public_refusal(
                "--fork-worktree applies only to a live daemon session",
            ));
        }
        let sessions = client.sessions().await?;
        let source = sessions
            .iter()
            .find(|info| info.id == session)
            .ok_or_else(|| crate::public_refusal("source session not found"))?;
        if source.exited_at_ms.is_some() {
            return Err(crate::public_refusal(
                "source session has exited; use session open for a cold start",
            ));
        }
        let source_wt = source
            .worktree
            .as_deref()
            .filter(|path| !path.is_empty())
            .ok_or_else(|| {
                crate::public_refusal("source session has no worktree for --fork-worktree")
            })?;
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
        Err(error) => return Err(fork_failure(error, created_worktree)),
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

/// A failed fork after `--fork-worktree` created a worktree must tell the user
/// where that worktree is. The note is a public refusal layered as context, so
/// `main` shows it (an ordinary error is replaced by a generic message) while
/// the underlying cause stays in the chain for stale-daemon detection and logs.
fn fork_failure(error: anyhow::Error, created_worktree: Option<String>) -> anyhow::Error {
    match created_worktree {
        Some(path) => error.context(crate::PublicRefusal(format!(
            "session fork failed; fork worktree survives at {path}"
        ))),
        None => error,
    }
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
    use super::{fork_failure, remap_cwd};
    use std::path::Path;

    #[test]
    fn fork_failure_publishes_the_surviving_worktree_and_keeps_the_cause() {
        let error = fork_failure(
            anyhow::anyhow!("daemon refused the fork"),
            Some("/wt/fork-s1".into()),
        );
        let refusal = error
            .downcast_ref::<crate::PublicRefusal>()
            .expect("surviving worktree note is a public refusal");
        assert!(refusal.to_string().contains("/wt/fork-s1"));
        assert!(format!("{error:#}").contains("daemon refused the fork"));

        let plain = fork_failure(anyhow::anyhow!("daemon refused the fork"), None);
        assert!(plain.downcast_ref::<crate::PublicRefusal>().is_none());
    }

    #[tokio::test]
    async fn fork_worktree_with_harness_is_a_public_refusal() {
        let client = thegn_svc::control::client::ControlClient::new(
            thegn_svc::control::client::ControlAddr::Unix("/nonexistent/thegn.sock".into()),
        );
        let error = super::run(
            &client,
            "s1".into(),
            Some("claude".into()),
            None,
            None,
            None,
            false,
            true,
            false,
            false,
        )
        .await
        .expect_err("--fork-worktree with --harness must be refused");
        let refusal = error
            .downcast_ref::<crate::PublicRefusal>()
            .expect("refusal is shown to the user, not replaced by a generic message");
        assert!(refusal.to_string().contains("--fork-worktree"));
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
