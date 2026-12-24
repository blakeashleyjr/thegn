//! `agents.run` over the control API: the Lead's lane start (THE-4051).
//!
//! The Lead names an issue, a registered repo and either a registered worktree
//! or "make me a new one"; the daemon chooses everything else. A start is held
//! to `check_agent_run`, refused while automations are paused, charged one
//! new lane against the automation budget, and then launched through
//! `start_stage`, the same path as `pipeline.start`: the daemon creates the
//! worktree, the sandbox floor applies, the prompt is the stage's own, and the
//! session is opened as a `lead:` rule, so `open_with` confines it and marks it
//! as opened by a Lead.

use std::sync::Arc;

use thegn_core::automation_autonomy::Autonomy;
use thegn_core::automation_budget::{BudgetRefusal, Budgets, SpawnKind};
use thegn_core::config::Config;
use thegn_core::control::Verb;
use thegn_core::db::Db;
use thegn_core::lead_confine::{ConfineRefusal, LeadRun, LeadRunTarget, check_agent_run};
use thegn_core::store::{AutomationStore, NewAutomationRun, WorkspaceStore};
use thegn_svc::control::{AgentRunReply, AutomationOrigin, ControlError, ControlResult, LeadCaller};

use super::service::{DaemonService, lead_refusal_for};
use crate::automation_pipeline::{
    StartAs, StartTarget, linked_worktree, registered_repo_root, stage_for, start_stage,
    validate_issue_id,
};

/// The rule id of a Lead lane start. A Lead-authored rule's slug cannot hold a
/// `.`, so no configured rule can take this id.
const RULE_ID: &str = "lead:agents.run";

/// How long a `started` run of the same issue blocks a second one. Longer than
/// a client waits for a start, so a retry cannot race the first call.
const SAME_ISSUE_WINDOW_SECS: i64 = 600;

const LOCAL_CALLER_REFUSAL: &str = "agents.run over the control API is the Lead's lane start; \
    use `thegn agent run` or the local `agents_run` MCP tool";

/// Why an admitted-looking request starts nothing.
#[derive(Debug, PartialEq, Eq)]
enum Refused {
    Confined(ConfineRefusal),
    Budget(BudgetRefusal),
    Precondition(String),
}

/// `agents.run`. `caller` is built by the transport from the verified token.
pub(super) async fn agents_run(
    svc: &DaemonService,
    req: serde_json::Value,
    caller: Option<LeadCaller>,
) -> ControlResult<serde_json::Value> {
    let Some(caller) = caller else {
        return Err(ControlError::FailedPrecondition(
            LOCAL_CALLER_REFUSAL.into(),
        ));
    };
    let issue = req
        .get("issue_id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    let run = check_agent_run(&req)
        .map_err(|refusal| lead_refusal_for(Verb::AgentRun, &caller, &issue, &refusal))?;
    svc.refuse_while_paused().await?;

    let cfg = Arc::clone(&svc.config);
    let db = svc.db.clone();
    let admitted = tokio::task::spawn_blocking(move || {
        // The guard first, then the DB, as every other spawn admission does.
        let _admission = crate::automation_runtime::budget_admission_guard();
        let db = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        db.transaction_immediate(|db| admit(db, &cfg, &run, thegn_core::util::now_ms()))
    })
    .await
    .map_err(|error| ControlError::Internal(error.into()))?
    .map_err(ControlError::Internal)?;
    let (target, run_id) = match admitted {
        Ok(admitted) => admitted,
        Err(Refused::Confined(refusal)) => {
            return Err(lead_refusal_for(Verb::AgentRun, &caller, &issue, &refusal));
        }
        Err(Refused::Budget(refusal)) => {
            thegn_svc::control::http::audit_lead_refusal(
                &caller.pairing_id,
                &caller.label,
                Verb::AgentRun,
                &issue,
            );
            return Err(ControlError::FailedPrecondition(refusal.to_string()));
        }
        Err(Refused::Precondition(reason)) => {
            return Err(ControlError::FailedPrecondition(reason));
        }
    };

    // A task of its own: a caller that disconnects must not abandon a
    // half-started lane or leave its run row holding a budget slot.
    let cfg = Arc::clone(&svc.config);
    let db = svc.db.clone();
    let opened = tokio::spawn(async move {
        let origin = AutomationOrigin {
            root_event_id: format!("lead-run:{run_id}"),
            rule_id: RULE_ID.into(),
            run_id: format!("lead-run:{run_id}"),
        };
        let started = start_stage(
            cfg,
            StartAs {
                autonomy: Autonomy::Review,
                rule_id: RULE_ID.into(),
                origin,
            },
            target,
        )
        .await;
        let error = started.as_ref().err().map(|error| format!("{error:#}"));
        finish(db, run_id, error).await;
        started
    })
    .await
    .map_err(|error| ControlError::Internal(error.into()))?
    .map_err(|error| ControlError::FailedPrecondition(format!("agents.run: {error:#}")))?;

    serde_json::to_value(AgentRunReply {
        status: "running".into(),
        session_id: opened.session,
        dispatch_id: opened.row_id,
        worktree: opened.worktree,
        branch: opened.branch,
        stage: opened.stage,
    })
    .map_err(|error| ControlError::Internal(error.into()))
}

/// Resolve the request against the registry and the budget, and record the
/// `started` run that holds the lane slot until its dispatch row exists. The
/// caller holds the admission guard and an immediate transaction, so two starts
/// cannot both take the last slot. `Err` is a store failure.
fn admit(
    db: &Db,
    cfg: &Config,
    run: &LeadRun,
    now_ms: i64,
) -> anyhow::Result<Result<(StartTarget, i64), Refused>> {
    let precondition = |what: &str, error: anyhow::Error| {
        Ok(Err(Refused::Precondition(format!(
            "agents.run: {what}: {error:#}"
        ))))
    };
    let repo_root = match registered_repo_root(db, &run.repo) {
        Ok(root) => root,
        Err(error) => return precondition("`repo` must name a registered repo workspace", error),
    };
    let issue_id = match validate_issue_id(&run.issue_id) {
        Ok(issue) => issue,
        Err(error) => return precondition("invalid `issue_id`", error),
    };
    let stage = match stage_for(cfg, run.stage.as_deref()) {
        Ok(stage) => stage,
        Err(error) => return precondition("no stage to start", error),
    };
    let linked = match &run.target {
        LeadRunTarget::Registered(worktree) => {
            let registered = db.worktree_record(worktree)?.is_some()
                && db.repo_root_for(worktree)?.as_deref() == Some(repo_root.as_str());
            if !registered {
                return Ok(Err(Refused::Confined(
                    ConfineRefusal::UnregisteredWorktree(worktree.clone()),
                )));
            }
            Some(worktree.clone())
        }
        LeadRunTarget::New => {
            // A retry must not leave a second worktree for the same issue.
            if let Some(existing) = linked_worktree(db, &repo_root, &issue_id)? {
                return Ok(Err(Refused::Precondition(format!(
                    "agents.run: {issue_id} already has a worktree; pass it as `worktree`: \
                     {existing}"
                ))));
            }
            None
        }
    };
    let since = (now_ms / 1000).saturating_sub(SAME_ISSUE_WINDOW_SECS);
    let event = format!("issue:{issue_id}");
    if db
        .automation_runs(Some(RULE_ID), 50)?
        .iter()
        .any(|row| row.event_key == event && row.outcome == "started" && row.started_at > since)
    {
        return Ok(Err(Refused::Precondition(format!(
            "agents.run: a lane for {issue_id} is already starting"
        ))));
    }
    let budgets = Budgets::from_config(&cfg.effective_automations());
    if let Err(refusal) =
        crate::automation_budget::admit_at(db, &budgets, now_ms, SpawnKind::NewLane)
    {
        return Ok(Err(Refused::Budget(refusal)));
    }
    let run_id = db.start_automation_run(&run_row(event, now_ms))?;
    Ok(Ok((
        StartTarget {
            repo_root,
            issue_id,
            stage,
            linked,
            agent: run.agent.clone(),
        },
        run_id,
    )))
}

/// The `automation_runs` row the budget counts a Lead lane start by.
fn run_row(event: String, now_ms: i64) -> NewAutomationRun {
    NewAutomationRun {
        rule_id: RULE_ID.into(),
        event_id: event.clone(),
        event_key: event,
        trigger_kind: "lead".into(),
        event_summary: "Lead agents.run".into(),
        action_cap: "agents.run".into(),
        action_summary: "Lead lane start".into(),
        started_at: now_ms / 1000,
        autonomy: Some(Autonomy::Review.as_str().into()),
    }
}

/// Settle the run row. The lane's fate is already decided, so a failed write is
/// logged and never changes the reply.
async fn finish(db: super::service::SharedDb, run_id: i64, error: Option<String>) {
    let written = tokio::task::spawn_blocking(move || {
        let outcome = if error.is_some() { "failed" } else { "succeeded" };
        let db = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        db.finish_automation_run(
            run_id,
            outcome,
            None,
            error.as_deref(),
            thegn_core::util::now(),
        )
    })
    .await;
    let failure = match written {
        Ok(Ok(())) => return,
        Ok(Err(error)) => format!("{error:#}"),
        Err(error) => error.to_string(),
    };
    tracing::warn!(
        target: "thegn::automation",
        run_id,
        error = %failure,
        "agents.run: failed to settle the lane's run row"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::service::tests::service_with_config;
    use thegn_core::store::WorktreeAuxStore;
    use thegn_svc::control::ControlApi;

    const NOW_MS: i64 = 1_763_337_600_000;

    fn config(max_lanes: u32) -> Config {
        let mut cfg = Config::default();
        cfg.automations.max_concurrent_lanes = max_lanes;
        cfg.pipeline.stages = vec![thegn_core::config_pipeline::PipelineStage {
            name: "code".into(),
            agent: "claude".into(),
            ..Default::default()
        }];
        cfg
    }

    fn registry() -> Db {
        let db = Db::open_memory().unwrap();
        db.put_workspace("/r", "r", "repo").unwrap();
        db.put_workspace("/other", "other", "repo").unwrap();
        db.put_worktree("r/a", "/r", "/w/a", "a", None, None)
            .unwrap();
        db.put_worktree("other/b", "/other", "/w/b", "b", None, None)
            .unwrap();
        db
    }

    fn run(issue: &str, target: LeadRunTarget) -> LeadRun {
        LeadRun {
            issue_id: issue.into(),
            repo: "/r".into(),
            stage: None,
            agent: Some("codex".into()),
            target,
        }
    }

    fn refused(db: &Db, cfg: &Config, run: &LeadRun) -> Refused {
        match admit(db, cfg, run, NOW_MS).unwrap() {
            Err(refused) => refused,
            Ok(_) => panic!("expected a refusal"),
        }
    }

    #[test]
    fn a_new_lane_is_admitted_with_the_daemons_choices() {
        let db = registry();
        let (target, run_id) = admit(&db, &config(2), &run("THE-1", LeadRunTarget::New), NOW_MS)
            .unwrap()
            .unwrap_or_else(|refused| panic!("{refused:?}"));
        assert_eq!(target.repo_root, "/r");
        assert_eq!(target.issue_id, "THE-1");
        assert_eq!(target.stage, "code", "the first configured stage");
        assert_eq!(target.linked, None, "the daemon creates the worktree");
        assert_eq!(target.agent.as_deref(), Some("codex"));
        let rows = db.automation_runs(Some(RULE_ID), 5).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, run_id);
        assert_eq!(rows[0].action_cap, "agents.run");
        assert_eq!(rows[0].outcome, "started");
        // The same issue again, while the first is starting.
        let again = refused(&db, &config(9), &run("THE-1", LeadRunTarget::New));
        assert!(matches!(again, Refused::Precondition(why) if why.contains("already starting")));
    }

    #[test]
    fn lead_run_budget_refuses_at_lane_cap() {
        let db = registry();
        let cfg = config(1);
        admit(&db, &cfg, &run("THE-1", LeadRunTarget::New), NOW_MS)
            .unwrap()
            .unwrap_or_else(|refused| panic!("{refused:?}"));
        assert_eq!(
            refused(&db, &cfg, &run("THE-2", LeadRunTarget::New)),
            Refused::Budget(BudgetRefusal::ConcurrentLanes {
                limit: 1,
                active: 1
            })
        );
        // A refusal charges nothing.
        assert_eq!(db.automation_runs(Some(RULE_ID), 5).unwrap().len(), 1);
    }

    #[test]
    fn only_a_registered_worktree_of_the_repo_is_accepted() {
        let db = registry();
        let cfg = config(2);
        for worktree in ["/w/missing", "/w/b"] {
            assert_eq!(
                refused(
                    &db,
                    &cfg,
                    &run("THE-1", LeadRunTarget::Registered(worktree.into()))
                ),
                Refused::Confined(ConfineRefusal::UnregisteredWorktree(worktree.into()))
            );
        }
        let (target, _) = admit(
            &db,
            &cfg,
            &run("THE-1", LeadRunTarget::Registered("/w/a".into())),
            NOW_MS,
        )
        .unwrap()
        .unwrap_or_else(|refused| panic!("{refused:?}"));
        assert_eq!(target.linked.as_deref(), Some("/w/a"));
    }

    #[test]
    fn a_new_worktree_is_refused_when_the_issue_already_has_one() {
        let db = registry();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_string_lossy().into_owned();
        db.put_worktree("r/c", "/r", &path, "c", None, None)
            .unwrap();
        db.link_issue(&path, "THE-1").unwrap();
        let refusal = refused(&db, &config(2), &run("THE-1", LeadRunTarget::New));
        assert!(
            matches!(&refusal, Refused::Precondition(why) if why.contains(&path)),
            "{refusal:?}"
        );
    }

    fn lead_caller() -> LeadCaller {
        LeadCaller {
            pairing_id: "p1".into(),
            label: "lead:g/0".into(),
        }
    }

    fn body() -> serde_json::Value {
        serde_json::json!({ "issue_id": "THE-1", "repo": "/r", "new_worktree": true })
    }

    async fn refusal_text(
        svc: &DaemonService,
        body: serde_json::Value,
        caller: Option<LeadCaller>,
    ) -> String {
        match svc.agents_run(body, caller).await {
            Err(ControlError::FailedPrecondition(why)) => why,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn agents_run_without_a_lead_caller_is_refused() {
        let (svc, _rx) = service_with_config(0, config(2));
        assert_eq!(refusal_text(&svc, body(), None).await, LOCAL_CALLER_REFUSAL);
    }

    #[tokio::test]
    async fn agents_run_refuses_a_caller_supplied_path_or_argv() {
        let (svc, _rx) = service_with_config(0, config(2));
        for key in ["argv", "path", "prompt"] {
            let mut body = body();
            body[key] = serde_json::json!("x");
            let why = refusal_text(&svc, body, Some(lead_caller())).await;
            assert!(
                why.starts_with(thegn_core::lead_confine::REFUSAL_PREFIX) && why.contains(key),
                "{why}"
            );
        }
        let mut unregistered = body();
        unregistered["new_worktree"] = serde_json::json!(false);
        unregistered["worktree"] = serde_json::json!("/not/registered");
        svc.with_db(|db| db.put_workspace("/r", "r", "repo"))
            .await
            .unwrap();
        let why = refusal_text(&svc, unregistered, Some(lead_caller())).await;
        assert!(
            why.starts_with(thegn_core::lead_confine::REFUSAL_PREFIX)
                && why.contains("/not/registered"),
            "{why}"
        );
    }

    #[tokio::test]
    async fn agents_run_refuses_an_unregistered_repo_and_a_paused_daemon() {
        let (svc, _rx) = service_with_config(0, config(2));
        let why = refusal_text(&svc, body(), Some(lead_caller())).await;
        assert!(why.contains("registered repo workspace"), "{why}");
        svc.with_db(|db| thegn_core::automation_control::set_paused(db, true))
            .await
            .unwrap();
        let why = refusal_text(&svc, body(), Some(lead_caller())).await;
        assert_eq!(why, crate::daemon::service::PAUSED_SPAWN_REFUSAL);
    }
}
