//! `agents.run` over the control API: the Lead's lane start (THE-4051).
//!
//! The Lead names an issue, a registered repo and either a registered worktree
//! or "make me a new one", and may add a task text; the daemon chooses
//! everything else. A start is held to `check_agent_run`, refused while
//! automations are paused, for an unknown agent and for an issue autopilot is
//! working on, charged one new lane against the automation budget, and then
//! launched through `start_stage`, the same path as `pipeline.start`: the
//! daemon creates the worktree, the sandbox floor applies, the Lead's text
//! follows the stage's own prompt, and the session is opened as a `lead:` rule,
//! so `open_with` confines it and marks it as opened by a Lead.
//!
//! Unlike `pipeline.start`, the new worktree is created without any hook:
//! create hooks run on the host, and here no owner rule asked for them.

use std::path::Path;
use std::sync::Arc;

use thegn_core::automation_autonomy::Autonomy;
use thegn_core::automation_budget::{BudgetRefusal, Budgets, SpawnKind};
use thegn_core::config::Config;
use thegn_core::control::Verb;
use thegn_core::db::Db;
use thegn_core::lead_confine::{ConfineRefusal, LeadRun, LeadRunTarget, check_agent_run};
use thegn_core::store::{AutomationStore, AutopilotStore, NewAutomationRun, WorkspaceStore};
use thegn_svc::control::{
    AgentRunReply, AutomationOrigin, ControlError, ControlResult, LeadCaller,
};

use super::service::{DaemonService, lead_refusal_for};
use crate::automation_pipeline::{
    StartAs, StartTarget, find_registered_repo, linked_worktree, start_stage, validate_issue_id,
};
use crate::cmd::session::StageOpened;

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
        let started = start_stage(cfg, start_as(run_id), target).await;
        let error = started.as_ref().err().map(|error| format!("{error:#}"));
        finish(db, run_id, error).await;
        started
    })
    .await
    .map_err(|error| ControlError::Internal(error.into()))?
    .map_err(|error| ControlError::FailedPrecondition(format!("agents.run: {error:#}")))?;

    serde_json::to_value(reply(opened)).map_err(|error| ControlError::Internal(error.into()))
}

/// How a Lead lane is recorded: at `review`, under [`RULE_ID`].
fn start_as(run_id: i64) -> StartAs {
    let run = format!("lead-run:{run_id}");
    StartAs {
        autonomy: Autonomy::Review,
        rule_id: RULE_ID.into(),
        origin: AutomationOrigin {
            root_event_id: run.clone(),
            rule_id: RULE_ID.into(),
            run_id: run,
        },
    }
}

fn reply(opened: StageOpened) -> AgentRunReply {
    AgentRunReply {
        status: "running".into(),
        session_id: opened.session,
        dispatch_id: opened.row_id,
        worktree: opened.worktree,
        branch: opened.branch,
        stage: opened.stage,
    }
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
    let precondition = |why: String| Ok(Err(Refused::Precondition(format!("agents.run: {why}"))));
    let Some(repo_root) = find_registered_repo(db, &run.repo)? else {
        return Ok(Err(Refused::Confined(ConfineRefusal::UnregisteredRepo(
            run.repo.clone(),
        ))));
    };
    // The shared validator's text names a tracker event, which the Lead has not
    // sent.
    let Ok(issue_id) = validate_issue_id(&run.issue_id) else {
        return precondition("`issue_id` is not a valid tracker issue id".into());
    };
    let (stage, agent) = match stage_and_agent(cfg, run) {
        Ok(resolved) => resolved,
        Err(why) => return precondition(why),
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
                return precondition(format!(
                    "{issue_id} already has a worktree; pass it as `worktree`: {existing}"
                ));
            }
            None
        }
    };
    // The Lead names no tracker account, so any live autopilot run of this repo
    // for the same issue owns it.
    let Some(repo_key) = crate::autopilot_driver::autopilot_repo_key(Path::new(&repo_root)) else {
        return precondition("the repo's path has an ambiguous autopilot key".into());
    };
    if db
        .list_active_autopilot_runs_for_repo(&repo_key)?
        .iter()
        .any(|live| thegn_core::pipeline_identity::same_issue(&live.key.issue_id, &issue_id))
    {
        return precondition(format!(
            "{issue_id} is owned by [autopilot]: it has a live autopilot run"
        ));
    }
    let since = (now_ms / 1000).saturating_sub(SAME_ISSUE_WINDOW_SECS);
    let event = format!("issue:{issue_id}");
    if db
        .automation_runs(Some(RULE_ID), 50)?
        .iter()
        .any(|row| row.event_key == event && row.outcome == "started" && row.started_at > since)
    {
        return precondition(format!("a lane for {issue_id} is already starting"));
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
            agent: Some(agent),
            prompt: run.prompt.clone(),
            skip_hooks: true,
        },
        run_id,
    )))
}

/// The stage to start and the agent that runs it, both checked against the
/// config here, before anything is recorded or created: the launch would refuse
/// an unknown agent only after the worktree exists. `Err` is the refusal text.
fn stage_and_agent(cfg: &Config, run: &LeadRun) -> Result<(String, String), String> {
    let entry = cfg.pipeline.entry();
    let entry = entry.ok_or("no [[pipeline.stages]] are configured")?;
    let stage = match run.stage.as_deref() {
        Some(name) => cfg.pipeline.stage(name),
        None => Some(entry),
    };
    let stage = stage.ok_or_else(|| {
        format!(
            "`stage` must name a configured [[pipeline.stages]] entry: {}",
            cfg.pipeline.stage_names().join(", ")
        )
    })?;
    let name = stage.name.trim();
    let agent = run.agent.as_deref().unwrap_or(&stage.agent).trim();
    crate::daemon::agent_open::ensure_configured_agent(cfg, agent)
        .and_then(|()| crate::cmd::session::policy_admission(cfg, agent, name))
        .map_err(|error| format!("{error:#}"))?;
    Ok((name.to_string(), agent.to_string()))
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
        let outcome = if error.is_some() {
            "failed"
        } else {
            "succeeded"
        };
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
            prompt: "implement {issue_number}".into(),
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
            prompt: None,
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
        assert!(target.skip_hooks, "create hooks run outside a sandbox");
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

    #[test]
    fn an_unknown_agent_or_stage_is_refused_and_records_no_run() {
        let db = registry();
        let mut unknown = run("THE-1", LeadRunTarget::New);
        unknown.agent = Some("no-such-agent".into());
        let refusal = refused(&db, &config(2), &unknown);
        assert!(
            matches!(&refusal, Refused::Precondition(why) if why.contains("no-such-agent")),
            "{refusal:?}"
        );
        // The stage's own agent is held to the same check.
        let mut cfg = config(2);
        cfg.pipeline.stages[0].agent = "gone".into();
        unknown.agent = None;
        let refusal = refused(&db, &cfg, &unknown);
        assert!(matches!(&refusal, Refused::Precondition(why) if why.contains("gone")));
        unknown.stage = Some("deploy".into());
        let refusal = refused(&db, &config(2), &unknown);
        assert!(matches!(&refusal, Refused::Precondition(why) if why.ends_with("entry: code")));
        assert!(db.automation_runs(Some(RULE_ID), 5).unwrap().is_empty());
    }

    #[test]
    fn an_issue_autopilot_is_working_on_is_refused() {
        let db = registry();
        let key = thegn_core::autopilot::AutopilotIssueKey::new("linear", "work", "THE-1");
        db.claim_autopilot(&key, "/r", 1, 1, 42).unwrap();
        let cfg = config(9);
        for target in [LeadRunTarget::New, LeadRunTarget::Registered("/w/a".into())] {
            let refusal = refused(&db, &cfg, &run("linear:THE-1", target));
            assert!(
                matches!(&refusal, Refused::Precondition(why) if why.contains("[autopilot]")),
                "{refusal:?}"
            );
        }
        assert!(db.automation_runs(Some(RULE_ID), 5).unwrap().is_empty());
        assert!(
            admit(&db, &cfg, &run("THE-2", LeadRunTarget::New), NOW_MS)
                .unwrap()
                .is_ok()
        );
    }

    #[test]
    fn a_repo_with_an_ambiguous_autopilot_key_is_refused() {
        let db = registry();
        let repo = "/repo/with-\u{fffd}";
        db.put_workspace(repo, "broken", "repo").unwrap();
        let mut request = run("THE-1", LeadRunTarget::New);
        request.repo = repo.into();
        let refusal = refused(&db, &config(2), &request);
        assert!(
            matches!(&refusal, Refused::Precondition(why) if why.contains("ambiguous")),
            "{refusal:?}"
        );
    }

    #[tokio::test]
    async fn finish_records_both_outcomes() {
        let db = Arc::new(std::sync::Mutex::new(registry()));
        for (issue, error, outcome) in [
            ("THE-1", None, "succeeded"),
            ("THE-2", Some("no sandbox".to_string()), "failed"),
        ] {
            let run_id = {
                let db = db.lock().unwrap();
                let (_, run_id) = admit(&db, &config(9), &run(issue, LeadRunTarget::New), NOW_MS)
                    .unwrap()
                    .unwrap_or_else(|refused| panic!("{refused:?}"));
                run_id
            };
            finish(Arc::clone(&db), run_id, error.clone()).await;
            let rows = db
                .lock()
                .unwrap()
                .automation_runs(Some(RULE_ID), 5)
                .unwrap();
            let row = rows.iter().find(|row| row.id == run_id).unwrap();
            assert_eq!(row.outcome, outcome);
            assert_eq!(row.error, error);
            assert!(row.finished_at.is_some());
        }
    }

    /// The daemon's side of a stage open, without a sandbox: it holds the open
    /// to the daemon's own confinement shape and roster checks, and records
    /// what it was sent.
    fn stub_daemon(
        opened: Arc<std::sync::Mutex<Option<thegn_svc::control::OpenSpec>>>,
    ) -> axum::Router {
        use axum::routing::get;
        use thegn_svc::control::{OpenSpec, SessionInfo};
        let session = || SessionInfo {
            id: "s-lane".into(),
            ..Default::default()
        };
        let list =
            move || async move { axum::Json(serde_json::json!({ "sessions": [session()] })) };
        let open = move |axum::Json(spec): axum::Json<OpenSpec>| async move {
            use crate::daemon::service::{confined_open_shape, validate_confined_agent_roster};
            use thegn_core::lead_confine::{RequestShape, check};
            let admitted = check(
                Verb::OpenSession,
                &RequestShape::Open(confined_open_shape(&spec)),
            )
            .map_err(anyhow::Error::new)
            .and_then(|()| validate_confined_agent_roster(&Db::open()?, &spec));
            match admitted {
                Ok(()) => {
                    *opened.lock().unwrap() = Some(spec);
                    Ok(axum::Json(session()))
                }
                Err(error) => Err((axum::http::StatusCode::CONFLICT, format!("{error:#}"))),
            }
        };
        axum::Router::new()
            .route(
                "/v1/issues/{id}",
                get(|| async { axum::Json(thegn_core::issue::IssueDetail::default()) }),
            )
            .route("/v1/sessions", get(list).post(open))
    }

    /// The first acceptance test, without a real sandbox: admission, the
    /// worktree in a real repo, the roster row and the confined open are the
    /// production code; the tracker lookup, the sandbox floor and the spawn
    /// are not run.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lead_lane_gets_a_worktree_a_roster_row_and_a_confined_session() {
        use crate::automation_pipeline::{LaneLaunch, create_pipeline_lane, launch_stage};
        use thegn_core::store::NotificationStore;
        use thegn_svc::control::client::{ControlAddr, ControlClient};

        let state = crate::testenv::IsolatedState::new();
        let repo = state.root().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.email", "test@example.invalid"],
            &["config", "user.name", "test"],
            &["config", "commit.gpgsign", "false"],
            &["commit", "--allow-empty", "-q", "-m", "init"],
        ] {
            assert!(thegn_core::util::git_ok(&repo, args));
        }
        let repo = repo.to_string_lossy().into_owned();
        let db = Db::open().unwrap();
        db.put_workspace(&repo, "repo", "repo").unwrap();
        let ran = state.root().join("hook-ran");
        let mut cfg = config(2);
        cfg.hooks.post_create = vec![thegn_core::hooks::HookEntry::Command(format!(
            "touch {}",
            thegn_core::util::sh_quote(&ran.to_string_lossy())
        ))];
        let cfg = Arc::new(cfg);

        // What the Lead sent, through the shape check and admission.
        let run = check_agent_run(&serde_json::json!({
            "issue_id": "linear:THE-1", "repo": repo, "new_worktree": true,
            "prompt": "fix the parser first"
        }))
        .unwrap();
        let (target, run_id) = admit(&db, &cfg, &run, thegn_core::util::now_ms())
            .unwrap()
            .unwrap_or_else(|refused| panic!("{refused:?}"));

        // The worktree, named without the tracker lookup.
        let (lane_cfg, root, skip_hooks) = (
            Arc::clone(&cfg),
            target.repo_root.clone(),
            target.skip_hooks,
        );
        let worktree = tokio::task::spawn_blocking(move || {
            create_pipeline_lane(&lane_cfg, root, None, None, skip_hooks)
        })
        .await
        .unwrap()
        .unwrap();
        assert!(Path::new(&worktree).is_dir());
        assert!(db.worktree_record(&worktree).unwrap().is_some());
        assert!(!ran.exists(), "a create hook ran");

        // The dispatch row and the open.
        let opened = Arc::new(std::sync::Mutex::new(None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = stub_daemon(Arc::clone(&opened));
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let client = ControlClient::new(ControlAddr::HttpOrigin {
            origin: format!("http://{addr}"),
            token: "test-token".into(),
        });
        let lane = LaneLaunch {
            stage: target.stage,
            issue_id: target.issue_id,
            worktree: worktree.clone(),
            agent: target.agent,
            prompt: target.prompt,
        };
        let launched = launch_stage(cfg, client, start_as(run_id), lane).await;
        server.abort();
        let reply = reply(launched.unwrap());

        assert_eq!(reply.status, "running");
        assert_eq!(reply.session_id, "s-lane");
        assert_eq!(reply.stage, "code");
        assert_eq!(
            std::fs::canonicalize(&reply.worktree).unwrap(),
            std::fs::canonicalize(&worktree).unwrap()
        );
        let row = db.get_dispatch(reply.dispatch_id).unwrap().unwrap();
        assert_eq!(row.status, thegn_core::issue::AgentDispatchStatus::Running);
        assert_eq!(row.session_id.as_deref(), Some("s-lane"));
        assert_eq!(
            db.dispatch_automation(reply.dispatch_id).unwrap(),
            (Some("review".into()), Some(RULE_ID.into()))
        );
        let spec = opened.lock().unwrap().take().unwrap();
        // A `lead:` origin is what makes the daemon confine the session.
        assert_eq!(spec.automation_origin.unwrap().rule_id, RULE_ID);
        assert!(spec.argv.is_empty());
        let prompt = spec.agent.unwrap().prompt;
        assert!(prompt.starts_with("implement THE-1\n\nfix the parser first\n\n"));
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
        for key in ["argv", "path", "base"] {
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
        assert!(
            why.starts_with(thegn_core::lead_confine::REFUSAL_PREFIX)
                && why.contains("/r is not a repo workspace registered with thegn"),
            "{why}"
        );
        svc.with_db(|db| thegn_core::automation_control::set_paused(db, true))
            .await
            .unwrap();
        let why = refusal_text(&svc, body(), Some(lead_caller())).await;
        assert_eq!(why, crate::daemon::service::PAUSED_SPAWN_REFUSAL);
    }
}
