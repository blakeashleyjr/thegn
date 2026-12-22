//! Durable TUI handoff for one watched pull-request review task.
//!
//! The event loop only chooses an id and spawns this work. DB, git, forge and
//! agent operations all remain here on the blocking worker. Agent exit status
//! is advisory: resolution requires the exact local commit pushed from the
//! recorded baseline, a still-unresolved provider thread, and an expired
//! durable cooldown.

use std::path::Path;
use std::sync::{Mutex, OnceLock};

use thegn_core::agent_task::{TaskKind, TaskVars};
use thegn_core::config::{Config, PrQueueConfig};
use thegn_core::db::Db;
use thegn_core::forge::{Forge, ForgeError, PrRef, RepoRef};
use thegn_core::issue::{AgentDispatchStatus, ReviewTaskRecord};
use thegn_core::pr_review_tasks::{ReviewTaskResolution, resolved_revision_marker};
use thegn_core::remote::GitLoc;
use thegn_core::store::NotificationStore;

#[derive(Debug, Clone)]
pub(crate) struct HandleContext {
    pub task_id: i64,
    pub pr_number: u64,
    pub repository: String,
    pub thread_id: String,
    pub path: String,
    pub line: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HeadVerdict {
    Verified(String),
    NoMovement,
    Foreign(String),
}

/// Serialize explicit handle gestures. The roster API predates conditional
/// status updates, so this lock prevents two near-simultaneous TUI actions from
/// both observing `queued` and launching the same task.
fn handle_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

pub(crate) fn handle(cfg: &Config, context: &HandleContext) -> String {
    let Ok(_guard) = handle_lock().lock() else {
        return "review task handle is temporarily unavailable".into();
    };
    let db = match Db::open() {
        Ok(db) => db,
        Err(error) => return format!("review task DB unavailable: {error}"),
    };
    let task = match db.get_review_task(context.task_id) {
        Ok(Some(task)) => task,
        Ok(None) => return "review task no longer exists".into(),
        Err(error) => return format!("review task could not be loaded: {error}"),
    };
    // A by-number queue row is intentionally human-only. Check this before
    // deriving a checkout, resolving a forge, or doing any other handoff work:
    // the repository root is a read-only query location, never a task
    // worktree.
    if task.worktree_path.trim().is_empty() {
        return "review task has no worktree to handle".into();
    }
    let root = crate::integrate::main_checkout(Path::new(&task.worktree_path))
        .unwrap_or_else(|| Path::new(&task.worktree_path).to_path_buf());
    // THE-515: never dispatch a review agent with the global agent command in
    // place of a refused trusted block's.
    if let Some(refusal) = cfg.workspace_overlay_refusal(&root) {
        return format!("review handoff refused: {refusal}");
    }
    let queue = cfg.repo_pr_queue(&root);
    let loc = match GitLoc::for_worktree_op(Path::new(&task.worktree_path), "review handoff") {
        Ok(loc) => loc,
        Err(error) => return error,
    };
    let forges = crate::forge_handle::get();
    let forge = forges.for_loc(&loc);
    handle_loaded(&db, cfg, &queue, forge, &loc, context, task)
}

fn handle_loaded(
    db: &Db,
    cfg: &Config,
    queue: &PrQueueConfig,
    forge: &dyn Forge,
    loc: &GitLoc,
    context: &HandleContext,
    task: ReviewTaskRecord,
) -> String {
    if task.status != AgentDispatchStatus::Queued {
        return format!("review task is {}, not queued", task.status.as_str());
    }
    if let Some(reason) = crate::agent_run::headless_unsupported() {
        return thegn_core::agent_task::HeadlessCapabilityCode::UnsupportedHeadlessPlatform
            .hold_detail(&format!("review handoff held: {reason}"));
    }
    if task.worktree_path.trim().is_empty() {
        return "review task has no worktree to handle".into();
    }
    if cooldown_active(&task, thegn_core::util::now_ms()) {
        return "review thread resolution is still cooling down".into();
    }

    // Exact configured role/command only. Unlike interactive review handoff,
    // durable tasks never fall back to the default agent role.
    let Some(command) = thegn_core::agent_task::resolve_agent(
        cfg,
        task.role.as_str(),
        queue.agent_command.as_str(),
    ) else {
        return "configured review-task role/command could not be resolved".into();
    };
    let before = match forge.pr_status(loc, PrRef::Number(context.pr_number)) {
        Ok(pr) => pr,
        Err(error) => return format!("pre-handoff PR refresh failed: {}", error.describe()),
    };
    if before.head_ref_oid != task.expected_head_oid {
        return "PR head moved before handling; refresh and retry".into();
    }

    let selected_forge = task
        .issue_id
        .strip_prefix("pr:")
        .and_then(|rest| rest.split_once(':'))
        .map(|(forge, _)| forge)
        .unwrap_or_default();
    let authorship = match crate::pr_authorship::acquire(
        queue.own_prs_only,
        db,
        forge,
        loc,
        selected_forge,
        context.pr_number,
        &before,
    ) {
        Ok(proof) => proof,
        Err(reason) => return reason.into(),
    };
    if let Some(permit) = &authorship
        && (!permit.matches_review(&context.repository, context.pr_number)
            || task.issue_id
                != format!(
                    "pr:{selected_forge}:{}#{}",
                    context.repository, context.pr_number
                ))
    {
        return crate::pr_authorship::HELD.into();
    }
    let sandbox = match crate::agent_run::agent_floor_gate(
        cfg,
        &task.worktree_path,
        queue.agent_sandbox,
        queue.agent_isolation_floor,
        queue.agent_on_floor_miss,
    ) {
        crate::agent_run::AgentDispatch::Run(sandbox) => sandbox,
        crate::agent_run::AgentDispatch::RunDegraded(sandbox, warning) => {
            thegn_core::msg::warn(&warning);
            sandbox
        }
        crate::agent_run::AgentDispatch::InfraHold(reason) => {
            return format!("review handoff blocked: {reason}");
        }
    };
    let vars = TaskVars::new()
        .set("branch", &before.head_ref_name)
        .set("base", &before.base_ref_name)
        .set("worktree", &task.worktree_path)
        .set("pr_number", context.pr_number.to_string())
        .set("pr_url", &before.url)
        .set("pr_title", &before.title)
        .set("threads", "durable per-thread review task");
    // Preparation can block; denial before the final revision CAS is read-only.
    if let Err(reason) =
        crate::pr_authorship::revalidate(authorship.as_ref(), db, forge, loc, &before, false)
    {
        return reason.into();
    }
    match db.claim_review_task(task.id, &task.source_revision) {
        Ok(true) => {}
        Ok(false) => {
            return "review task changed before handling; refresh and retry".into();
        }
        Err(error) => return format!("review task could not start durably: {error}"),
    }

    let verdict = crate::agent_run::run_outcome(&crate::agent_run::AgentTaskRun {
        kind: TaskKind::PrReview,
        worktree: &task.worktree_path,
        prompt: &task.prompt,
        command_template: &command,
        vars: &vars,
        timeout_secs: queue.agent_timeout_secs,
        sandbox,
        credential_free: true,
    });
    if let Some(reason) = not_started_park_reason(&verdict) {
        return park(db, &task, &reason);
    }

    // A refresh may revise the same row while the agent is running. Never let
    // the old invocation resolve work it did not see; requeue the new revision.
    let current = match db.get_review_task(task.id) {
        Ok(Some(current)) => current,
        Ok(None) => return "review task disappeared while its agent was running".into(),
        Err(error) => return format!("review task could not be reloaded: {error}"),
    };
    if current.status == AgentDispatchStatus::Done {
        return "review task was resolved while its agent was running".into();
    }
    if current.source_revision != task.source_revision {
        match db.update_review_task_status_if_running(
            task.id,
            &task.source_revision,
            AgentDispatchStatus::Queued,
        ) {
            Ok(true) => {}
            Ok(false) => {
                return describe_current_task(db, task.id, "review task changed while running");
            }
            Err(error) => {
                return format!("review task was revised but could not be requeued: {error}");
            }
        }
        return "review task changed while running; latest revision requeued".into();
    }
    let pending_feedback = current.pending_source_revision.is_some()
        && current.pending_content_revision.as_deref() != Some(current.content_revision.as_str());

    let local_head = match read_head(loc) {
        Ok(local_head) => local_head,
        Err(error) => return park(db, &task, &error),
    };
    let after = match forge.pr_status(loc, PrRef::Number(context.pr_number)) {
        Ok(pr) => pr,
        Err(error) => return park_after_forge_error(db, &task, "post-agent PR refresh", &error),
    };
    let verified_head = match head_verdict(
        &task.expected_head_oid,
        &before.head_ref_oid,
        local_head.as_deref(),
        &after.head_ref_oid,
    ) {
        HeadVerdict::Verified(head) => head,
        HeadVerdict::NoMovement => {
            if pending_feedback {
                match db.promote_review_task_pending(task.id) {
                    Ok(true) => {
                        return "review task changed while running; latest revision requeued"
                            .into();
                    }
                    Ok(false) => match db.get_review_task(task.id) {
                        Ok(Some(latest))
                            if latest.status == AgentDispatchStatus::Running
                                && latest.source_revision == task.source_revision
                                && latest.pending_source_revision.is_none() => {}
                        Ok(_) => {
                            return describe_current_task(
                                db,
                                task.id,
                                "review task changed while running",
                            );
                        }
                        Err(error) => {
                            return format!("review task could not be reloaded: {error}");
                        }
                    },
                    Err(error) => {
                        return format!(
                            "review task was revised but could not be requeued: {error}"
                        );
                    }
                }
            }
            return park(db, &task, "agent exited without a verified PR head change");
        }
        HeadVerdict::Foreign(detail) => return park(db, &task, &detail),
    };

    // A refresh that observed this exact verified push changes only the
    // head-sensitive revision. It is safe to finish the active task. A changed
    // content revision is new feedback: promote it on the same unique row and
    // never resolve the old prompt/thread against it.
    if pending_feedback {
        match db.promote_review_task_pending(task.id) {
            Ok(true) => {
                return "review task changed while running; latest revision requeued".into();
            }
            Ok(false) => match db.get_review_task(task.id) {
                Ok(Some(latest))
                    if latest.status == AgentDispatchStatus::Running
                        && latest.source_revision == task.source_revision
                        && latest.pending_source_revision.is_none() => {}
                Ok(_) => {
                    return describe_current_task(db, task.id, "review task changed while running");
                }
                Err(error) => return format!("review task could not be reloaded: {error}"),
            },
            Err(error) => {
                return format!("review task was revised but could not be requeued: {error}");
            }
        }
    }

    match recheck_thread(db, forge, loc, &task, context) {
        Ok(true) => return finish_resolved(db, &task, context, &verified_head),
        Ok(false) => {}
        Err(parked) => return parked,
    }
    let current = db
        .get_review_task(task.id)
        .ok()
        .flatten()
        .unwrap_or_else(|| task.clone());
    if cooldown_active(&current, thegn_core::util::now_ms()) {
        return park(db, &task, "review thread resolution is still cooling down");
    }

    let reply = format!(
        "thegn review task {} updated head {} for revision {}; please re-review.",
        task.id, verified_head, task.source_revision
    );
    if let Err(reason) =
        crate::pr_authorship::revalidate(authorship.as_ref(), db, forge, loc, &after, true)
    {
        return park(db, &task, reason);
    }
    match forge.resolve_review_thread(loc, &context.thread_id, &reply) {
        Ok(()) => finish_resolved(db, &task, context, &verified_head),
        Err(error) => park_after_forge_error(db, &task, "review thread resolve", &error),
    }
}

/// Recheck the selected provider thread after a verified push. `Ok(true)`
/// means the provider already shows it resolved, `Ok(false)` that it is still
/// open, and `Err` carries the message of a task that was parked.
///
/// A PR-level `review_decision` task has no provider thread, so it parks
/// before any conversation fetch: a forge failure there must not record a
/// backoff for work the provider can never resolve.
fn recheck_thread(
    db: &Db,
    forge: &dyn Forge,
    loc: &GitLoc,
    task: &ReviewTaskRecord,
    context: &HandleContext,
) -> Result<bool, String> {
    if context.thread_id == "review_decision" {
        return Err(park(
            db,
            task,
            "PR-level requested changes have no provider thread to resolve; re-review required",
        ));
    }
    let Some((owner, repo)) = context.repository.split_once('/') else {
        return Err(park(db, task, "review task repository identity is invalid"));
    };
    let conversation = forge
        .conversation(
            loc,
            &RepoRef {
                owner: owner.to_string(),
                repo: repo.to_string(),
            },
            context.pr_number,
        )
        .map_err(|error| park_after_forge_error(db, task, "unresolved-thread recheck", &error))?;
    let Some(thread) = conversation
        .threads
        .iter()
        .find(|thread| thread.id == context.thread_id)
    else {
        return Err(park(
            db,
            task,
            "review thread was not returned by the provider",
        ));
    };
    Ok(thread.resolved)
}

fn not_started_park_reason(verdict: &crate::agent_run::AgentRunVerdict) -> Option<String> {
    match verdict {
        crate::agent_run::AgentRunVerdict::NotStarted(reason) => {
            Some(format!("review agent did not start: {reason}; nothing ran"))
        }
        crate::agent_run::AgentRunVerdict::Exited(_)
        | crate::agent_run::AgentRunVerdict::Interrupted(_) => None,
    }
}

fn head_verdict(expected: &str, before: &str, local: Option<&str>, remote: &str) -> HeadVerdict {
    if before != expected {
        return HeadVerdict::Foreign(format!(
            "foreign PR head before task (expected {expected}, found {before})"
        ));
    }
    if remote == expected {
        return HeadVerdict::NoMovement;
    }
    match local {
        Some(local) if local == remote => HeadVerdict::Verified(remote.to_string()),
        Some(local) => HeadVerdict::Foreign(format!(
            "concurrent/foreign push detected (task worktree {local}, PR {remote})"
        )),
        None => HeadVerdict::Foreign(
            "could not verify the task worktree head against the moved PR".into(),
        ),
    }
}

fn read_head(loc: &GitLoc) -> Result<Option<String>, String> {
    use thegn_core::git_run::{GitOutcome, GitTextError};

    match loc.git_text(&["rev-parse", "--verify", "--quiet", "HEAD"]) {
        Ok(head) if head.is_empty() => Ok(None),
        Ok(head) => Ok(Some(head)),
        Err(GitTextError::Failed(GitOutcome::Exit {
            code: Some(1),
            stderr_tail,
        })) if stderr_tail.is_empty() => Ok(None),
        Err(error) => Err(format!(
            "review task worktree git HEAD read failed: {error}"
        )),
    }
}

fn cooldown_active(task: &ReviewTaskRecord, now_ms: i64) -> bool {
    task.next_forge_action_at_ms
        .is_some_and(|next| now_ms < next)
}

fn retry_at(error: &ForgeError, attempts: u32, now_ms: i64) -> Option<i64> {
    let seconds = match error {
        ForgeError::RateLimited => 15 * 60,
        ForgeError::Offline => 60u64.saturating_mul(1u64 << attempts.min(4)),
        ForgeError::Other(_) => 5 * 60,
        ForgeError::Unsupported(_)
        | ForgeError::NotAuthenticated
        | ForgeError::NotConfigured(_)
        | ForgeError::NotInstalled
        | ForgeError::NoPr => return None,
    };
    Some(now_ms.saturating_add(thegn_core::time_policy::duration_millis(seconds)))
}

fn park_after_forge_error(
    db: &Db,
    task: &ReviewTaskRecord,
    operation: &str,
    error: &ForgeError,
) -> String {
    let reason = format!("{operation} failed: {}", error.describe());
    let next = retry_at(
        error,
        task.forge_action_attempts,
        thegn_core::util::now_ms(),
    );
    match db.record_review_forge_attempt_if_running(
        task.id,
        &task.source_revision,
        next,
        AgentDispatchStatus::WaitingHuman,
    ) {
        Ok(true) => {}
        Ok(false) => return describe_current_task(db, task.id, &reason),
        Err(persist_error) => return format!("{reason}; durable backoff failed: {persist_error}"),
    }
    notify_human(db, task, &reason);
    reason
}

fn park(db: &Db, task: &ReviewTaskRecord, reason: &str) -> String {
    match db.update_review_task_status_if_running(
        task.id,
        &task.source_revision,
        AgentDispatchStatus::WaitingHuman,
    ) {
        Ok(true) => {}
        Ok(false) => return describe_current_task(db, task.id, reason),
        Err(error) => return format!("{reason}; status persistence failed: {error}"),
    }
    notify_human(db, task, reason);
    reason.to_string()
}

fn describe_current_task(db: &Db, id: i64, fallback: &str) -> String {
    match db.get_review_task(id) {
        Ok(Some(task)) if task.status == AgentDispatchStatus::Done => {
            "review task was resolved while the agent was running".into()
        }
        Ok(Some(task)) if task.status == AgentDispatchStatus::Queued => {
            "review task was refreshed and queued while the agent was running".into()
        }
        Ok(Some(task)) if task.pending_source_revision.is_some() => {
            "review task has newer pending feedback; refresh or retry is required".into()
        }
        Ok(Some(_)) => fallback.to_string(),
        Ok(None) => "review task disappeared while the agent was running".into(),
        Err(error) => format!("{fallback}; current task state could not be checked: {error}"),
    }
}

fn notify_human(db: &Db, task: &ReviewTaskRecord, reason: &str) {
    if let Err(error) = db.put_notification_once(
        thegn_core::notification::NotificationKind::PrQueueNeedsHuman.as_str(),
        &task.source_key,
        reason,
        &task.worktree_path,
    ) {
        tracing::warn!(target: "thegn::prq", %error, task = task.id, "review task human notification failed");
    }
}

fn finish_resolved(
    db: &Db,
    task: &ReviewTaskRecord,
    context: &HandleContext,
    head_oid: &str,
) -> String {
    let transition = ReviewTaskResolution {
        dispatch_id: task.id,
        source_key: task.source_key.clone(),
        source_revision: task.source_revision.clone(),
        // Fence any refresh fetched before the provider mutation completed.
        // A later unresolved observation is a real reopen, even with no new
        // comment and the same PR head.
        resolved_revision: Some(resolved_revision_marker(
            &task.source_revision,
            thegn_core::util::now(),
        )),
        forge: task
            .issue_id
            .strip_prefix("pr:")
            .and_then(|rest| {
                rest.split_once('@')
                    .map(|(forge, _)| forge)
                    .or_else(|| rest.split_once(':').map(|(forge, _)| forge))
            })
            .unwrap_or_default()
            .to_string(),
        repository: context.repository.clone(),
        pr_number: context.pr_number,
        thread_id: context.thread_id.clone(),
        path: context.path.clone(),
        line: context.line,
        head_oid: head_oid.to_string(),
        worktree_path: task.worktree_path.clone(),
    };
    match db.resolve_review_task(&transition) {
        Ok(true) => {
            if let Err(error) = db.put_review_thread_resolved_notification(&transition) {
                tracing::warn!(target: "thegn::prq", %error, task = task.id, "review resolved notification failed");
            }
            format!("review thread {} resolved", context.thread_id)
        }
        Ok(false) => {
            // A new feedback snapshot may have landed after the last read and
            // before the provider mutation completed. The conditional DB
            // transition rejects that stale completion; retain the latest
            // revision for an explicit follow-up instead of claiming done.
            match db.get_review_task(task.id) {
                Ok(Some(current)) if current.status == AgentDispatchStatus::Done => {
                    format!("review thread {} resolved", context.thread_id)
                }
                Ok(Some(current)) if current.pending_source_revision.is_some() => {
                    match db.promote_review_task_pending(task.id) {
                        Ok(true) => {
                            "review task changed while resolving; latest revision requeued".into()
                        }
                        Ok(false) => {
                            "review task changed while resolving; latest revision needs a refresh"
                                .into()
                        }
                        Err(error) => format!(
                            "provider resolved the thread, but latest review revision could not be requeued: {error}"
                        ),
                    }
                }
                Ok(Some(_)) => {
                    "provider resolved the thread, but the review roster changed; refresh required"
                        .into()
                }
                Ok(None) => "provider resolved the thread, but the review task disappeared".into(),
                Err(error) => format!(
                    "provider resolved the thread, but roster state could not be checked: {error}"
                ),
            }
        }
        Err(error) => format!("provider resolved the thread, but roster update failed: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::store::WorkspaceStore;

    #[test]
    fn not_started_review_agent_is_parked_not_judged() {
        use crate::agent_run::AgentRunVerdict;

        assert_eq!(
            not_started_park_reason(&AgentRunVerdict::NotStarted("missing".into())),
            Some("review agent did not start: missing; nothing ran".into())
        );
        assert_eq!(
            not_started_park_reason(&AgentRunVerdict::Interrupted("timeout".into())),
            None
        );
        assert_eq!(
            not_started_park_reason(&AgentRunVerdict::Exited(Some(0))),
            None
        );

        let source = include_str!("review_task_handoff.rs");
        let production = source.split_once("\n#[cfg(test)]\nmod tests {").unwrap().0;
        let stop = production
            .find("not_started_park_reason(&verdict)")
            .unwrap();
        assert!(production.contains("crate::agent_run::run_outcome("));
        assert!(!production.contains("_agent_ok"));
        let head_check = production
            .find("let verified_head = match head_verdict(")
            .unwrap();
        assert!(stop < head_check);
    }

    struct FakeForge;
    impl thegn_core::seam::Probe for FakeForge {
        fn probe(&self) -> thegn_core::seam::ProbeReport {
            thegn_core::seam::ProbeReport::new(
                "forge",
                "fake",
                thegn_core::seam::Availability::Ready,
            )
        }
    }
    impl Forge for FakeForge {
        fn id(&self) -> &'static str {
            "fake"
        }
        fn caps(&self) -> thegn_core::forge::ForgeCaps {
            Default::default()
        }
        fn repo_ref(&self, _: &GitLoc) -> Option<thegn_core::forge::RepoRef> {
            None
        }
        fn pr_status(
            &self,
            _: &GitLoc,
            _: PrRef,
        ) -> Result<thegn_core::forge::model::PrStatus, ForgeError> {
            Err(ForgeError::Unsupported("pr_status"))
        }
        fn pr_list(
            &self,
            _: &GitLoc,
            _: usize,
        ) -> Result<Vec<thegn_core::forge::model::PrHeader>, ForgeError> {
            Ok(Vec::new())
        }
    }

    fn task(db: &Db) -> ReviewTaskRecord {
        use thegn_core::pr_review_tasks::{ReviewTaskEvent, ReviewTaskUpsert};
        let upsert = ReviewTaskUpsert {
            existing_id: None,
            issue_id: "pr:fake:acme/widget#22".into(),
            worktree_path: "/tmp/review-task".into(),
            role: "missing-role".into(),
            status: AgentDispatchStatus::Queued,
            source_key: "review_thread:sha256:test".into(),
            source_revision: "sha256:revision".into(),
            content_revision: "sha256:content".into(),
            prompt: "fix the selected review thread".into(),
            expected_head_oid: "old-head".into(),
            event: ReviewTaskEvent {
                event: thegn_core::pr_review_tasks::REVIEW_THREAD_EVENT.into(),
                source_key: "review_thread:sha256:test".into(),
                source_revision: "sha256:revision".into(),
                forge: "fake".into(),
                repository: "acme/widget".into(),
                pr_number: 22,
                pr_url: String::new(),
                pr_title: String::new(),
                branch: "feature".into(),
                base: "main".into(),
                head_oid: "old-head".into(),
                thread_id: "thread-22".into(),
                path: "src/lib.rs".into(),
                line: Some(9),
                role: "missing-role".into(),
                prompt: "fix the selected review thread".into(),
                worktree_path: "/tmp/review-task".into(),
            },
        };
        let id = db.upsert_review_task(&upsert).unwrap();
        db.get_review_task(id).unwrap().unwrap()
    }

    fn context(task: &ReviewTaskRecord) -> HandleContext {
        HandleContext {
            task_id: task.id,
            pr_number: 22,
            repository: "acme/widget".into(),
            thread_id: "thread-22".into(),
            path: "src/lib.rs".into(),
            line: Some(9),
        }
    }

    #[test]
    fn exact_expected_head_verification_rejects_foreign_pushes() {
        assert_eq!(
            head_verdict("a", "a", Some("b"), "b"),
            HeadVerdict::Verified("b".into())
        );
        assert_eq!(
            head_verdict("a", "a", Some("a"), "a"),
            HeadVerdict::NoMovement
        );
        assert!(matches!(
            head_verdict("a", "x", Some("b"), "b"),
            HeadVerdict::Foreign(_)
        ));
        assert!(matches!(
            head_verdict("a", "a", Some("b"), "c"),
            HeadVerdict::Foreign(_)
        ));
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the fixture initializes an isolated unborn Git repository"
    )]
    #[test]
    fn review_head_probe_table_distinguishes_unborn_from_git_failure() {
        use crate::pr_authorship::tests::Fixture;

        let fixture = Fixture::new();
        let head = fixture.pr.head_ref_oid.clone();
        assert_eq!(
            read_head(&fixture.loc),
            Ok(Some(head.clone())),
            "HEAD == admitted"
        );
        assert!(matches!(
            head_verdict(&head, &head, Some(&head), &format!("{head}-descendant")),
            HeadVerdict::Foreign(_)
        ));
        assert!(matches!(
            head_verdict(&head, &head, Some("diverged"), "remote"),
            HeadVerdict::Foreign(_)
        ));

        let unborn = tempfile::tempdir().unwrap();
        let status = thegn_core::util::git_cmd(unborn.path())
            .args(["init", "--quiet"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap();
        assert!(status.success());
        let unborn_loc = GitLoc::Local(unborn.path().to_path_buf());
        assert_eq!(read_head(&unborn_loc), Ok(None), "unborn HEAD");
        assert!(matches!(
            head_verdict(&head, &head, None, &head),
            HeadVerdict::NoMovement
        ));

        let broken = tempfile::tempdir().unwrap();
        std::fs::write(broken.path().join(".git"), "gitdir: missing\n").unwrap();
        let broken_loc = GitLoc::Local(broken.path().to_path_buf());
        let error = read_head(&broken_loc).unwrap_err();
        assert!(error.contains("git"), "{error}");
    }

    #[test]
    fn rate_limits_back_off_but_unsupported_never_auto_retries() {
        let now = 10_000;
        assert!(retry_at(&ForgeError::RateLimited, 0, now).unwrap() > now);
        assert!(retry_at(&ForgeError::Offline, 3, now).unwrap() > now);
        assert_eq!(
            retry_at(&ForgeError::Unsupported("resolve_review_thread"), 0, now),
            None
        );
        assert_eq!(retry_at(&ForgeError::NotAuthenticated, 0, now), None);
    }

    #[test]
    fn refresh_resolution_is_not_reopened_by_handoff_error_parking() {
        let db = Db::open_memory().unwrap();
        let queued = task(&db);
        assert!(
            db.claim_review_task(queued.id, &queued.source_revision)
                .unwrap()
        );
        let transition = ReviewTaskResolution {
            dispatch_id: queued.id,
            source_key: queued.source_key.clone(),
            source_revision: queued.source_revision.clone(),
            resolved_revision: Some("resolved-revision".into()),
            forge: "fake".into(),
            repository: "acme/widget".into(),
            pr_number: 22,
            thread_id: "thread-22".into(),
            path: "src/lib.rs".into(),
            line: Some(9),
            head_oid: "new-head".into(),
            worktree_path: queued.worktree_path.clone(),
        };
        assert!(db.resolve_review_task(&transition).unwrap());

        let message =
            park_after_forge_error(&db, &queued, "post-agent PR refresh", &ForgeError::Offline);
        assert!(message.contains("resolved"));
        let current = db.get_review_task(queued.id).unwrap().unwrap();
        assert_eq!(current.status, AgentDispatchStatus::Done);
        assert_eq!(current.source_revision, "resolved-revision");
    }

    #[test]
    fn handle_without_configured_agent_leaves_unclaimed_revision_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("handle.db")).unwrap();
        let task = task(&db);
        let before = task.clone();
        let message = handle_loaded(
            &db,
            &Config::default(),
            &PrQueueConfig::default(),
            &FakeForge,
            &GitLoc::Local(dir.path().to_path_buf()),
            &context(&task),
            task.clone(),
        );
        assert!(message.contains("could not be resolved"));
        assert_eq!(db.get_review_task(task.id).unwrap().unwrap(), before);
        assert!(db.get_unread_notifications().unwrap().is_empty());
    }

    #[test]
    fn unsupported_platform_holds_review_task_before_claim() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("handle.db")).unwrap();
        let task = task(&db);
        let before = task.clone();
        let _unsupported = crate::agent_run::force_headless_unsupported();
        let message = handle_loaded(
            &db,
            &Config::default(),
            &PrQueueConfig::default(),
            &FakeForge,
            &GitLoc::Local(dir.path().to_path_buf()),
            &context(&task),
            task.clone(),
        );
        assert!(message.contains("THE-235"));
        assert_eq!(
            thegn_core::agent_task::HeadlessCapabilityCode::from_hold_detail(&message),
            Some(thegn_core::agent_task::HeadlessCapabilityCode::UnsupportedHeadlessPlatform)
        );
        let projection = crate::handlers::pr_queue::review_task_outcome(task.id, message.clone());
        assert!(matches!(
            projection,
            crate::handlers::pr_queue::PrqMsg::ReviewTaskHeld { task_id, ref detail }
                if task_id == task.id && detail == &message
        ));
        assert_eq!(db.get_review_task(task.id).unwrap().unwrap(), before);
        assert!(db.get_unread_notifications().unwrap().is_empty());
    }

    #[test]
    fn unknown_author_holds_review_before_claim_without_reparking_the_row() {
        for mismatched_number in [false, true] {
            use crate::pr_authorship::tests::Fixture;
            use std::sync::atomic::Ordering;
            let fixture = Fixture::new();
            let db = Db::open_at(&fixture.dir.path().join("own-review.db")).unwrap();
            let mut task = task(&db);
            task.worktree_path = fixture.dir.path().to_string_lossy().into_owned();
            task.expected_head_oid = fixture.pr.head_ref_oid.clone();
            task.issue_id = "pr:github:organization/project#7".into();
            let context = HandleContext {
                pr_number: 7,
                repository: "organization/project".into(),
                ..context(&task)
            };
            let sentinel = fixture.dir.path().join("agent-must-not-run");
            let queue = PrQueueConfig {
                own_prs_only: true,
                agent_command: format!("touch {}", sentinel.display()),
                ..Default::default()
            };
            let mut proof = fixture.proof.clone();
            if mismatched_number {
                proof.number = 8;
                proof.pr_id = "PR_8".into();
            } else {
                proof.viewer.id = "U_other".into();
            }
            let mut forge = fixture.forge(vec![proof]);
            if mismatched_number {
                forge.pr.number = 8;
                forge.pr.url = "https://github.com/organization/project/pull/8".into();
            }
            // Another owner claimed this revision while this invocation prepared.
            db.update_review_task_status(task.id, AgentDispatchStatus::Running)
                .unwrap();
            let result = handle_loaded(
                &db,
                &Config::default(),
                &queue,
                &forge,
                &fixture.loc,
                &context,
                task.clone(),
            );
            assert!(result.contains("own-PR automation held"), "{result}");
            assert_eq!(
                forge.proof_calls.load(Ordering::SeqCst),
                usize::from(!mismatched_number)
            );
            let current = db.get_review_task(task.id).unwrap().unwrap();
            assert_eq!(current.status, AgentDispatchStatus::Running);
            assert_eq!(current.source_revision, task.source_revision);
            assert_eq!(current.forge_action_attempts, 0);
            assert!(!sentinel.exists());
        }
    }

    #[test]
    fn unsupported_and_rate_limited_resolve_attempts_remain_auditable() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("resolve.db")).unwrap();
        let task = task(&db);
        db.claim_review_task(task.id, &task.source_revision)
            .unwrap();
        let unsupported = park_after_forge_error(
            &db,
            &task,
            "review thread resolve",
            &ForgeError::Unsupported("resolve_review_thread"),
        );
        assert!(unsupported.contains("does not support"));
        let parked = db.get_review_task(task.id).unwrap().unwrap();
        assert_eq!(parked.status, AgentDispatchStatus::WaitingHuman);
        assert_eq!(parked.forge_action_attempts, 1);
        assert_eq!(parked.next_forge_action_at_ms, None);

        db.update_review_task_status(task.id, AgentDispatchStatus::Queued)
            .unwrap();
        let current = db.get_review_task(task.id).unwrap().unwrap();
        db.claim_review_task(task.id, &current.source_revision)
            .unwrap();
        let current = db.get_review_task(task.id).unwrap().unwrap();
        park_after_forge_error(
            &db,
            &current,
            "review thread resolve",
            &ForgeError::RateLimited,
        );
        assert!(
            db.get_review_task(task.id)
                .unwrap()
                .unwrap()
                .next_forge_action_at_ms
                .is_some()
        );
    }

    #[test]
    fn review_decision_task_parks_without_a_forge_recheck_or_backoff() {
        // FakeForge's conversation() always fails. A PR-level review_decision
        // task must still park with its fixed reason, recording no forge
        // attempt or cooldown, because no provider thread can ever resolve it.
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("decision.db")).unwrap();
        let task = task(&db);
        // Parking only moves a task this invocation is running.
        db.update_review_task_status(task.id, AgentDispatchStatus::Running)
            .unwrap();
        let decision = HandleContext {
            thread_id: "review_decision".into(),
            ..context(&task)
        };
        let result = recheck_thread(
            &db,
            &FakeForge,
            &GitLoc::Local(dir.path().to_path_buf()),
            &task,
            &decision,
        );
        let message = result.unwrap_err();
        assert!(
            message.contains("PR-level requested changes have no provider thread"),
            "{message}"
        );
        let parked = db.get_review_task(task.id).unwrap().unwrap();
        assert_eq!(parked.status, AgentDispatchStatus::WaitingHuman);
        assert_eq!(parked.forge_action_attempts, 0);
        assert_eq!(parked.next_forge_action_at_ms, None);

        // An ordinary thread task still goes through the provider recheck.
        db.update_review_task_status(task.id, AgentDispatchStatus::Running)
            .unwrap();
        let message = recheck_thread(
            &db,
            &FakeForge,
            &GitLoc::Local(dir.path().to_path_buf()),
            &task,
            &context(&task),
        )
        .unwrap_err();
        assert!(
            message.contains("unresolved-thread recheck failed"),
            "{message}"
        );
    }

    #[test]
    fn handle_refuses_an_unrecognised_worktree_location() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open().unwrap();
        let task = task(&db);
        db.put_worktree(
            "acme/feature",
            "/tmp",
            "/tmp/review-task",
            "feature",
            Some("garbage"),
            None,
        )
        .unwrap();

        let message = handle(&Config::default(), &context(&task));
        assert!(message.contains("review handoff refused"));
        assert!(message.contains("unrecognised worktree location"));
        assert_eq!(
            db.get_review_task(task.id).unwrap().unwrap().status,
            AgentDispatchStatus::Queued
        );
    }
}
