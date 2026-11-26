//! Read projection for `pr_queue.list`, using the same persisted queue rows
//! that hydrate `panel.pr_queue` in the TUI.

use std::path::Path;

use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::store::{CacheStore, WorktreeAuxStore};
use thegn_svc::control::{
    ControlError, ControlResult, PrQueueChecks, PrQueueListReply, PrQueueListRow,
};

use super::service::DaemonService;

const MAX_ROWS: usize = 500;

impl DaemonService {
    pub(crate) async fn native_pr_queue_list(&self, repo: &str) -> ControlResult<PrQueueListReply> {
        if repo.trim().is_empty() || !Path::new(repo).is_absolute() {
            return Err(ControlError::InvalidArgument(
                "pr_queue.list requires an absolute repo path".into(),
            ));
        }
        let repo = repo.to_owned();
        let config = self.config.clone();
        self.with_db(move |db| project_queue(db, &config, &repo))
            .await
    }
}

fn project_queue(db: &Db, config: &Config, repo: &str) -> anyhow::Result<PrQueueListReply> {
    if !config.repo_pr_queue(Path::new(repo)).enabled {
        return Ok(PrQueueListReply {
            configured: false,
            rows: Vec::new(),
            truncated: false,
        });
    }

    // `hydrate_panel` uses this exact reader and repository filter. Keep the
    // order returned by the store: it is the oldest-first order shown by TUI.
    let rows: Vec<_> = db
        .list_pr_queue()?
        .into_iter()
        .filter(|row| row.repo_root == repo)
        .collect();
    let cache: std::collections::HashMap<_, _> = db
        .list_pr_cache()?
        .into_iter()
        .map(|(worktree, json, _fetched_at)| (worktree, json))
        .collect();
    let truncated = rows.len() > MAX_ROWS;
    let projected = rows
        .into_iter()
        .take(MAX_ROWS)
        .enumerate()
        .map(|(index, row)| {
            let cached = row
                .worktree
                .as_ref()
                .and_then(|worktree| cache.get(worktree))
                .and_then(|json| {
                    serde_json::from_str::<thegn_core::forge::model::PrStatus>(json).ok()
                })
                .filter(|status| status.number == row.number);
            let (title, author, checks) = match cached {
                Some(mut status) => {
                    status.recompute_checks();
                    (
                        status.title,
                        status.author.map(|author| author.login),
                        Some(PrQueueChecks {
                            passed: status.checks.passed,
                            failed: status.checks.failed,
                            pending: status.checks.pending,
                            total: status.checks.total,
                        }),
                    )
                }
                None => (String::new(), None, None),
            };
            PrQueueListRow {
                key: row.key,
                repo_root: row.repo_root,
                number: row.number,
                worktree: row.worktree,
                title,
                branch: row.branch,
                author,
                state: row.status,
                position: u32::try_from(index + 1).unwrap_or(u32::MAX),
                checks,
                waiting_reason: row.detail.or(row.blocker),
                queued_at: row.queued_at,
                updated_at: row.updated_at,
            }
        })
        .collect();
    Ok(PrQueueListReply {
        configured: true,
        rows: projected,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeded_store_projection_matches_tui_order_and_uses_cached_forge_facts() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("queue.db")).unwrap();
        db.enqueue_pr("/repo", 42, Some("/repo/wt"), "feature", "main", "github")
            .unwrap();
        db.put_pr_cache(
            "/repo/wt",
            "feature",
            r#"{"number":42,"title":"queue title","state":"OPEN","url":"https://forge/pr/42","author":{"login":"ada"},"statusCheckRollup":[{"name":"build","status":"COMPLETED","conclusion":"SUCCESS"},{"name":"test","status":"IN_PROGRESS"}]}"#,
        )
        .unwrap();
        let config = Config {
            pr_queue: thegn_core::config::PrQueueConfig {
                enabled: true,
                ..Default::default()
            },
            ..Default::default()
        };

        let reply = project_queue(&db, &config, "/repo").unwrap();
        assert!(reply.configured);
        assert!(!reply.truncated);
        assert_eq!(reply.rows.len(), 1);
        let row = &reply.rows[0];
        assert_eq!(row.number, 42);
        assert_eq!(row.title, "queue title");
        assert_eq!(row.branch, "feature");
        assert_eq!(row.author.as_deref(), Some("ada"));
        assert_eq!(row.state, "watching");
        assert_eq!(row.position, 1);
        assert_eq!(row.checks.as_ref().unwrap().total, 2);
        assert!(row.queued_at > 0);
        assert_eq!(row.updated_at, row.queued_at);
    }

    #[test]
    fn disabled_queue_is_explicitly_unconfigured_and_empty() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("queue.db")).unwrap();
        db.enqueue_pr("/repo", 42, None, "feature", "main", "github")
            .unwrap();
        let reply = project_queue(&db, &Config::default(), "/repo").unwrap();
        assert!(!reply.configured);
        assert!(reply.rows.is_empty());
        assert!(!reply.truncated);
    }
}
