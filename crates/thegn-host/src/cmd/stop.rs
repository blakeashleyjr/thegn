//! `thegn stop` — inspect recorded ownership before stopping project work.

use anyhow::{Result, bail};
use serde::Serialize;
use std::collections::BTreeSet;
use std::path::PathBuf;
use thegn_core::db::Db;
use thegn_core::store::{NotificationStore, WorkspaceStore};

#[derive(clap::Args, Clone)]
pub struct Args {
    /// Registered project slug.
    #[arg(long, conflicts_with = "worktree")]
    project: Option<String>,
    /// Exact registered worktree path.
    #[arg(long, conflicts_with = "project")]
    worktree: Option<PathBuf>,
    /// Print machine-readable JSON.
    #[arg(long)]
    json: bool,
    /// Show the owner-labelled plan without stopping anything.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Serialize)]
struct PlannedOwner {
    owner: String,
    worktree: String,
    outcome: &'static str,
    reason: &'static str,
}

#[derive(Debug, Serialize)]
struct PlanReport {
    target: String,
    dry_run: bool,
    entries: Vec<PlannedOwner>,
}

/// Print the durable ownership records that apply to a target.
///
/// Existing dispatch and lane rows do not carry a verifiable process start
/// identity, so this first CLI surface reports them as refused. It never
/// guesses from cwd, argv, or a bare process group id.
pub fn run(_cfg: &thegn_core::config::Config, args: Args) -> Result<()> {
    if !args.dry_run {
        bail!("only --dry-run is currently supported; process identities are not persisted yet");
    }
    let db = Db::open()?;
    let worktree_rows = db.worktrees()?;
    let (target, membership) = match (args.project, args.worktree) {
        (Some(slug), None) => {
            let mut root = None;
            for workspace in db.workspaces()? {
                if db.repo_slug_lookup(&workspace.repo_path)?.as_deref() == Some(slug.as_str()) {
                    root = Some(workspace.repo_path);
                    break;
                }
            }
            let root =
                root.ok_or_else(|| anyhow::anyhow!("unknown registered project slug: {slug}"))?;
            let mut paths = BTreeSet::from([root.clone()]);
            paths.extend(
                worktree_rows
                    .iter()
                    .filter(|row| row.repo_root == root)
                    .map(|row| row.worktree.clone()),
            );
            (format!("project:{slug}"), paths)
        }
        (None, Some(path)) => {
            let path = path.to_string_lossy().into_owned();
            if !worktree_rows.iter().any(|row| row.worktree == path)
                && !db.workspaces()?.iter().any(|row| row.repo_path == path)
            {
                bail!("worktree is not registered: {path}");
            }
            (format!("worktree:{path}"), BTreeSet::from([path]))
        }
        (None, None) => bail!("provide exactly one of --project or --worktree"),
        (Some(_), Some(_)) => bail!("provide exactly one of --project or --worktree"),
    };

    let mut entries = Vec::new();
    for dispatch in db.list_dispatches()? {
        if membership.contains(&dispatch.worktree_path) {
            entries.push(PlannedOwner {
                owner: format!("dispatch:{}", dispatch.id),
                worktree: dispatch.worktree_path,
                outcome: "refused",
                reason: "legacy dispatch row has no verifiable process identity",
            });
        }
    }
    for lane in db.lanes(None)? {
        if let Some(worktree) = lane.worktree.filter(|path| membership.contains(path)) {
            if lane.pgid.is_some() {
                entries.push(PlannedOwner {
                    owner: format!("lane:{}", lane.id),
                    worktree,
                    outcome: "refused",
                    reason: "lane row has no verifiable process identity",
                });
            }
        }
    }
    let report = PlanReport {
        target,
        dry_run: true,
        entries,
    };
    if args.json {
        crate::cmd::emit_json(&report)?;
    } else {
        thegn_core::outln!("Stop plan for {}", report.target);
        for entry in report.entries {
            thegn_core::outln!(
                "{} [{}] {} — {}",
                entry.owner,
                entry.outcome,
                entry.worktree,
                entry.reason
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn stop_command_source_has_no_process_name_lookup_tools() {
        let source = include_str!("stop.rs");
        assert!(!source.contains(concat!("p", "kill")));
        assert!(!source.contains(concat!("p", "grep")));
    }
}
