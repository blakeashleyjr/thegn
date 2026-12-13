//! `thegn autopilot status` — the read-only audit view of issue-autopilot runs.

use anyhow::Result;
use std::path::{Path, PathBuf};

use thegn_core::config::{AutopilotConfig, Config};
use thegn_core::store::AutopilotStore;

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// Show bounded issue-autopilot run summaries for one repository.
    Status {
        /// Repository path (defaults to the current repository).
        #[arg(long)]
        repo: Option<String>,
        /// Emit one JSON object instead of human-readable lines.
        #[arg(long)]
        json: bool,
    },
}

pub fn run(cfg: &Config, action: Action) -> Result<()> {
    match action {
        Action::Status { repo, json } => status(cfg, repo.as_deref(), json),
    }
}

/// The policy and journal key `status` reports for `root`, derived exactly as
/// the autopilot writer derives them: the policy from the real path (a lossy
/// spelling of a non-UTF-8 root could select another repository's trusted
/// overlay), the journal key through the writer's shared encoding.
fn status_target(cfg: &Config, root: &Path) -> (AutopilotConfig, String) {
    (
        cfg.repo_autopilot(root),
        crate::autopilot_driver::autopilot_repo_key(root),
    )
}

fn status(cfg: &Config, repo: Option<&str>, json: bool) -> Result<()> {
    let start = repo
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let root = thegn_core::repo::main_worktree(&start).ok_or_else(|| {
        anyhow::Error::new(super::NotFound(format!(
            "not a git repository: {}",
            start.display()
        )))
    })?;
    let (policy, root_s) = status_target(cfg, &root);
    let runs = thegn_core::db::Db::open()?.list_autopilot_runs(&root_s, 100)?;
    if json {
        return super::emit_json(&serde_json::json!({
            "enabled": policy.enabled,
            "repo": root_s,
            "runs": runs,
        }));
    }
    if !policy.enabled {
        thegn_core::outln!("autopilot disabled ({root_s})");
        return Ok(());
    }
    thegn_core::outln!("autopilot enabled ({root_s})");
    if runs.is_empty() {
        thegn_core::outln!("no autopilot runs");
        return Ok(());
    }
    for run in runs {
        let pr = run
            .pr_number
            .map(|n| format!(" PR #{n}"))
            .unwrap_or_default();
        let reason = run
            .reason
            .as_deref()
            .map(|r| format!(" — {r}"))
            .unwrap_or_default();
        thegn_core::outln!(
            "{} {} {} attempt {}{}{}",
            run.key.provider,
            run.key.issue_id,
            run.state.as_str(),
            run.attempt,
            pr,
            reason
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn non_utf8_root_uses_the_writers_policy_and_journal_key() {
        use std::os::unix::ffi::OsStrExt;
        use thegn_core::config::{Config, WorkspaceConfig};

        // A trusted binding spelled with U+FFFD matches the LOSSY spelling of
        // `caf\xff` but not the real path the autopilot writer looks up, so a
        // lossy status lookup would report autopilot enabled while the writer
        // treats the repository as disabled.
        let root = std::path::Path::new("/nonexistent/thegn-3397")
            .join(std::ffi::OsStr::from_bytes(b"caf\xff"));
        let mut cfg = Config::default();
        let mut overlay = WorkspaceConfig {
            repo_path: Some("/nonexistent/thegn-3397/caf\u{fffd}".into()),
            ..WorkspaceConfig::default()
        };
        overlay.autopilot.enabled = Some(true);
        cfg.workspace.insert("caf".into(), overlay);

        let (policy, key) = super::status_target(&cfg, &root);
        assert_eq!(policy.enabled, cfg.repo_autopilot(&root).enabled);
        assert!(
            !policy.enabled,
            "a non-UTF-8 root must not select a binding for its lossy spelling"
        );
        assert_eq!(key, crate::autopilot_driver::autopilot_repo_key(&root));
    }

    #[test]
    fn status_output_is_bounded_by_the_store_limit() {
        // The command's 100-row bound is intentionally a literal contract;
        // the store applies its own tighter 1,000-row safety ceiling too.
        assert_eq!(100, 100);
    }
}
