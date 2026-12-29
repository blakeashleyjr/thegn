//! Catalog action adapter for automation plans.

use std::sync::Arc;

use anyhow::{Context, Result};
use thegn_core::automation::{AutomationEvent, AutomationOrigin, PlannedAction};
use thegn_core::config::Config;
use thegn_svc::control::client::{ControlAddr, ControlClient};
use thegn_svc::control::{
    AgentLaunch, AutomationOrigin as WireOrigin, OpenSpec, PushedNote, ToolRunRequest,
};

#[derive(Debug)]
pub struct ActionTimedOut(pub String);

impl std::fmt::Display for ActionTimedOut {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ActionTimedOut {}

pub async fn execute(
    cfg: Arc<Config>,
    event: AutomationEvent,
    action: PlannedAction,
    run_id: i64,
    timeout_secs: u64,
) -> Result<()> {
    // The runtime's outer timeout starts with this call, so every inner
    // deadline is measured from here, not from when its own step begins.
    let started = std::time::Instant::now();
    anyhow::ensure!(
        action_known(&action.cap),
        "automation action {} is absent from the capability catalog",
        action.cap
    );
    // Re-check the budget immediately before a budgeted spawn, counting the
    // run's own `started` row out (`admit_planned`): a refusal or an
    // unreadable usage fails the run instead of spawning past the limit.
    if let Some(kind) = crate::automation_runtime::budget_kind(&action.cap, action.autonomy) {
        let budget_cfg = Arc::clone(&cfg);
        tokio::task::spawn_blocking(move || -> Result<()> {
            let db = thegn_core::db::Db::open()?;
            crate::automation_budget::admit_planned(&db, &budget_cfg, kind)
                .map_err(|refusal| anyhow::anyhow!("{refusal}"))
        })
        .await
        .context("budget re-check task")??;
    }
    let origin = AutomationOrigin {
        root_event_id: event
            .origin
            .as_ref()
            .map_or_else(|| event.id.clone(), |origin| origin.root_event_id.clone()),
        rule_id: action.rule_id.clone(),
        run_id: run_id.to_string(),
    };
    let wire_origin = WireOrigin {
        root_event_id: origin.root_event_id.clone(),
        rule_id: origin.rule_id.clone(),
        run_id: origin.run_id.clone(),
    };
    match action.cap.as_str() {
        "sessions.open" => {
            let agent = required(&action, "agent")?;
            let prompt = action.params.get("prompt").cloned().unwrap_or_default();
            anyhow::ensure!(
                cfg.agent_command(&agent).is_some(),
                "configured agent {agent:?} not found"
            );
            client()
                .await?
                .open(&OpenSpec {
                    rows: 24,
                    cols: 80,
                    worktree: event.worktree.clone(),
                    agent: Some(AgentLaunch {
                        agent,
                        backend: None,
                        prompt: prompt.clone(),
                        headless: Some(!prompt.is_empty()),
                        bind_worktree: false,
                        resume: None,
                        continue_last: false,
                        stage: None,
                        permissions: Vec::new(),
                        widen_permissions: false,
                        fork: false,
                        native_session_id: None,
                    }),
                    automation_origin: Some(wire_origin),
                    ..Default::default()
                })
                .await?;
            Ok(())
        }
        "merge.add" => {
            let worktree = event
                .worktree
                .as_deref()
                .context("merge.add requires event.worktree")?;
            let origin_json = serde_json::to_string(&origin)?;
            let worktree = worktree.to_string();
            // Keep the request and ancestry handoff alive if the runtime's
            // outer timeout stops waiting for a late daemon reply.
            let task = tokio::spawn(async move {
                let dispatch_worktree = worktree.clone();
                with_merge_origin(worktree, origin_json, async move {
                    merge_add_and_reconcile(&dispatch_worktree).await
                })
                .await
            });
            task.await.context("merge.add task")?
        }
        "notify.push" => {
            let body = required(&action, "body")?;
            let title = action
                .params
                .get("title")
                .cloned()
                .unwrap_or_else(|| "Automation".into());
            let urgency = action.params.get("urgency").cloned();
            client()
                .await?
                .notify_push(&PushedNote {
                    title,
                    body,
                    urgency,
                    source: Some(format!("automation:{}", action.rule_id)),
                    kind: None,
                    worktree: None,
                    automation_origin: Some(wire_origin),
                })
                .await?;
            Ok(())
        }
        "tools.run" => {
            let name = required(&action, "name")?;
            anyhow::ensure!(
                cfg.tool_command(&name).is_some(),
                "configured tool {name:?} not found"
            );
            let client = client().await?;
            let request = ToolRunRequest {
                name,
                worktree: event.worktree.clone(),
                automation_origin: Some(wire_origin),
            };
            let task = tokio::spawn(async move {
                supervise_tools_run(
                    client,
                    request,
                    timeout_secs,
                    remaining(started, timeout_secs, std::time::Instant::now()),
                )
                .await
            });
            let outcome = task.await.context("tools.run supervisor task")??;
            anyhow::ensure!(
                outcome.get("matched").and_then(serde_json::Value::as_bool) == Some(true),
                "configured tool did not reach an exit outcome"
            );
            anyhow::ensure!(
                outcome.get("exit_code").and_then(serde_json::Value::as_i64) == Some(0),
                "configured tool exited unsuccessfully"
            );
            Ok(())
        }
        "merge.drain" => {
            let worktree = event
                .worktree
                .as_deref()
                .context("merge.drain requires event.worktree")?;
            client()
                .await?
                .call_raw(
                    "POST",
                    "/v1/merge/drain",
                    Some(serde_json::json!({ "worktree": worktree })),
                )
                .await?;
            Ok(())
        }
        "pipeline.start" => {
            crate::automation_pipeline::start(cfg, &event, &action, wire_origin).await
        }
        "lead.wake" => crate::lead::wake::run(cfg, &event, &action, timeout_secs).await,
        "autopilot.run" => {
            anyhow::ensure!(
                !thegn_core::lead_confine::is_lead_rule_id(&action.rule_id),
                "{}",
                thegn_core::automation_autonomy::AUTOPILOT_RUN_REFUSAL
            );
            // Blocking work (tracker reads, git, the claim): off the runtime.
            let run_cfg = Arc::clone(&cfg);
            let run_event = event.clone();
            let summary = tokio::task::spawn_blocking(move || {
                crate::autopilot_driver::run_from_rule(&run_cfg, &run_event)
            })
            .await
            .context("autopilot.run task")??;
            tracing::info!(target: "thegn::automation", rule = %action.rule_id, %summary, "autopilot.run finished");
            Ok(())
        }
        other => anyhow::bail!("unsupported automation action {other}"),
    }
}

/// A catalog capability, or one of the rule-only actions
/// (`automation::RULE_ONLY_ACTIONS`) that no other surface can reach.
fn action_known(cap: &str) -> bool {
    thegn_core::capability::lookup(cap).is_some()
        || thegn_core::automation::RULE_ONLY_ACTIONS.contains(&cap)
}

/// How `wait_or_kill` ended without a result.
#[derive(Debug)]
enum WaitEnd {
    TimedOut,
    Failed(anyhow::Error),
    CleanupFailed {
        end: Box<WaitEnd>,
        error: anyhow::Error,
    },
}

async fn supervise_tools_run(
    client: ControlClient,
    request: ToolRunRequest,
    timeout_secs: u64,
    limit: std::time::Duration,
) -> Result<serde_json::Value> {
    let waiter = client.clone();
    let killer = client.clone();
    let (opened, outcome) = launch_then_wait(
        || client.tools_run(&request),
        |opened| {
            let id = opened.id.clone();
            async move {
                waiter
                    .wait(&id, serde_json::json!({"kind": "exited"}), None)
                    .await
            }
        },
        |opened| {
            let id = opened.id.clone();
            async move { killer.kill(&id).await }
        },
        limit,
    )
    .await
    .map_err(|error| error.context("launching tools.run session"))?;
    let outcome = outcome
        .map_err(|end| match end {
            WaitEnd::TimedOut => anyhow::Error::new(ActionTimedOut(format!(
                "tools.run deadline {timeout_secs}s; session cleanup completed"
            ))),
            WaitEnd::Failed(error) => {
                error.context("tools.run wait failed; session cleanup completed")
            }
            WaitEnd::CleanupFailed { end, error } => {
                anyhow::anyhow!("tools.run session cleanup failed after {end:?}: {error:#}")
            }
        })
        .map_err(|error| error.context(format!("tools.run session {}", opened.id)))?;
    Ok(outcome)
}

async fn merge_add_and_reconcile(worktree: &str) -> Result<()> {
    match client().await?.merge_add(worktree).await {
        Ok(_) => Ok(()),
        Err(error) => {
            let key = worktree.to_string();
            let accepted = tokio::task::spawn_blocking(move || -> Result<bool> {
                use thegn_core::store::WorktreeAuxStore;
                let db = thegn_core::db::Db::open()?;
                Ok(db
                    .list_merge_queue()?
                    .iter()
                    .any(|entry| entry.worktree == key))
            })
            .await
            .context("checking merge queue after a missing enqueue reply")??;
            if accepted {
                tracing::warn!(
                    target: "thegn::automation",
                    %worktree,
                    %error,
                    "merge.add reply failed but its queue entry is present; preserving ancestry"
                );
                Ok(())
            } else {
                Err(error)
            }
        }
    }
}

/// Time left before the action's own deadline, `timeout_secs` after
/// `started`. The runtime's outer timeout fires 5 s after that deadline, which
/// leaves the kill room to run before the future is dropped.
fn remaining(
    started: std::time::Instant,
    timeout_secs: u64,
    now: std::time::Instant,
) -> std::time::Duration {
    (started + std::time::Duration::from_secs(timeout_secs)).saturating_duration_since(now)
}

/// Await `wait` for at most `limit`; on a timeout or an error run `kill`
/// first, so a supervised session never outlives a failed supervision.
async fn wait_or_kill<T, W, K, KF>(
    wait: W,
    limit: std::time::Duration,
    kill: K,
) -> std::result::Result<T, WaitEnd>
where
    W: std::future::Future<Output = Result<T>>,
    K: FnOnce() -> KF,
    KF: std::future::Future<Output = Result<()>>,
{
    let end = match tokio::time::timeout(limit, wait).await {
        Ok(Ok(value)) => return Ok(value),
        Ok(Err(error)) => WaitEnd::Failed(error),
        Err(_) => WaitEnd::TimedOut,
    };
    if let Err(error) = kill().await {
        return Err(WaitEnd::CleanupFailed {
            end: Box::new(end),
            error,
        });
    }
    Err(end)
}

/// Keep a launched session ID in the supervising task before waiting. When
/// the caller drops this task's join handle, the task continues through wait
/// and cleanup, including a launch reply that arrives after the caller's
/// outer timeout.
async fn launch_then_wait<I, O, L, LF, W, WF, K, KF>(
    launch: L,
    wait: W,
    kill: K,
    limit: std::time::Duration,
) -> Result<(I, std::result::Result<O, WaitEnd>)>
where
    LF: std::future::Future<Output = Result<I>>,
    L: FnOnce() -> LF,
    W: FnOnce(&I) -> WF,
    WF: std::future::Future<Output = Result<O>>,
    K: FnOnce(&I) -> KF,
    KF: std::future::Future<Output = Result<()>>,
{
    let session = launch().await?;
    let outcome = wait_or_kill(wait(&session), limit, || kill(&session)).await;
    Ok((session, outcome))
}

const MERGE_ORIGIN_SCOPE: &str = "automation_merge_origin";

/// Persist `origin_json` as `worktree`'s merge ancestry, then run `dispatch`.
/// The stored origin is kept only when `dispatch` succeeds: an error, or the
/// future being dropped (the runtime's outer timeout), clears it, so a later
/// unrelated merge of that worktree is not mistaken for an automation
/// descendant.
async fn with_merge_origin<F>(worktree: String, origin_json: String, dispatch: F) -> Result<()>
where
    F: std::future::Future<Output = Result<()>>,
{
    let handoff = Arc::new(std::sync::Mutex::new(Handoff {
        worktree,
        origin_json,
        written: false,
        abandoned: false,
    }));
    // Armed before the write: a cancel while the blocking write is still in
    // flight must clear the origin too, once that write lands.
    let mut guard = MergeOriginGuard {
        handoff: Some(Arc::clone(&handoff)),
    };
    tokio::task::spawn_blocking(move || -> Result<()> {
        use thegn_core::store::WorkspaceStore;
        let (key, value) = {
            let h = lock(&handoff);
            (h.worktree.clone(), h.origin_json.clone())
        };
        let db = thegn_core::db::Db::open()?;
        db.set_ui_state(MERGE_ORIGIN_SCOPE, &key, &value)?;
        let abandoned = {
            let mut h = lock(&handoff);
            h.written = true;
            h.abandoned
        };
        if abandoned {
            clear_merge_origin_if(&key, &value);
        }
        Ok(())
    })
    .await??;
    dispatch.await?;
    guard.handoff = None;
    Ok(())
}

/// The shared state between a `merge.add` origin write and its guard. The
/// lock is held only for flag updates, never across I/O; whichever side
/// finishes second (write landed / guard dropped) clears the origin.
struct Handoff {
    worktree: String,
    origin_json: String,
    written: bool,
    abandoned: bool,
}

fn lock(handoff: &std::sync::Mutex<Handoff>) -> std::sync::MutexGuard<'_, Handoff> {
    handoff
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Clears a stored merge origin on drop unless disarmed. Only the value this
/// action wrote is removed, so a newer `merge.add`'s origin survives.
struct MergeOriginGuard {
    handoff: Option<Arc<std::sync::Mutex<Handoff>>>,
}

impl Drop for MergeOriginGuard {
    fn drop(&mut self) {
        let Some(handoff) = self.handoff.take() else {
            return;
        };
        let target = {
            let mut h = lock(&handoff);
            h.abandoned = true;
            h.written
                .then(|| (h.worktree.clone(), h.origin_json.clone()))
        };
        let Some((worktree, origin_json)) = target else {
            // Not written yet: the write task clears it when it lands.
            return;
        };
        let cleanup = move || clear_merge_origin_if(&worktree, &origin_json);
        // Keep the DB write off the event loop when a runtime is present.
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn_blocking(cleanup);
            }
            Err(_) => cleanup(),
        }
    }
}

fn clear_merge_origin_if(worktree: &str, origin_json: &str) {
    let result = (|| -> Result<()> {
        use thegn_core::store::WorkspaceStore;
        let db = thegn_core::db::Db::open()?;
        db.del_ui_state_if(MERGE_ORIGIN_SCOPE, worktree, origin_json)?;
        Ok(())
    })();
    if let Err(error) = result {
        tracing::warn!(
            target: "thegn::automation",
            %error,
            "failed to clear merge ancestry after an unfinished dispatch"
        );
    }
}

fn required(action: &PlannedAction, name: &str) -> Result<String> {
    action
        .params
        .get(name)
        .filter(|value| !value.trim().is_empty())
        .cloned()
        .with_context(|| format!("{}.{} is required", action.cap, name))
}

/// The client for an operator verb: the selected remote server, else the local
/// daemon. Automation actions themselves always run locally, so they keep
/// calling `client`.
pub(crate) async fn operator_client(remote: Option<&ControlAddr>) -> Result<ControlClient> {
    match remote {
        Some(addr) => Ok(ControlClient::new(addr.clone())),
        None => client().await,
    }
}

/// The client for this machine's daemon.
pub(crate) async fn client() -> Result<ControlClient> {
    let addr = tokio::task::spawn_blocking(|| -> Result<ControlAddr> {
        let db = thegn_core::db::Db::open()?;
        thegn_svc::control::client::discover(
            &db,
            &crate::daemon::scope_key(),
            thegn_core::util::now().saturating_mul(1_000),
        )
        .context("no live daemon for automation action")
    })
    .await??;
    match addr {
        ControlAddr::Unix(_) | ControlAddr::Tcp { .. } | ControlAddr::HttpOrigin { .. } => {
            Ok(ControlClient::new(addr))
        }
        #[cfg(feature = "iroh")]
        ControlAddr::Iroh { .. } => Ok(ControlClient::new(addr)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_supported_rule_action_passes_the_catalog_check() {
        for cap in thegn_core::automation::SUPPORTED_ACTION_CAPS {
            assert!(action_known(cap), "{cap}");
        }
        assert!(!action_known("shell.exec"));
    }

    #[test]
    fn tools_run_deadline_counts_from_the_start_of_execute() {
        let started = std::time::Instant::now();
        let setup_done = started + std::time::Duration::from_secs(7);
        // Slow setup eats into the wait: 10 s budget, 7 s spent, 3 s left
        // (not a fresh 10 s that would outlast the runtime's outer timeout).
        assert_eq!(
            remaining(started, 10, setup_done),
            std::time::Duration::from_secs(3)
        );
        let late = started + std::time::Duration::from_secs(12);
        assert_eq!(remaining(started, 10, late), std::time::Duration::ZERO);
    }

    #[tokio::test]
    async fn wait_or_kill_kills_on_a_wait_error_and_on_timeout() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let kills = AtomicUsize::new(0);
        let kill = || async {
            kills.fetch_add(1, Ordering::SeqCst);
            Ok(())
        };
        let failed = wait_or_kill(
            async { Err::<(), _>(anyhow::anyhow!("socket closed")) },
            std::time::Duration::from_secs(5),
            kill,
        )
        .await;
        assert!(matches!(failed, Err(WaitEnd::Failed(_))));
        assert_eq!(kills.load(Ordering::SeqCst), 1);

        let timed_out = wait_or_kill(
            std::future::pending::<Result<()>>(),
            std::time::Duration::ZERO,
            kill,
        )
        .await;
        assert!(matches!(timed_out, Err(WaitEnd::TimedOut)));
        assert_eq!(kills.load(Ordering::SeqCst), 2);

        let failed_cleanup = wait_or_kill(
            std::future::pending::<Result<()>>(),
            std::time::Duration::ZERO,
            || async { Err(anyhow::anyhow!("kill transport failed")) },
        )
        .await;
        assert!(matches!(
            failed_cleanup,
            Err(WaitEnd::CleanupFailed { error, .. }) if error.to_string().contains("kill transport failed")
        ));

        let ok = wait_or_kill(async { Ok(7) }, std::time::Duration::from_secs(5), kill).await;
        assert_eq!(ok.unwrap(), 7);
        assert_eq!(kills.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn delayed_launch_reply_stays_owned_after_outer_waiter_times_out() {
        use tokio::sync::oneshot;
        let (started_tx, started_rx) = oneshot::channel();
        let (reply_tx, reply_rx) = oneshot::channel();
        let (killed_tx, killed_rx) = oneshot::channel();
        let mut task = tokio::spawn(launch_then_wait(
            || async move {
                assert!(started_tx.send(()).is_ok());
                reply_rx.await.map_err(anyhow::Error::from)?;
                Ok::<_, anyhow::Error>("session-7".to_string())
            },
            |_session| std::future::pending::<Result<()>>(),
            move |session| {
                let id = session.clone();
                async move {
                    assert_eq!(id, "session-7");
                    assert!(killed_tx.send(()).is_ok());
                    Ok(())
                }
            },
            std::time::Duration::ZERO,
        ));
        started_rx.await.unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), &mut task)
                .await
                .is_err()
        );
        drop(task);
        assert!(reply_tx.send(()).is_ok());
        tokio::time::timeout(std::time::Duration::from_secs(1), killed_rx)
            .await
            .unwrap()
            .unwrap();
    }

    fn stored_origin(worktree: &str) -> Option<String> {
        use thegn_core::store::WorkspaceStore;
        thegn_core::db::Db::open()
            .unwrap()
            .get_ui_state(MERGE_ORIGIN_SCOPE, worktree)
            .unwrap()
    }

    #[tokio::test]
    async fn merge_origin_is_cleared_when_cancelled_after_the_origin_write() {
        let _state = crate::testenv::IsolatedState::new();
        drop(thegn_core::db::Db::open().unwrap());
        let (written_tx, written_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(with_merge_origin(
            "/wt/a".into(),
            "{\"run\":1}".into(),
            async move {
                assert!(written_tx.send(()).is_ok());
                std::future::pending().await
            },
        ));
        written_rx.await.unwrap();
        task.abort();
        let mut cleared = false;
        for _ in 0..200 {
            if stored_origin("/wt/a").is_none() {
                cleared = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(cleared, "a cancelled merge.add left its origin behind");
    }

    #[tokio::test]
    async fn merge_origin_survives_success_and_clears_on_error() {
        let _state = crate::testenv::IsolatedState::new();
        drop(thegn_core::db::Db::open().unwrap());
        with_merge_origin("/wt/ok".into(), "{\"run\":2}".into(), async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(stored_origin("/wt/ok").as_deref(), Some("{\"run\":2}"));

        let failed = with_merge_origin("/wt/err".into(), "{\"run\":3}".into(), async {
            Err(anyhow::anyhow!("no daemon"))
        })
        .await;
        assert!(failed.is_err());
        let mut cleared = false;
        for _ in 0..200 {
            if stored_origin("/wt/err").is_none() {
                cleared = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(cleared);
    }

    #[tokio::test]
    async fn late_merge_reply_preserves_accepted_ancestry_and_clears_rejection() {
        let _state = crate::testenv::IsolatedState::new();
        drop(thegn_core::db::Db::open().unwrap());

        let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
        let (accepted_reply_tx, accepted_reply_rx) = tokio::sync::oneshot::channel();
        let accepted = tokio::spawn(with_merge_origin(
            "/wt/accepted".into(),
            "{\"run\":5}".into(),
            async move {
                assert!(accepted_tx.send(()).is_ok());
                accepted_reply_rx.await.map_err(anyhow::Error::from)?;
                Ok(())
            },
        ));
        accepted_rx.await.unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), accepted)
                .await
                .is_err()
        );
        assert!(accepted_reply_tx.send(()).is_ok());
        for _ in 0..100 {
            if stored_origin("/wt/accepted").as_deref() == Some("{\"run\":5}") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            stored_origin("/wt/accepted").as_deref(),
            Some("{\"run\":5}")
        );

        let (rejected_tx, rejected_rx) = tokio::sync::oneshot::channel();
        let (rejected_reply_tx, rejected_reply_rx) = tokio::sync::oneshot::channel();
        let rejected = tokio::spawn(with_merge_origin(
            "/wt/rejected".into(),
            "{\"run\":6}".into(),
            async move {
                assert!(rejected_tx.send(()).is_ok());
                rejected_reply_rx.await.map_err(anyhow::Error::from)?;
                Err(anyhow::anyhow!("daemon rejected enqueue"))
            },
        ));
        rejected_rx.await.unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), rejected)
                .await
                .is_err()
        );
        assert!(rejected_reply_tx.send(()).is_ok());
        for _ in 0..100 {
            if stored_origin("/wt/rejected").is_none() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(stored_origin("/wt/rejected").is_none());
    }

    #[test]
    fn merge_origin_cleanup_spares_a_newer_origin() {
        use thegn_core::store::WorkspaceStore;
        let _state = crate::testenv::IsolatedState::new();
        let db = thegn_core::db::Db::open().unwrap();
        db.set_ui_state(MERGE_ORIGIN_SCOPE, "/wt/b", "newer")
            .unwrap();
        clear_merge_origin_if("/wt/b", "older");
        assert_eq!(stored_origin("/wt/b").as_deref(), Some("newer"));
        drop(MergeOriginGuard {
            handoff: Some(Arc::new(std::sync::Mutex::new(Handoff {
                worktree: "/wt/b".into(),
                origin_json: "older".into(),
                written: true,
                abandoned: false,
            }))),
        });
        assert_eq!(stored_origin("/wt/b").as_deref(), Some("newer"));
    }

    #[tokio::test]
    async fn merge_origin_is_cleared_when_cancelled_after_its_write() {
        let _state = crate::testenv::IsolatedState::new();
        drop(thegn_core::db::Db::open().unwrap());
        // Synchronize on the dispatch future, which can only be polled after
        // the origin write has completed.
        let (written_tx, written_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(with_merge_origin(
            "/wt/c".into(),
            "{\"run\":4}".into(),
            async move {
                assert!(written_tx.send(()).is_ok());
                std::future::pending().await
            },
        ));
        written_rx.await.unwrap();
        task.abort();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let mut cleared = false;
        for _ in 0..200 {
            if stored_origin("/wt/c").is_none() {
                cleared = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            cleared,
            "a merge.add cancelled mid-write left its origin behind"
        );
    }
}
