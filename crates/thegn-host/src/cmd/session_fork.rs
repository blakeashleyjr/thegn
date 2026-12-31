//! CLI composition for session forks.
//!
//! The daemon remains the only spawn owner. This module handles the optional
//! worktree-create step and formats the resulting control response.

use anyhow::{Context, Result};
use std::error::Error as StdError;
use std::fmt;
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
                ..Default::default()
            })
            .await
            .context("create fork worktree")?
            .worktree;
        let new_root = PathBuf::from(&created.path);
        let old_root = Path::new(source_wt);
        final_cwd = Some(remap_fork_cwd(
            final_cwd.as_deref(),
            source.cwd.as_deref(),
            old_root,
            &new_root,
        ));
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
            return Err(fork_failure(
                error.context(ForkControlRequest),
                created_worktree,
            ));
        }
    };
    if json {
        // Through the chokepoint, which also makes this COMPACT like every
        // other `--json` in the CLI. It was the lone `to_string_pretty`, so a
        // consumer parsing the fleet of verbs got one differently-shaped
        // document from this one.
        super::emit_json(&info)?;
    } else {
        outln!("{}", fork_summary(&info.id, info.forked_from.as_deref()));
    }
    Ok(())
}

fn fork_summary(id: &str, forked_from: Option<&str>) -> String {
    let id = thegn_core::pipeline_report::display_cell(id);
    match forked_from {
        Some(source) => format!(
            "{id} (forked from {})",
            thegn_core::pipeline_report::display_cell(source)
        ),
        None => id,
    }
}

/// A failed fork after `--fork-worktree` created a worktree must tell the user
/// where that worktree is. The note is a public refusal layered as context, so
/// `main` shows it (an ordinary error is replaced by a generic message) while
/// the underlying cause stays in the chain for stale-daemon detection and logs.
fn fork_failure(error: anyhow::Error, created_worktree: Option<String>) -> anyhow::Error {
    match created_worktree {
        Some(path) => error.context(crate::PublicRefusal(format!(
            "session fork failed; fork worktree survives at {}",
            thegn_core::pipeline_report::display_cell(&path)
        ))),
        None => error,
    }
}

/// Marks errors returned by the daemon fork request so a broken control
/// transport is not mistaken for the CLI's terminal output being closed.
#[derive(Debug)]
pub(crate) struct ForkControlRequest;

impl fmt::Display for ForkControlRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("fork control request failed")
    }
}

impl StdError for ForkControlRequest {}

fn remap_fork_cwd(
    override_cwd: Option<&str>,
    source_cwd: Option<&str>,
    old_root: &Path,
    new_root: &Path,
) -> String {
    override_cwd
        .or(source_cwd)
        .map(|cwd| remap_cwd(old_root, new_root, Path::new(cwd)))
        .unwrap_or_else(|| new_root.to_string_lossy().into_owned())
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
    use super::{
        ForkControlRequest, fork_failure, fork_summary, refuse_relative_cwd, remap_cwd,
        remap_fork_cwd,
    };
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

    #[test]
    fn omitted_cwd_preserves_the_source_session_subdirectory() {
        assert_eq!(
            remap_fork_cwd(
                None,
                Some("/old/src/api"),
                Path::new("/old"),
                Path::new("/new")
            ),
            "/new/src/api"
        );
    }

    #[test]
    fn fork_control_failure_is_marked_for_cli_error_disposition() {
        let error = anyhow::anyhow!(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
            .context(ForkControlRequest);
        assert!(error.downcast_ref::<ForkControlRequest>().is_some());
    }

    #[test]
    fn fork_summary_sanitizes_hostile_identity_and_lineage() {
        let line = fork_summary(
            "s1\u{1b}[2J\nforged\u{202e}",
            Some("source\u{1b}[31m\nforged\u{202e}"),
        );
        assert!(line.contains("forged"), "{line}");
        assert!(line.contains("forked from"), "{line}");
        assert!(!line.contains('\n'));
        assert!(!line.contains('\u{1b}'));
        assert!(!line.contains('\u{202e}'));
    }

    #[test]
    fn surviving_worktree_path_is_rendered_as_one_line() {
        let error = fork_failure(
            anyhow::anyhow!("daemon refused the fork"),
            Some("/wt/fork-s1\nforged diagnostic".into()),
        );
        let refusal = error
            .downcast_ref::<crate::PublicRefusal>()
            .expect("surviving worktree note is a public refusal");
        assert!(!refusal.to_string().contains('\n'));
    }
}
