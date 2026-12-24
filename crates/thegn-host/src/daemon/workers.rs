//! Agent-only cloud worker verbs (THE-2878): `workers.spawn`, `list`,
//! `status`, `transcript`, `send`, `interrupt`, `collect`, `cancel`,
//! `approve`.
//!
//! A worker is an agent running on a cloud provider that thegn cannot shell
//! into. The daemon builds one [`WorkerRuntime`] per agent-only `[env.<name>]`
//! at startup (`daemon::mod`) and registers it here; every verb resolves the
//! ledger row first and acts only through that row's environment runtime, so
//! a worker without a ledger row is never touched. All ledger and git work is
//! off the event loop (`WorkerLedger` runs on `spawn_blocking`; collect's git
//! runs on `spawn_blocking`).
//!
//! Lead confinement: a Lead-confined spawn records the Lead's pairing label as
//! the worker's owner, and `send`/`interrupt`/`cancel` refuse a worker the
//! calling Lead does not own. Ownership is in-memory, like a Lead-opened
//! session's: after a daemon restart a Lead owns nothing (fail closed).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};

use serde_json::{Value, json};
use thegn_core::control::Verb;
use thegn_core::db_workers::{CloudWorkerRow, WorkerEventRow};
use thegn_core::lead_confine::ConfineRefusal;
use thegn_core::worker::{BillingClass, WorkerDefaults, WorkerSpec, resolve_worker_defaults};
use thegn_core::worker_api::{
    WorkerApproveRequest, WorkerArtifactView, WorkerCollectReply, WorkerEventView, WorkerIdRequest,
    WorkerListReply, WorkerListRequest, WorkerSendRequest, WorkerSpawnRequest,
    WorkerTranscriptReply, WorkerTranscriptRequest, WorkerView, list_rows, parse_billing,
    validate_id,
};
use thegn_svc::control::{ControlError, ControlResult, LeadCaller};
use thegn_svc::worker::driver::{DriverConfig, reattach_all};
use thegn_svc::worker::{WorkerLedger, WorkerOpError, WorkerRuntime};

use super::service::DaemonService;

/// The daemon's agent-only worker runtimes and Lead ownership.
#[derive(Default)]
pub(crate) struct WorkerRegistry {
    runtimes: RwLock<BTreeMap<String, WorkerRuntime>>,
    /// Envs whose startup recovery pass has not finished.
    recovering: RwLock<BTreeSet<String>>,
    /// The ledger reads use (every runtime's ledger is the same database).
    reads: RwLock<Option<WorkerLedger>>,
    /// Worker id → the pairing label of the Lead that spawned it.
    owners: Mutex<HashMap<String, String>>,
    /// Serialize admission through the durable ledger intent so concurrent
    /// spawns cannot both consume the last active slot.
    admission: tokio::sync::Mutex<()>,
}

impl WorkerRegistry {
    /// Register `env`'s runtime at startup; its recovery pass may still be
    /// running, see [`begin_recovery`](Self::begin_recovery).
    pub(crate) fn insert(&self, env: impl Into<String>, runtime: WorkerRuntime) {
        if let Ok(mut reads) = self.reads.write()
            && reads.is_none()
        {
            *reads = Some(runtime.ledger().clone());
        }
        if let Ok(mut runtimes) = self.runtimes.write() {
            runtimes.insert(env.into(), runtime);
        }
    }

    fn runtime(&self, env: &str) -> Option<WorkerRuntime> {
        self.runtimes.read().ok()?.get(env).cloned()
    }

    /// Refuse verbs that act on `env`'s workers until
    /// [`end_recovery`](Self::end_recovery).
    pub(crate) fn begin_recovery(&self, env: &str) {
        if let Ok(mut recovering) = self.recovering.write() {
            recovering.insert(env.to_string());
        }
    }

    pub(crate) fn end_recovery(&self, env: &str) {
        if let Ok(mut recovering) = self.recovering.write() {
            recovering.remove(env);
        }
    }

    /// Whether any env's startup recovery pass is still running.
    pub(crate) fn any_recovering(&self) -> bool {
        self.recovering.read().is_ok_and(|envs| !envs.is_empty())
    }

    /// The distinct, sorted envs among `envs` still recovering.
    fn recovering_among<'a>(&self, envs: impl IntoIterator<Item = &'a str>) -> Vec<String> {
        let Ok(recovering) = self.recovering.read() else {
            return Vec::new();
        };
        envs.into_iter()
            .filter(|env| recovering.contains(*env))
            .map(str::to_string)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    fn refuse_while_recovering(&self, env: &str) -> ControlResult<()> {
        if self.recovering.read().is_ok_and(|envs| envs.contains(env)) {
            return Err(ControlError::Unavailable(format!(
                "env {env} is still recovering its cloud workers after daemon start; retry shortly"
            )));
        }
        Ok(())
    }

    fn reads(&self) -> Option<WorkerLedger> {
        self.reads.read().ok()?.clone()
    }

    fn set_owner(&self, id: &str, label: &str) {
        if let Ok(mut owners) = self.owners.lock() {
            owners.insert(id.to_string(), label.to_string());
        }
    }

    fn owned_by(&self, id: &str, label: &str) -> bool {
        self.owners
            .lock()
            .is_ok_and(|owners| owners.get(id).is_some_and(|owner| owner == label))
    }
}

/// Run `env`'s startup recovery pass off the boot path (THE-4112): a slow
/// provider must not keep the daemon from serving. The drivers it starts stay
/// detached.
pub(crate) async fn recover_env(
    svc: Arc<DaemonService>,
    env: String,
    runtime: WorkerRuntime,
    config: DriverConfig,
) {
    if let Err(error) = reattach_all(&runtime, config).await {
        tracing::warn!(target: "thegn::worker", environment = %env, %error, "worker recovery pass failed");
    }
    svc.workers.end_recovery(&env);
}

/// Mark a read reply whose ledger state may predate the startup recovery pass:
/// `recovering` names the envs still recovering, and is absent otherwise.
fn with_recovering(mut reply: Value, envs: Vec<String>) -> Value {
    if !envs.is_empty()
        && let Some(object) = reply.as_object_mut()
    {
        object.insert("recovering".into(), json!(envs));
    }
    reply
}

fn decode<T: serde::de::DeserializeOwned>(req: Value) -> ControlResult<T> {
    serde_json::from_value(req).map_err(|e| ControlError::InvalidArgument(e.to_string()))
}

fn encode(value: impl serde::Serialize) -> ControlResult<Value> {
    serde_json::to_value(value).map_err(|e| ControlError::Internal(anyhow::anyhow!(e)))
}

fn op_error(error: WorkerOpError) -> ControlError {
    use thegn_svc::worker::ProviderError as P;
    let message = error.to_string();
    match error {
        WorkerOpError::Unsupported(_) | WorkerOpError::NoProviderRef(_) => {
            ControlError::FailedPrecondition(message)
        }
        WorkerOpError::Unrecorded(_) => ControlError::NotFound(message),
        WorkerOpError::CollectFirst(_)
        | WorkerOpError::WrongState { .. }
        | WorkerOpError::ApprovalNotPending { .. } => ControlError::Conflict(message),
        WorkerOpError::Budget(refusal) => {
            use thegn_core::worker_budget::BudgetRefusal as B;
            match refusal {
                B::InvalidAmount => ControlError::InvalidArgument(message),
                B::DailyCapReached { .. } | B::SlotsFull { .. } => {
                    ControlError::ResourceExhausted(message)
                }
                B::MissingBudget | B::MeteredDisabled | B::RaiseNotAllowed => {
                    ControlError::FailedPrecondition(message)
                }
            }
        }
        WorkerOpError::Provider(P::NotFound) => ControlError::NotFound(message),
        WorkerOpError::Provider(P::RateLimited { .. } | P::Transient(_)) => {
            ControlError::Unavailable(message)
        }
        WorkerOpError::Provider(P::Refused(_)) => ControlError::FailedPrecondition(message),
        WorkerOpError::Provider(_) | WorkerOpError::Ledger(_) => {
            ControlError::Internal(anyhow::anyhow!(message))
        }
    }
}

fn ledger_error(error: anyhow::Error) -> ControlError {
    ControlError::Internal(anyhow::anyhow!("worker ledger: {error}"))
}

impl DaemonService {
    /// Dispatch one `workers.*` verb.
    pub(crate) async fn workers_dispatch(
        &self,
        verb: Verb,
        req: Value,
        caller: Option<LeadCaller>,
    ) -> ControlResult<Value> {
        match verb {
            Verb::WorkersSpawn => self.workers_spawn(decode(req)?, caller).await,
            Verb::WorkersList => self.workers_list(decode(req)?).await,
            Verb::WorkersStatus => {
                let req: WorkerIdRequest = decode(req)?;
                let row = self.worker_row(&req.id).await?;
                let reply = encode(json!({ "worker": self.worker_view(&row).await? }))?;
                Ok(with_recovering(
                    reply,
                    self.workers.recovering_among([row.env.as_str()]),
                ))
            }
            Verb::WorkersTranscript => self.workers_transcript(decode(req)?).await,
            Verb::WorkersSend => {
                let req: WorkerSendRequest = decode(req)?;
                req.validate().map_err(ControlError::InvalidArgument)?;
                let (_, runtime) = self.worker_target(verb, &req.id, caller.as_ref()).await?;
                runtime
                    .send(&req.id, &req.message)
                    .await
                    .map_err(op_error)?;
                Ok(json!({ "sent": true }))
            }
            Verb::WorkersInterrupt => {
                let req: WorkerIdRequest = decode(req)?;
                let (_, runtime) = self.worker_target(verb, &req.id, caller.as_ref()).await?;
                runtime.interrupt(&req.id).await.map_err(op_error)?;
                Ok(json!({ "interrupted": true }))
            }
            Verb::WorkersCancel => {
                let req: WorkerIdRequest = decode(req)?;
                let (_, runtime) = self.worker_target(verb, &req.id, caller.as_ref()).await?;
                runtime.cancel(&req.id).await.map_err(op_error)?;
                let row = self.worker_row(&req.id).await?;
                encode(json!({ "cancelled": true, "worker": self.worker_view(&row).await? }))
            }
            Verb::WorkersCollect => {
                let req: WorkerIdRequest = decode(req)?;
                self.workers_collect(&req.id, caller.as_ref()).await
            }
            Verb::WorkersApprove => {
                let req: WorkerApproveRequest = decode(req)?;
                if req.request_id.trim().is_empty() {
                    return Err(ControlError::InvalidArgument(
                        "`request_id` must not be empty".into(),
                    ));
                }
                if caller.is_some() {
                    return Err(ControlError::FailedPrecondition(
                        "worker approvals require an operator caller".into(),
                    ));
                }
                let (_, runtime) = self.worker_target(verb, &req.id, caller.as_ref()).await?;
                let open = self
                    .worker_ledger()
                    .await?
                    .open_approvals(&req.id)
                    .await
                    .map_err(ledger_error)?;
                if !open
                    .iter()
                    .any(|(request_id, _)| request_id == &req.request_id)
                {
                    return Err(ControlError::NotFound(format!(
                        "open approval {} for worker {}",
                        req.request_id, req.id
                    )));
                }
                runtime
                    .approve(&req.id, &req.request_id, req.allow)
                    .await
                    .map_err(op_error)?;
                Ok(json!({ "approved": req.allow }))
            }
            other => Err(ControlError::InvalidArgument(format!(
                "{other:?} is not a worker verb"
            ))),
        }
    }

    async fn worker_ledger(&self) -> ControlResult<WorkerLedger> {
        if let Some(ledger) = self.workers.reads() {
            return Ok(ledger);
        }
        // No agent-only runtime yet: read the daemon's own database.
        let opened = tokio::task::spawn_blocking(thegn_core::db::Db::open)
            .await
            .map_err(|e| ControlError::Internal(anyhow::anyhow!("worker ledger task: {e}")))?
            .map_err(ledger_error)?;
        Ok(WorkerLedger::new(opened))
    }

    async fn worker_row(&self, id: &str) -> ControlResult<CloudWorkerRow> {
        validate_id(id).map_err(ControlError::InvalidArgument)?;
        self.worker_ledger()
            .await?
            .get(id)
            .await
            .map_err(ledger_error)?
            .ok_or_else(|| ControlError::NotFound(format!("worker {id}")))
    }

    async fn worker_view(&self, row: &CloudWorkerRow) -> ControlResult<WorkerView> {
        let approvals = self
            .worker_ledger()
            .await?
            .open_approvals(&row.id)
            .await
            .map_err(ledger_error)?;
        Ok(WorkerView::from_row(row, &approvals))
    }

    /// The row and its environment's runtime, after the Lead ownership check.
    async fn worker_target(
        &self,
        verb: Verb,
        id: &str,
        caller: Option<&LeadCaller>,
    ) -> ControlResult<(CloudWorkerRow, WorkerRuntime)> {
        let row = self.worker_row(id).await?;
        if let Some(caller) = caller
            && !self.workers.owned_by(id, &caller.label)
        {
            return Err(super::service::lead_refusal_for(
                verb,
                caller,
                id,
                &ConfineRefusal::NotLeadCloudWorker(id.to_string()),
            ));
        }
        let runtime = self.workers.runtime(&row.env).ok_or_else(|| {
            ControlError::FailedPrecondition(format!(
                "env {} has no worker runtime in this daemon (not agent-only, or its provider \
                 is unavailable on this channel)",
                row.env
            ))
        })?;
        self.workers.refuse_while_recovering(&row.env)?;
        Ok((row, runtime))
    }

    async fn workers_spawn(
        &self,
        req: WorkerSpawnRequest,
        caller: Option<LeadCaller>,
    ) -> ControlResult<Value> {
        let _admission = self.workers.admission.lock().await;
        req.validate().map_err(ControlError::InvalidArgument)?;
        let env = req.env.trim().to_string();
        let env_config = self.config.env.get(&env).ok_or_else(|| {
            ControlError::InvalidArgument(format!("no [env.{env}] is configured"))
        })?;
        if env_config.placement != thegn_core::config::PlacementMode::AgentOnly {
            return Err(ControlError::InvalidArgument(format!(
                "[env.{env}] is not agent-only; workers run only in `placement = \"agent-only\"` \
                 envs (use `thegn agent run` for a local or sandboxed agent)"
            )));
        }
        let runtime = self.workers.runtime(&env).ok_or_else(|| {
            ControlError::FailedPrecondition(format!(
                "env {env} has no worker runtime in this daemon (its provider is unavailable on \
                 this channel)"
            ))
        })?;
        self.workers.refuse_while_recovering(&env)?;
        let worktree = req.worktree.clone();
        if let Some(caller) = &caller {
            self.refuse_while_paused().await?;
            let requested = worktree.clone();
            let registered = self
                .with_db(move |db| {
                    use thegn_core::store::WorkspaceStore;
                    Ok(db.worktrees()?.iter().any(|row| row.worktree == requested))
                })
                .await?;
            if !registered {
                return Err(super::service::lead_refusal_for(
                    Verb::WorkersSpawn,
                    caller,
                    &worktree,
                    &ConfineRefusal::UnregisteredWorktree(worktree.clone()),
                ));
            }
        }
        let workers_cfg = &self.config.workers;
        let billing = runtime.provider().billing_class();
        if let Some(requested) = req.billing.as_deref() {
            let requested = parse_billing(requested).ok_or_else(|| {
                ControlError::InvalidArgument("`billing` must be included or metered".into())
            })?;
            if requested != billing {
                return Err(ControlError::FailedPrecondition(
                    "billing is determined by the admitted provider".into(),
                ));
            }
        }
        if billing == BillingClass::Metered && !workers_cfg.allow_metered {
            return Err(ControlError::FailedPrecondition(
                "metered workers are disabled; set [workers] allow_metered = true".into(),
            ));
        }
        if billing == BillingClass::Metered && workers_cfg.metered_daily_usd <= 0.0 {
            return Err(ControlError::ResourceExhausted(
                "workers.metered_daily_usd is zero; metered workers are disabled".into(),
            ));
        }
        let live = self
            .worker_ledger()
            .await?
            .live()
            .await
            .map_err(ledger_error)?
            .len();
        if live >= workers_cfg.max_active {
            return Err(ControlError::ResourceExhausted(format!(
                "{live} workers are active; [workers] max_active is {}",
                workers_cfg.max_active
            )));
        }
        if billing == BillingClass::Metered {
            let rows = self
                .worker_ledger()
                .await?
                .list(None)
                .await
                .map_err(ledger_error)?;
            let now = thegn_core::util::now_ms();
            let day_start = now.div_euclid(86_400_000) * 86_400_000;
            let spent_today: f64 = rows
                .iter()
                .filter(|row| row.created_ms >= day_start)
                .map(|row| row.cost_usd)
                .sum();
            if spent_today >= workers_cfg.metered_daily_usd {
                return Err(ControlError::ResourceExhausted(
                    "workers.metered_daily_usd daily ceiling has been reached".into(),
                ));
            }
        }
        let global = WorkerDefaults {
            model: Some(workers_cfg.default_model.trim().to_string()).filter(|m| !m.is_empty()),
            effort: Some(workers_cfg.default_effort.as_str().to_string()),
            budget_usd: Some(workers_cfg.default_budget_usd).filter(|b| *b > 0.0),
        };
        let resolved = resolve_worker_defaults(
            &WorkerDefaults {
                model: req.model.clone().filter(|m| !m.trim().is_empty()),
                effort: req.effort.clone(),
                budget_usd: req.budget_usd,
            },
            &WorkerDefaults::default(),
            &global,
        );
        let head_dir = worktree.clone();
        let base_sha = tokio::task::spawn_blocking(move || worktree_head(Path::new(&head_dir)))
            .await
            .map_err(|e| ControlError::Internal(anyhow::anyhow!("git task join: {e}")))?
            .map_err(ControlError::FailedPrecondition)?;
        let spec = WorkerSpec {
            env: env.clone(),
            prompt: req.prompt.clone(),
            model: resolved.model,
            effort: resolved.effort,
            budget_usd: resolved.budget_usd,
            bundle_ref: None,
            output_branch: None,
            billing,
            max_turns: None,
            timeout_secs: None,
        };
        let issue_id = req.issue_id.clone().unwrap_or_default();
        let id = runtime
            .spawn(&env, spec, &worktree, &base_sha, &issue_id)
            .await
            .map_err(op_error)?;
        if let Some(caller) = &caller {
            self.workers.set_owner(&id, &caller.label);
        }
        let row = self.worker_row(&id).await?;
        encode(json!({ "worker": self.worker_view(&row).await? }))
    }

    async fn workers_list(&self, req: WorkerListRequest) -> ControlResult<Value> {
        let rows = self
            .worker_ledger()
            .await?
            .list(None)
            .await
            .map_err(ledger_error)?;
        let mut workers = Vec::new();
        for row in list_rows(rows, &req) {
            workers.push(self.worker_view(&row).await?);
        }
        let recovering = self.workers.recovering_among(
            workers
                .iter()
                .map(|worker| worker.env.as_str())
                .chain(req.env.as_deref()),
        );
        Ok(with_recovering(
            encode(WorkerListReply { workers })?,
            recovering,
        ))
    }

    async fn workers_transcript(&self, req: WorkerTranscriptRequest) -> ControlResult<Value> {
        let limit = req.page_limit().map_err(ControlError::InvalidArgument)?;
        let row = self.worker_row(&req.id).await?;
        let events: Vec<WorkerEventRow> = self
            .worker_ledger()
            .await?
            .events(&row.id, req.after_seq.max(0), limit)
            .await
            .map_err(ledger_error)?;
        let next_after_seq = events.last().map_or(req.after_seq.max(0), |e| e.seq);
        let recovering = self.workers.recovering_among([row.env.as_str()]);
        let reply = encode(WorkerTranscriptReply {
            id: row.id,
            events: events.iter().map(WorkerEventView::from_row).collect(),
            next_after_seq,
        })?;
        Ok(with_recovering(reply, recovering))
    }

    async fn workers_collect(&self, id: &str, caller: Option<&LeadCaller>) -> ControlResult<Value> {
        let (row, runtime) = self.worker_target(Verb::WorkersCollect, id, caller).await?;
        if let Some(caller) = caller {
            self.refuse_while_paused().await?;
            let target = row.worktree.clone();
            let registered = self
                .with_db(move |db| {
                    use thegn_core::store::WorkspaceStore;
                    Ok(db
                        .worktrees()?
                        .iter()
                        .any(|worktree| worktree.worktree == target))
                })
                .await?;
            if !registered {
                return Err(super::service::lead_refusal_for(
                    Verb::WorkersCollect,
                    caller,
                    &row.worktree,
                    &ConfineRefusal::UnregisteredWorktree(row.worktree.clone()),
                ));
            }
        }
        let result = runtime.collect(id).await.map_err(op_error)?;
        let worktree = row.worktree.clone();
        let bundle = result.bundle.clone();
        let (landed, landed_note) = match bundle {
            None => (false, Some("the provider returned no bundle".to_string())),
            Some(bundle) => {
                let worker_id = row.id.clone();
                tokio::task::spawn_blocking(move || {
                    land_bundle(Path::new(&worktree), &bundle, &worker_id)
                })
                .await
                .map_err(|e| ControlError::Internal(anyhow::anyhow!("git task join: {e}")))?
            }
        };
        encode(WorkerCollectReply {
            id: row.id,
            artifacts: result
                .artifacts
                .into_iter()
                .map(|a| WorkerArtifactView {
                    name: thegn_core::worker_untrusted::untrusted_envelope(&a.name),
                    media_type: a.media_type,
                    uri: a.uri,
                })
                .collect(),
            bundle: result.bundle,
            landed,
            landed_note,
        })
    }
}

/// `git rev-parse HEAD` in `dir` (blocking; call on `spawn_blocking`).
#[expect(
    clippy::disallowed_methods,
    reason = "only called on spawn_blocking from workers_spawn"
)]
fn worktree_head(dir: &Path) -> Result<String, String> {
    if !dir.is_dir() {
        return Err(format!("worktree {} does not exist", dir.display()));
    }
    let out = thegn_core::util::git_cmd(dir)
        .args(["rev-parse", "--verify", "HEAD^{commit}"])
        .output()
        .map_err(|e| format!("git rev-parse failed: {e}"))?;
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || sha.is_empty() {
        return Err(format!("worktree {} has no HEAD commit", dir.display()));
    }
    Ok(sha)
}

/// Fast-forward `worktree` to the tip of a local git bundle. Only a bundle
/// that is a local file is landed, and only as a fast-forward: anything else
/// is reported, never forced (blocking; call on `spawn_blocking`).
#[expect(
    clippy::disallowed_methods,
    reason = "only called on spawn_blocking from workers_collect"
)]
fn land_bundle(worktree: &Path, bundle: &str, worker_id: &str) -> (bool, Option<String>) {
    let path = Path::new(bundle.strip_prefix("file://").unwrap_or(bundle));
    let file_type = std::fs::symlink_metadata(path).map(|metadata| metadata.file_type());
    if !path.is_absolute() || !file_type.is_ok_and(|kind| kind.is_file()) {
        return (
            false,
            Some("the bundle is not a regular local file; fetch it from the provider".into()),
        );
    }
    let fenced_git = || {
        let mut command = thegn_core::util::git_cmd(worktree);
        command
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["-c", "core.hooksPath=/dev/null"]);
        command
    };
    let verified = fenced_git().args(["bundle", "verify"]).arg(path).output();
    if !verified.is_ok_and(|out| out.status.success()) {
        return (false, Some("git bundle verification failed".into()));
    }
    let heads = fenced_git()
        .args(["bundle", "list-heads"])
        .arg(path)
        .output();
    let advertised = match heads {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let mut parts = stdout.split_whitespace().map(str::to_string);
            match (parts.next(), parts.next()) {
                (Some(sha), Some(reference))
                    if matches!(sha.len(), 40 | 64)
                        && sha.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
                {
                    Some((sha, reference))
                }
                _ => None,
            }
        }
        _ => None,
    };
    let Some((commit, source_ref)) = advertised else {
        return (false, Some("git bundle did not advertise a commit".into()));
    };
    let import_ref = format!("refs/thegn/worker-import/{worker_id}");
    let fetch = fenced_git()
        .arg("fetch")
        .arg("--no-tags")
        .arg(path)
        .arg(format!("{source_ref}:{import_ref}"))
        .output();
    match fetch {
        Ok(out) if out.status.success() => {}
        Ok(_) | Err(_) => return (false, Some("git fetch from the bundle failed".into())),
    }
    let imported = fenced_git()
        .args(["rev-parse", "--verify", &import_ref])
        .output();
    if !imported.is_ok_and(|out| {
        out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == commit
    }) {
        return (
            false,
            Some("imported bundle commit did not match its advertised tip".into()),
        );
    }
    let merge = fenced_git()
        .args(["merge", "--ff-only", &import_ref])
        .output();
    if let Ok(cleanup) = fenced_git()
        .args(["update-ref", "-d", &import_ref])
        .output()
        && !cleanup.status.success()
    {
        tracing::debug!("could not remove temporary worker import ref");
    }
    match merge {
        Ok(out) if out.status.success() => (true, None),
        _ => (
            false,
            Some("the worker's result is not a fast-forward of the worktree".into()),
        ),
    }
}

#[cfg(test)]
mod tests;
