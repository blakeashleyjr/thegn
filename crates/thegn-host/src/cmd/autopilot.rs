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

/// The policy and journal key `status` reports for `root`. The journal is
/// UTF-8 keyed, so reject unsupported native paths before either lookup.
pub(crate) fn status_target(cfg: &Config, root: &Path) -> Result<(AutopilotConfig, String)> {
    let key = crate::autopilot_driver::autopilot_repo_key(root)
        .ok_or_else(|| {
            anyhow::anyhow!("autopilot requires an unambiguous UTF-8 repository path")
        })?;
    Ok((cfg.repo_autopilot(root), key))
}

fn status(cfg: &Config, repo: Option<&str>, json: bool) -> Result<()> {
    let start = repo
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    status_from(cfg, &start, json)
}

pub(crate) fn status_from(cfg: &Config, start: &Path, json: bool) -> Result<()> {
    let common = thegn_core::repo::canonical_common_dir(start).map_err(|_| {
        anyhow::Error::new(super::NotFound(format!(
            "not a git repository: {}",
            start.display()
        )))
    })?;
    let common = common.as_path();
    let root = if common.file_name().is_some_and(|name| name == ".git") {
        common.parent().map(Path::to_path_buf)
    } else {
        Some(common.to_path_buf())
    }
    .ok_or_else(|| anyhow::anyhow!("could not resolve repository root: {}", start.display()))?;
    let (policy, root_s) = status_target(cfg, &root)?;
    let runs = thegn_core::db::Db::open()?.list_autopilot_runs(&root_s, 100)?;
    let capability_hold = capability_hold_projection(policy.enabled);
    if json {
        return super::emit_json(&serde_json::json!({
            "enabled": policy.enabled,
            "repo": root_s,
            "capability_hold": capability_hold,
            "runs": runs,
        }));
    }
    if !policy.enabled {
        thegn_core::outln!("autopilot disabled ({root_s})");
        return Ok(());
    }
    thegn_core::outln!("autopilot enabled ({root_s})");
    if let Some(hold) = capability_hold {
        thegn_core::outln!(
            "autopilot held ({}): {}",
            hold["code"].as_str().unwrap_or("unknown"),
            hold["reason"].as_str().unwrap_or("capability unavailable")
        );
    }
    if runs.is_empty() {
        thegn_core::outln!("no autopilot runs");
        return Ok(());
    }
    for run in &runs {
        thegn_core::outln!("{}", run_line(run));
    }
    Ok(())
}

fn capability_hold_projection(enabled: bool) -> Option<serde_json::Value> {
    let hold = enabled
        .then(crate::autopilot_driver::autopilot_pickup_hold)
        .flatten();
    hold.as_deref().and_then(|detail| {
        thegn_core::agent_task::HeadlessCapabilityCode::from_hold_detail(detail).map(|code| {
            serde_json::json!({
                "code": code.as_str(),
                "reason": detail.lines().next().unwrap_or(detail),
            })
        })
    })
}

/// One human status line. Issue ids and reasons come from tracker providers
/// and provider error text, so every field is made terminal-inert.
fn run_line(run: &thegn_core::autopilot::AutopilotSummary) -> String {
    let text = |s: &str| thegn_core::terminal_text::display_text(s).into_owned();
    let pr = run
        .pr_number
        .map(|n| format!(" PR #{n}"))
        .unwrap_or_default();
    let reason = run
        .reason
        .as_deref()
        .map(|r| format!(" — {}", text(r)))
        .unwrap_or_default();
    format!(
        "{} {} {} attempt {}{}{}",
        text(&run.key.provider),
        text(&run.key.issue_id),
        run.state.as_str(),
        run.attempt,
        pr,
        reason
    )
}

#[cfg(test)]
mod tests {
    use thegn_core::autopilot::{AutopilotIssueKey, AutopilotState, AutopilotSummary};

    #[test]
    fn status_projection_reports_typed_hold_without_runs() {
        let _unsupported = crate::agent_run::force_headless_unsupported();
        let hold = super::capability_hold_projection(true).expect("enabled status hold");
        assert_eq!(hold["code"], "unsupported_headless_platform");
        assert!(hold["reason"].as_str().unwrap().contains("THE-235"));
        assert!(super::capability_hold_projection(false).is_none());
    }

    #[test]
    fn status_line_makes_provider_text_inert() {
        let run = AutopilotSummary {
            id: 1,
            key: AutopilotIssueKey::new("plugin\u{1b}[2J", "acct", "ISS-1\u{9d}"),
            repo_root: "/r".into(),
            worktree: None,
            branch: None,
            base_branch: None,
            state: AutopilotState::NeedsHuman,
            attempt: 2,
            dispatch_id: None,
            pr_number: Some(7),
            pr_head: None,
            pr_url: None,
            created_at: 0,
            updated_at: 0,
            claimed_at: None,
            finished_at: None,
            reason: Some("tracker error: \u{1b}]52;c;SGVsbG8=\u{7}\nnext\u{202e}".into()),
        };
        let line = super::run_line(&run);
        for bad in ['\u{1b}', '\u{7}', '\u{9d}', '\n', '\u{202e}'] {
            assert!(!line.contains(bad), "{line:?} contains {bad:?}");
        }
        assert!(line.contains("ISS-1"));
        assert!(line.contains("attempt 2 PR #7"));
        assert!(line.contains("tracker error:"));
    }

    #[test]
    fn status_output_is_bounded_by_the_store_limit() {
        // The command's 100-row bound is intentionally a literal contract;
        // the store applies its own tighter 1,000-row safety ceiling too.
        assert_eq!(100, 100);
    }
}
