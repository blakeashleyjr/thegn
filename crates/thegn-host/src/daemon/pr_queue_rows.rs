//! `pr_queue.list` (a read projection of the same persisted queue rows that
//! hydrate `panel.pr_queue` in the TUI), `pr_queue.add` and `pr_queue.refresh`.
//!
//! The two writes reuse the TUI's own functions: `add` is
//! [`crate::handlers::pr_queue::queue_pr`] and `refresh` is the daemon producer's
//! headless pass ([`crate::daemon::producers::queues::run_pass`]). Neither runs
//! on the request task: the forge, git and the database are reached from
//! `spawn_blocking`, and a refresh answers as soon as its pass is started.

use std::path::{Path, PathBuf};

use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::store::{CacheStore, WorktreeAuxStore};
use thegn_svc::control::{
    ControlError, ControlResult, PrQueueAddReply, PrQueueAddReq, PrQueueChecks, PrQueueListReply,
    PrQueueListRow, PrQueueRefreshReply, PrQueueRefreshReq,
};

use super::producers::queues::{Begin, MANUAL_REFRESH_FLOOR, PassGuard, run_pass};
use crate::handlers::pr_queue::{QueuePrError, queue_pr};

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

impl DaemonService {
    /// `pr_queue.add`: queue a pull request for a registered worktree. The
    /// worktree must be one thegn registered, and the effective policy for its
    /// repository must enable the queue (the CLI's rule). The path is stored
    /// canonical, as the CLI stores it.
    pub(crate) async fn native_pr_queue_add(
        &self,
        req: PrQueueAddReq,
    ) -> ControlResult<PrQueueAddReply> {
        super::native_rows::require_absolute(&req.worktree, "pr_queue.add")?;
        self.confine_worktree(&req.worktree).await?;
        let config = self.config.clone();
        let worktree = PathBuf::from(&req.worktree);
        let pr = req.pr;
        tokio::task::spawn_blocking(move || {
            let worktree = std::fs::canonicalize(&worktree).unwrap_or(worktree);
            let (_root, own_prs_only) = gate_queue(&config, &worktree)?;
            queue_pr(&worktree, pr, own_prs_only)
                .map(|queued| PrQueueAddReply {
                    repo_root: queued.repo_root,
                    number: queued.number,
                    branch: queued.head,
                    base_branch: queued.base,
                })
                .map_err(queue_error)
        })
        .await
        .map_err(|e| ControlError::Internal(anyhow::anyhow!("pr_queue.add: task join: {e}")))?
    }

    /// `pr_queue.refresh`: start one headless pass over the repository's queue
    /// and answer. It honours every gate the daemon's own producer tick does
    /// (see [`refresh_gate`]) and is rate-floored per repository, so a remote
    /// caller can neither override a pause, nor drive rows a terminal UI is
    /// driving, nor hammer the forge. The pass is the producer's own
    /// ([`run_pass`]); one runs per repository at a time.
    pub(crate) async fn native_pr_queue_refresh(
        &self,
        req: PrQueueRefreshReq,
    ) -> ControlResult<PrQueueRefreshReply> {
        super::native_rows::require_absolute(&req.repo, "pr_queue.refresh")?;
        self.confine_repo(&req.repo).await?;
        let config = self.config.clone();
        let any_path = PathBuf::from(&req.repo);
        let started = tokio::task::spawn_blocking(move || prepare_refresh(&config, &any_path))
            .await
            .map_err(|e| {
                ControlError::Internal(anyhow::anyhow!("pr_queue.refresh: task join: {e}"))
            })??;
        match started {
            Prepared::Disabled => Ok(refresh_reply(false, false, false, false, None)),
            Prepared::DrivenByUi => Ok(refresh_reply(true, false, false, true, None)),
            Prepared::Running => Ok(refresh_reply(true, false, true, false, None)),
            Prepared::Cooling(left) => Ok(refresh_reply(
                true,
                false,
                false,
                false,
                Some(u64::try_from(left.as_millis()).unwrap_or(u64::MAX)),
            )),
            Prepared::Ready { pass, root } => {
                let config = self.config.clone();
                // On the blocking pool: the guard is released when the pass
                // ends, whichever way it ends, and a graceful shutdown waits
                // for it (`queues::wait_for_passes_idle`) before it releases
                // the producer lease that licenses it.
                drop(tokio::task::spawn_blocking(move || {
                    let _pass = pass;
                    detached_pass(&config, &root);
                }));
                Ok(refresh_reply(true, true, false, false, None))
            }
        }
    }

    /// A repository the daemon knows: a registered worktree (the main checkout
    /// is one) or a registered workspace root.
    async fn confine_repo(&self, repo: &str) -> ControlResult<()> {
        if self.confine_worktree(repo).await.is_ok() {
            return Ok(());
        }
        let requested = repo.to_owned();
        let known = self
            .with_db(move |db| {
                use thegn_core::store::WorkspaceStore;
                let canon = |path: &str| {
                    std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path))
                };
                let want = canon(&requested);
                Ok(db
                    .workspaces()?
                    .iter()
                    .any(|row| row.repo_path == requested || canon(&row.repo_path) == want))
            })
            .await?;
        if known {
            Ok(())
        } else {
            Err(ControlError::NotFound(format!(
                "repository not registered with thegn: {repo}"
            )))
        }
    }
}

fn refresh_reply(
    configured: bool,
    started: bool,
    already_running: bool,
    driven_by_ui: bool,
    retry_after_ms: Option<u64>,
) -> PrQueueRefreshReply {
    PrQueueRefreshReply {
        configured,
        started,
        already_running,
        driven_by_ui,
        retry_after_ms,
    }
}

/// What a refresh request found, before any pass starts.
enum Prepared {
    /// The effective policy turns the queue off for this repository.
    Disabled,
    /// This daemon does not own the PR queue producer: a terminal UI (or no
    /// one) drives the queue, and a second driver would duplicate merge
    /// requests and inbox rows.
    DrivenByUi,
    /// A pass for this repository is already running.
    Running,
    /// A pass ended too recently; wait this long.
    Cooling(std::time::Duration),
    /// A pass may start: the claim on the repository and its main checkout.
    Ready { pass: PassGuard, root: PathBuf },
}

/// Why a refresh did not go on, in the order the daemon's own producer tick
/// asks (`producers::queues::tick_pr_queue`).
#[derive(Debug, PartialEq, Eq)]
enum Gate {
    /// The queue is off, globally or for this repository.
    Disabled,
    /// Automation is paused (fail-closed): a remote request never overrides it.
    Paused,
    /// This daemon does not hold the PR queue producer lease.
    DrivenByUi,
    /// Every gate the tick honours is open.
    Proceed,
}

/// The tick's gates, in the tick's order: the global `[pr_queue] enabled` (and
/// the repository's own policy), then the automation pause, then the producer
/// lease. `paused` and `owns_lease` read the database, so each runs only when
/// the gates before it are open. Pure given its inputs.
fn refresh_gate(
    global_enabled: bool,
    repo_enabled: bool,
    paused: impl FnOnce() -> bool,
    owns_lease: impl FnOnce() -> bool,
) -> Gate {
    if !global_enabled || !repo_enabled {
        return Gate::Disabled;
    }
    if paused() {
        return Gate::Paused;
    }
    if !owns_lease() {
        return Gate::DrivenByUi;
    }
    Gate::Proceed
}

/// What a remote caller is told when automation is paused. Not retryable: the
/// operator resumes automation, not the caller.
const PAUSED_MESSAGE: &str = "automation is paused: a remote request does not override the pause; resume automation, then refresh the PR queue";

/// The queue policy gate for `add`: the repository's effective `[pr_queue]`
/// must enable the queue, and its trusted overlay must not be refused. Returns
/// the main checkout and the repository's `own_prs_only`. **Blocking** (git
/// resolves the main checkout).
fn gate_queue(config: &Config, any_path: &Path) -> ControlResult<(PathBuf, bool)> {
    let root = crate::integrate::main_checkout(any_path)
        .ok_or_else(|| ControlError::FailedPrecondition("not inside a git repository".into()))?;
    if let Some(refusal) = config.workspace_overlay_refusal(&root) {
        return Err(ControlError::FailedPrecondition(format!(
            "{}: {refusal}",
            root.display()
        )));
    }
    let policy = config.repo_pr_queue(&root);
    if !policy.enabled {
        return Err(ControlError::FailedPrecondition(
            "the PR queue is off for this repository — set [pr_queue] enabled = true (or \
             [workspace.<slug>.pr_queue] enabled = true for just this repo)"
                .into(),
        ));
    }
    Ok((root, policy.own_prs_only))
}

fn prepare_refresh(config: &Config, any_path: &Path) -> ControlResult<Prepared> {
    let root = crate::integrate::main_checkout(any_path)
        .ok_or_else(|| ControlError::FailedPrecondition("not inside a git repository".into()))?;
    if let Some(refusal) = config.workspace_overlay_refusal(&root) {
        return Err(ControlError::FailedPrecondition(format!(
            "{}: {refusal}",
            root.display()
        )));
    }
    let gate = refresh_gate(
        config.pr_queue.enabled,
        config.repo_pr_queue(&root).enabled,
        super::producers::queues::automation_paused,
        || crate::producer_yield::daemon_owns(thegn_core::producer_lease::ProducerKind::PrQueue),
    );
    match gate {
        Gate::Disabled => Ok(Prepared::Disabled),
        Gate::Paused => Err(ControlError::FailedPrecondition(PAUSED_MESSAGE.into())),
        Gate::DrivenByUi => Ok(Prepared::DrivenByUi),
        Gate::Proceed => Ok(match PassGuard::begin_manual(&root, MANUAL_REFRESH_FLOOR) {
            Begin::Started(pass) => Prepared::Ready { pass, root },
            Begin::Running => Prepared::Running,
            Begin::Cooling(left) => Prepared::Cooling(left),
        }),
    }
}

/// The pass itself, on its own database handle: the same rows-to-worktree map
/// the producer builds, then [`run_pass`].
fn detached_pass(config: &Config, root: &Path) {
    let db = match Db::open() {
        Ok(db) => db,
        Err(error) => {
            tracing::warn!(target: "thegn::prq", %error, "pr_queue.refresh: db unavailable");
            return;
        }
    };
    let rows = match db.list_pr_queue() {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(target: "thegn::prq", %error, "pr_queue.refresh: could not list rows");
            return;
        }
    };
    let worktrees: std::collections::HashMap<&str, &str> = rows
        .iter()
        .map(|r| (r.key.as_str(), r.worktree.as_deref().unwrap_or_default()))
        .collect();
    run_pass(config, root, &db, &worktrees);
}

/// A [`QueuePrError`] as the control error a caller can act on. What a retry
/// could change decides the class: a missing pull request is `not_found`; a
/// forge that is rate limiting is answered `429 rate_limited`; a forge that
/// could not answer is `unavailable`; a forge that is not set up, and what the
/// forge answered but cannot be queued as asked, are `failed_precondition`
/// (asking again changes nothing until someone fixes it).
fn queue_error(error: QueuePrError) -> ControlError {
    let message = error.message();
    match error {
        QueuePrError::NotARepo | QueuePrError::NotReady(_) | QueuePrError::Refused(_) => {
            ControlError::FailedPrecondition(message)
        }
        QueuePrError::NoPr(_) => ControlError::NotFound(message),
        QueuePrError::RateLimited(_) => {
            ControlError::Unavailable(thegn_svc::control::FORGE_BUSY_MESSAGE.into())
        }
        QueuePrError::Forge(_) => ControlError::Unavailable(message),
        QueuePrError::Db(_) => ControlError::Internal(anyhow::anyhow!(message)),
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

#[cfg(test)]
mod gate_tests {
    use super::*;

    fn boom() -> bool {
        panic!("a later gate must not be read once an earlier one refuses")
    }

    #[test]
    fn a_disabled_queue_reads_no_database() {
        assert_eq!(refresh_gate(false, true, boom, boom), Gate::Disabled);
        assert_eq!(refresh_gate(true, false, boom, boom), Gate::Disabled);
    }

    #[test]
    fn a_pause_refuses_before_the_lease_is_read_and_is_never_overridden() {
        assert_eq!(refresh_gate(true, true, || true, boom), Gate::Paused);
        // Even a daemon that owns the producer refuses while paused.
        assert_eq!(refresh_gate(true, true, || true, || true), Gate::Paused);
    }

    #[test]
    fn without_the_producer_lease_the_queue_is_left_to_the_ui() {
        assert_eq!(
            refresh_gate(true, true, || false, || false),
            Gate::DrivenByUi
        );
    }

    #[test]
    fn every_gate_open_proceeds() {
        assert_eq!(refresh_gate(true, true, || false, || true), Gate::Proceed);
    }

    #[test]
    fn the_pause_error_is_a_precondition_with_no_retry_hint() {
        let error = ControlError::FailedPrecondition(PAUSED_MESSAGE.into());
        assert_eq!(
            error.code(),
            thegn_svc::control::ControlErrorCode::FailedPrecondition
        );
        assert!(PAUSED_MESSAGE.contains("does not override the pause"));
    }

    #[test]
    fn queue_errors_map_to_the_code_a_retry_could_change() {
        use thegn_svc::control::ControlErrorCode as C;
        let code = |e: QueuePrError| queue_error(e).code();
        assert_eq!(
            code(QueuePrError::NotReady("gh missing".into())),
            C::FailedPrecondition
        );
        assert_eq!(
            code(QueuePrError::Refused("x".into())),
            C::FailedPrecondition
        );
        assert_eq!(code(QueuePrError::NotARepo), C::FailedPrecondition);
        assert_eq!(code(QueuePrError::NoPr("none".into())), C::NotFound);
        assert_eq!(code(QueuePrError::Forge("down".into())), C::Unavailable);
        assert_eq!(code(QueuePrError::Db("db".into())), C::Internal);
        // A rate-limited forge is the busy text the HTTP boundary answers 429.
        let limited = queue_error(QueuePrError::RateLimited("slow down".into())).to_string();
        assert!(
            limited.contains(thegn_svc::control::FORGE_BUSY_MESSAGE),
            "{limited}"
        );
    }
}
