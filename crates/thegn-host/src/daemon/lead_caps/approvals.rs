//! `approvals.list` / `approvals.request` / `approvals.resolve` (THE-2172,
//! THE-2182).
//!
//! A request is an unread `agent_attention` notification row whose source ref
//! is [`approval_request::source_ref`]; no schema of its own. Resolving is
//! Admin and HTTP + CLI only: the Lead (an MCP client holding at most Write)
//! can ask, never answer, so it cannot approve its own request. Granting goes
//! through the same `pipeline_approvals` table `thegn supervise approve` writes.

use super::{JsonResult, decode, encode};
use crate::daemon::service::DaemonService;
use thegn_core::approval_request::{
    self, ApprovalRequest, ApprovalResolve, ApprovalView, ApprovalsListRequest, Decision,
    PendingApproval,
};
use thegn_core::db::Db;
use thegn_core::device_policy::worktree_listed;
use thegn_core::notification::{Notification, NotificationKind};
use thegn_core::pipeline_approval::{Approval, state_for};
use thegn_core::push_approval;
use thegn_core::store::NotificationStore;
use thegn_svc::control::ControlError;
use thegn_svc::push::PushMessage;

/// The notification kind every request row carries.
const KIND: &str = "agent_attention";
/// `approvals.list` default and ceiling for both lists.
const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = approval_request::MAX_LIST_LIMIT;

fn ttl_secs(svc: &DaemonService) -> u64 {
    svc.config.pipeline.supervisor.approval_ttl_secs
}

/// Answer `approvals.list`: recorded approvals (newest first, with their state)
/// and the outstanding requests.
pub(crate) async fn list(svc: &DaemonService, req: serde_json::Value) -> JsonResult {
    let request: ApprovalsListRequest = if req.is_null() {
        ApprovalsListRequest::default()
    } else {
        decode(req)?
    };
    let limit = request.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let issue = request
        .issue_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if issue
        .as_ref()
        .is_some_and(|s| s.len() > approval_request::MAX_ISSUE_ID)
    {
        return Err(ControlError::InvalidArgument("issue_id is too long".into()));
    }
    let ttl = ttl_secs(svc);
    let worktrees = request.worktrees;
    let (approvals, pending) = svc
        .with_db(move |db| {
            let now = thegn_core::util::now_ms();
            let fetch = if issue.is_some() || worktrees.is_some() {
                MAX_LIMIT
            } else {
                limit
            };
            let approvals: Vec<ApprovalView> = db
                .list_approvals(fetch)?
                .into_iter()
                .filter(|a| issue.as_deref().is_none_or(|i| a.issue_id == i))
                .take(limit)
                .map(|a| ApprovalView::evaluate(a, now, ttl))
                .collect();
            let mut pending = pending_with_ttl(db, now, ttl, fetch, worktrees.as_deref())?;
            pending.retain(|p| issue.as_deref().is_none_or(|i| p.issue_id == i));
            pending.truncate(limit);
            Ok((approvals, pending))
        })
        .await?;
    encode(&approval_request::ApprovalsListReply { approvals, pending })
}

/// Answer `approvals.request`: record (once) an `agent_attention` row asking a
/// human to approve. Idempotent while the request is unanswered.
pub(crate) async fn request(svc: &DaemonService, req: serde_json::Value) -> JsonResult {
    let mut request: ApprovalRequest = decode(req)?;
    approval_request::validate_request(&request).map_err(ControlError::InvalidArgument)?;
    request.commit_sha = canonical_sha(&request.commit_sha);
    if matches!(
        thegn_core::approval_digest::effect_kind(&request.issue_id, &request.stage),
        thegn_core::approval_digest::EffectKind::Lane
    ) {
        request.worktree = Some(require_current_lane_head(svc, &request).await?);
    }
    let stored = request.clone();
    let (requested, id) = svc.with_db(move |db| request_in(db, &stored)).await?;
    if requested {
        super::feed::notification(&svc.events, id);
    }
    after_request(svc, &request, requested).await;
    encode(&approval_request::ApprovalsRequestReply {
        requested,
        notification_id: id,
    })
}

/// A full (SHA-1 or SHA-256) hex commit id, never an abbreviation.
fn full_commit_id(sha: &str) -> bool {
    let s = sha.trim();
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A caller-raised land request must name the full current HEAD of a roster
/// lane at that stage, so the owner never approves a sha a worker can grind a
/// prefix collision against.
async fn require_current_lane_head(
    svc: &DaemonService,
    request: &ApprovalRequest,
) -> Result<String, ControlError> {
    let refuse = || {
        ControlError::FailedPrecondition(
            "a land approval request must name the full current head of a lane at that stage"
                .into(),
        )
    };
    if !full_commit_id(&request.commit_sha) {
        return Err(refuse());
    }
    let (issue, stage) = (request.issue_id.clone(), request.stage.clone());
    let paths: Vec<String> = svc
        .with_db(move |db| {
            Ok(db
                .list_dispatches()?
                .into_iter()
                .filter(|row| row.issue_id == issue && row.stage.as_deref() == Some(stage.as_str()))
                .map(|row| row.worktree_path)
                .collect())
        })
        .await?;
    if paths.is_empty() {
        return Err(refuse());
    }
    let heads = tokio::task::spawn_blocking(move || {
        paths
            .into_iter()
            .map(|p| {
                let head = thegn_core::remote::GitLoc::Local(std::path::PathBuf::from(&p))
                    .git_text(&["rev-parse", "HEAD"])
                    .map(|s| s.trim().to_owned())
                    .map_err(|_| ());
                (p, head)
            })
            .collect::<Vec<(String, Result<String, ()>)>>()
    })
    .await
    .map_err(|_| refuse())?;
    let mut matched: Vec<String> = heads
        .into_iter()
        .filter_map(|(path, head)| {
            head.ok()
                .filter(|head| head.eq_ignore_ascii_case(request.commit_sha.trim()))
                .map(|_| path)
        })
        .collect();
    matched.sort();
    matched.dedup();
    match matched.as_slice() {
        [path] => Ok(path.clone()),
        _ => Err(refuse()),
    }
}

/// Does any readable lane head equal `want` exactly (case-insensitive hex)?
/// An unreadable head (an older dispatch row whose worktree is gone) only
/// fails to match: it must not refuse a request a live lane's head satisfies.
#[cfg(test)]
fn any_head_matches(heads: &[Result<String, ()>], want: &str) -> bool {
    let want = want.trim();
    heads
        .iter()
        .flatten()
        .any(|head| head.eq_ignore_ascii_case(want))
}

/// Raise an approval from inside the daemon (the stage executor's land ask,
/// a proposal, a rule arming, an outward call; b155). Validates, records the
/// request once, publishes it, then runs [`after_request`]. Returns
/// `(inserted, notification id)`.
#[allow(dead_code, reason = "called by b155 lanes 2, 3 and 4")]
pub(crate) async fn raise(
    svc: &DaemonService,
    mut req: ApprovalRequest,
) -> anyhow::Result<(bool, i64)> {
    approval_request::validate_request(&req).map_err(anyhow::Error::msg)?;
    req.commit_sha = canonical_sha(&req.commit_sha);
    let stored = req.clone();
    let (inserted, id) = svc
        .with_db(move |db| request_in(db, &stored))
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    if inserted {
        super::feed::notification(&svc.events, id);
    }
    after_request(svc, &req, inserted).await;
    Ok((inserted, id))
}

/// How long a pushed nonce can redeem its approval.
const PUSH_NONCE_TTL_MS: i64 = 24 * 60 * 60 * 1_000;
/// The push title every approval push carries.
const PUSH_TITLE: &str = "thegn approval";

/// Every configured ntfy topic must carry an `env:`/`file:` token ref that
/// resolves in this environment before a phone approval nonce may ride it.
/// Public topics and unresolved or refused refs keep ordinary push working
/// but disable phone approvals.
fn approval_push_protected(push: &thegn_core::config::PushConfig) -> bool {
    let has_resolved_token = |token: &str| {
        let token = token.trim();
        (token.starts_with("env:") || token.starts_with("file:"))
            && thegn_core::config::expand_env_ref(token).is_some()
    };
    let legacy_protected = push.topic.trim().is_empty() || has_resolved_token(&push.token);
    let sinks_protected = push
        .sinks
        .iter()
        .all(|sink| sink.topic.trim().is_empty() || has_resolved_token(&sink.token));
    legacy_protected && sinks_protected
}

/// What happens after a request is recorded (6a): when the row is new and
/// `[notifications.push]` is configured, mint a 128-bit single-use nonce,
/// store its hash bound to the request triple for 24 h, and push the TRUSTED
/// description (never the request's `reason`) plus the reply line. Best-effort
/// throughout: the request itself is already recorded.
pub(crate) async fn after_request(svc: &DaemonService, req: &ApprovalRequest, inserted: bool) {
    if !inserted {
        return;
    }
    // An unauthenticated ntfy topic is readable (and publishable) by anyone who
    // knows it, the Lead included: never put a redeemable nonce on one.
    let push = &svc.config.notifications.push;
    if !approval_push_protected(push) {
        tracing::info!(target: "thegn::approval", "approval push skipped: a push topic has no resolved secret-ref token (answer in the panel or CLI)");
        return;
    }
    let Some(provider) = thegn_svc::push::provider_for(push) else {
        return;
    };
    let mut bytes = [0u8; push_approval::NONCE_BYTES];
    if let Err(error) = getrandom::fill(&mut bytes) {
        tracing::warn!(target: "thegn::approval", %error, "approval push skipped: no OS randomness");
        return;
    }
    let nonce = push_approval::nonce_from_bytes(&bytes);
    let hash = push_approval::nonce_hash(&nonce);
    let (issue, stage, sha) = (
        req.issue_id.clone(),
        req.stage.clone(),
        req.commit_sha.clone(),
    );
    let stored = svc
        .with_db(move |db| {
            let description = crate::daemon::approval_effects::describe(db, &issue, &stage, &sha);
            // No stored payload backs this triple: never make it phone-approvable.
            if description.starts_with("unverified request") {
                return Ok(None);
            }
            let now = thegn_core::util::now_ms();
            db.put_push_nonce(
                &hash,
                &issue,
                &stage,
                &sha,
                now,
                now.saturating_add(PUSH_NONCE_TTL_MS),
            )?;
            Ok(Some(description))
        })
        .await;
    let description = match stored {
        Ok(Some(d)) => d,
        Ok(None) => {
            tracing::info!(
                target: "thegn::approval",
                issue = %req.issue_id,
                stage = %req.stage,
                "approval push skipped: unverified request"
            );
            return;
        }
        Err(error) => {
            tracing::warn!(target: "thegn::approval", %error, "approval push skipped: nonce not stored");
            return;
        }
    };
    let msg = PushMessage {
        title: PUSH_TITLE.into(),
        body: push_approval::push_body(&description, &nonce),
        priority: thegn_core::notification::Priority::Alert,
        tags: vec!["approval".into()],
    };
    // best-effort: a failed push leaves the request answerable in the panel/CLI.
    if let Err(error) = provider.publish(&msg).await {
        tracing::warn!(
            target: "thegn::approval",
            issue = %req.issue_id,
            stage = %req.stage,
            %error,
            "approval push failed"
        );
    }
}

/// Answer `approvals.resolve` (Admin; HTTP and CLI only, never MCP).
pub(crate) async fn resolve(svc: &DaemonService, req: serde_json::Value) -> JsonResult {
    let mut request: ApprovalResolve = decode(req)?;
    approval_request::validate_resolve(&request).map_err(ControlError::InvalidArgument)?;
    request.commit_sha = canonical_sha(&request.commit_sha);
    let stored = request.clone();
    svc.with_db(move |db| resolve_in(db, &stored, thegn_core::util::now_ms()))
        .await?;
    // b155: the decision is recorded; its effect (arm, start, kick) runs off
    // the request path.
    crate::daemon::approval_effects::spawn_on_resolved(request);
    encode(&approval_request::ApprovalResolvedReply { resolved: true })
}

/// Answer one pending approval by its notification id. The service adapter
/// supplies the verified device identity as `approver`.
pub(crate) async fn answer(
    svc: &DaemonService,
    req: serde_json::Value,
    approver: String,
    allowed_worktrees: Vec<String>,
) -> JsonResult {
    let answer: approval_request::ApprovalAnswer = decode(req)?;
    let stored = answer.clone();
    let ttl = ttl_secs(svc);
    let resolved = svc
        .with_db(move |db| {
            answer_in(
                db,
                &stored,
                &approver,
                &allowed_worktrees,
                thegn_core::util::now_ms(),
                ttl,
            )
        })
        .await?;
    let Some(request) = resolved else {
        return Err(ControlError::NotFound(
            "already answered or unknown approval".into(),
        ));
    };
    tracing::info!(
        target: "thegn::approval",
        notification_id = answer.notification_id,
        "approval answered from device"
    );
    crate::daemon::approval_effects::spawn_on_resolved(request.clone());
    encode(&approval_request::ApprovalAnswerReply {
        resolved: true,
        issue_id: request.issue_id,
        stage: request.stage,
    })
}

fn answer_in(
    db: &Db,
    answer: &approval_request::ApprovalAnswer,
    approver: &str,
    allowed_worktrees: &[String],
    now_ms: i64,
    ttl_secs: u64,
) -> anyhow::Result<Option<ApprovalResolve>> {
    let Some(row) = pending_with_ttl(db, now_ms, ttl_secs, MAX_LIMIT, None)?
        .into_iter()
        .find(|row| row.notification_id == answer.notification_id)
    else {
        return Ok(None);
    };
    if !worktree_listed(allowed_worktrees, &row.worktree) {
        return Ok(None);
    }
    let description =
        crate::daemon::approval_effects::describe(db, &row.issue_id, &row.stage, &row.commit_sha);
    if description.starts_with("unverified request") {
        return Ok(None);
    }
    let request = ApprovalResolve {
        issue_id: row.issue_id,
        stage: row.stage,
        commit_sha: row.commit_sha,
        decision: answer.decision,
        approver: approver.to_owned(),
    };
    resolve_in(db, &request, now_ms)?;
    Ok(Some(request))
}

/// The one form every approval key (source ref, grant, phone nonce) is built
/// from: `validate_ids` accepts either hex case, so lower-case it before any
/// key is made or matched.
fn canonical_sha(sha: &str) -> String {
    sha.to_ascii_lowercase()
}

/// True for a well-formed approval-request row; `notifications.ack` skips it.
pub(super) fn is_request_row(n: &Notification) -> bool {
    n.kind == NotificationKind::AgentAttention
        && approval_request::parse_source_ref(&n.source_ref).is_some()
}

/// The unread approval-request rows, newest first.
fn unread_requests(db: &Db) -> anyhow::Result<Vec<Notification>> {
    Ok(db
        .get_unread_notifications()?
        .into_iter()
        .filter(|n| {
            n.kind == NotificationKind::AgentAttention
                && n.source_ref.starts_with(approval_request::SOURCE_PREFIX)
        })
        .collect())
}

/// Insert the request row unless an unread one for the same source already
/// exists. Returns `(inserted, row id)`. A request answered earlier (its row
/// read) re-arms with a fresh row.
fn request_in(db: &Db, request: &ApprovalRequest) -> anyhow::Result<(bool, i64)> {
    let sha = canonical_sha(&request.commit_sha);
    let source = approval_request::source_ref(&request.issue_id, &request.stage, &sha);
    if let Some(existing) = unread_requests(db)?.into_iter().find(|n| {
        approval_request::parse_source_ref(&n.source_ref).is_some_and(|(issue, stage, commit)| {
            issue == request.issue_id && stage == request.stage && commit.eq_ignore_ascii_case(&sha)
        })
    }) {
        return Ok((false, existing.id));
    }
    let message = approval_request::request_message(&ApprovalRequest {
        commit_sha: sha,
        ..request.clone()
    });
    let worktree = request.worktree.as_deref().unwrap_or("");
    let id = db.put_notification(KIND, &source, &message, worktree)?;
    Ok((true, id))
}

/// Apply a human decision and retire every unread request row for it.
pub(super) fn resolve_in(db: &Db, request: &ApprovalResolve, now_ms: i64) -> anyhow::Result<()> {
    let sha = canonical_sha(&request.commit_sha);
    match request.decision {
        Decision::Approve => db.grant_approval(&Approval {
            issue_id: request.issue_id.clone(),
            stage: request.stage.clone(),
            commit_sha: sha.clone(),
            approver: request.approver.clone(),
            note: None,
            granted_at_ms: now_ms,
            expires_at_ms: None,
            revoked_at_ms: None,
        })?,
        Decision::Reject => {
            db.revoke_approvals(&request.issue_id, &request.stage, now_ms)?;
        }
    }
    // A decision made anywhere kills every outstanding phone nonce for it.
    db.void_push_nonces(&request.issue_id, &request.stage, &sha, now_ms)?;
    // By id rather than `mark_notification_read_by_source`: that one also
    // keys on the worktree, which the resolver does not know. The sha is
    // compared without case so a row stored before refs were canonical
    // still retires.
    for row in unread_requests(db)?.into_iter().filter(|n| {
        approval_request::parse_source_ref(&n.source_ref).is_some_and(|(i, s, c)| {
            i == request.issue_id && s == request.stage && c.eq_ignore_ascii_case(&sha)
        })
    }) {
        db.mark_notification_read(row.id)?;
    }
    Ok(())
}

/// The outstanding approval requests, newest first, at most `limit`: unread
/// request rows whose lane/stage has no approval that is Live for the
/// requested commit under `ttl_secs` (a Superseded, Expired or Revoked one
/// leaves the request pending).
pub(crate) fn pending_with_ttl(
    db: &Db,
    now_ms: i64,
    ttl_secs: u64,
    limit: usize,
    worktrees: Option<&[String]>,
) -> anyhow::Result<Vec<PendingApproval>> {
    let mut out: Vec<PendingApproval> = Vec::new();
    for row in unread_requests(db)? {
        let Some((issue_id, stage, commit_sha)) =
            approval_request::parse_source_ref(&row.source_ref)
        else {
            continue;
        };
        // Rows are newest first: a duplicate source is an older copy. Legacy
        // rows may have stored upper-case hex before request refs were canonical.
        if out.iter().any(|p| {
            p.issue_id == issue_id
                && p.stage == stage
                && p.commit_sha.eq_ignore_ascii_case(&commit_sha)
        }) {
            continue;
        }
        let latest = db.latest_approval(&issue_id, &stage)?;
        if state_for(latest.as_ref(), &commit_sha, now_ms, ttl_secs).is_live() {
            continue;
        }
        if worktrees.is_some_and(|paths| !worktree_listed(paths, &row.worktree_path)) {
            continue;
        }
        let description =
            crate::daemon::approval_effects::describe(db, &issue_id, &stage, &commit_sha);
        out.push(PendingApproval {
            issue_id,
            stage,
            commit_sha,
            worktree: row.worktree_path,
            // `created_at_ms` holds seconds (a legacy column name).
            requested_at: row.created_at_ms.saturating_mul(1_000),
            notification_id: row.id,
            message: row.message,
            description: if description.starts_with("unverified request") {
                String::new()
            } else {
                description
            },
        });
        if out.len() >= limit {
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "4babb0901f2c3d4e5f60718293a4b5c6d7e8f901";
    const OTHER: &str = "deadbeefcafe0011223344556677889900aabbcc";

    #[test]
    fn full_commit_id_accepts_only_full_hex_ids() {
        assert!(!full_commit_id("4babb09"));
        assert!(!full_commit_id(&"g".repeat(40)));
        assert!(full_commit_id(SHA));
        assert!(full_commit_id(&"a1".repeat(32)));
    }

    #[test]
    fn approval_push_requires_resolved_secret_ref_tokens() {
        use thegn_core::config::PushConfig;
        use thegn_core::config_push::PushSinkConfig;

        let public = PushConfig {
            topic: "alerts".into(),
            ..Default::default()
        };
        assert!(!approval_push_protected(&public));

        let unset = PushConfig {
            topic: "alerts".into(),
            token: "env:THEGN_APPROVAL_NONCE_TOKEN_UNSET_9081".into(),
            ..Default::default()
        };
        assert!(
            !approval_push_protected(&unset),
            "an unresolved ref must not authorize a redeemable approval nonce"
        );
        assert!(
            thegn_svc::push::provider_for(&unset).is_none(),
            "no unauthenticated provider may publish an approval nonce"
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ntfy-token");
        std::fs::write(&path, "tok\n").unwrap();
        thegn_core::fsperm::restrict_to_owner(&path).unwrap();
        let resolved = PushConfig {
            topic: "alerts".into(),
            token: format!("file:{}", path.display()),
            ..Default::default()
        };
        assert!(approval_push_protected(&resolved));

        let named_public = PushConfig {
            sinks: vec![PushSinkConfig {
                name: "phone".into(),
                kind: thegn_core::config::PushKind::Ntfy,
                topic: "alerts".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(!approval_push_protected(&named_public));
    }

    #[test]
    fn an_unreadable_stale_lane_does_not_refuse_a_matching_live_head() {
        // Newest dispatch first: a stale row whose worktree is gone, then the
        // live lane at the requested head.
        let heads = vec![Err(()), Ok(SHA.to_uppercase())];
        assert!(any_head_matches(&heads, SHA));
        assert!(any_head_matches(&heads, &format!(" {SHA} ")));
        assert!(!any_head_matches(&heads, OTHER));
        assert!(!any_head_matches(&[Err(())], SHA));
        assert!(!any_head_matches(&[], SHA));
    }

    /// A roster row for the asked lane: only a request the roster vouches for
    /// can be answered from a device.
    fn vouch(db: &Db) {
        db.put_agent_dispatch(thegn_core::issue::NewDispatch {
            issue_id: "linear:THE-1",
            worktree_path: "/wt",
            agent_name: "codex",
            stage: Some("code"),
            parent_id: None,
            session_id: None,
            artifact_path: None,
            chunk_path: None,
        })
        .unwrap();
    }

    #[test]
    fn answer_refuses_a_request_the_roster_does_not_vouch_for() {
        let db = Db::open_memory().unwrap();
        let (_, id) = ask(&db, SHA);
        let answer = approval_request::ApprovalAnswer {
            notification_id: id,
            decision: Decision::Approve,
        };
        assert!(
            answer_in(&db, &answer, "device:p1", &["/wt".into()], 2_000, 0)
                .unwrap()
                .is_none()
        );
        assert_eq!(pending_now(&db).len(), 1, "the request stays open");
        assert!(
            db.latest_approval("linear:THE-1", "code")
                .unwrap()
                .is_none()
        );
    }

    fn ask(db: &Db, sha: &str) -> (bool, i64) {
        request_in(
            db,
            &ApprovalRequest {
                issue_id: "linear:THE-1".into(),
                stage: "code".into(),
                commit_sha: sha.into(),
                worktree: Some("/wt".into()),
                reason: Some("ready".into()),
            },
        )
        .unwrap()
    }

    fn decide(db: &Db, sha: &str, decision: Decision) {
        resolve_in(
            db,
            &ApprovalResolve {
                issue_id: "linear:THE-1".into(),
                stage: "code".into(),
                commit_sha: sha.into(),
                decision,
                approver: "blake".into(),
            },
            thegn_core::util::now_ms(),
        )
        .unwrap();
    }

    fn pending_now(db: &Db) -> Vec<PendingApproval> {
        pending_with_ttl(db, thegn_core::util::now_ms(), 0, 50, None).unwrap()
    }

    #[test]
    fn rule_arm_case_equivalent_request_and_nonce_are_retired_together() {
        let db = Db::open_memory().unwrap();
        let issue = "rule:lead:start";
        let stage = "arm";
        let upper = SHA.to_ascii_uppercase();
        let (_, notification_id) = request_in(
            &db,
            &ApprovalRequest {
                issue_id: issue.into(),
                stage: stage.into(),
                commit_sha: upper.clone(),
                worktree: None,
                reason: None,
            },
        )
        .unwrap();
        db.put_push_nonce("phone", issue, stage, &upper, 100, 10_000)
            .unwrap();

        // Different hex spelling denotes the same rule/body approval.
        let (inserted, same_id) = request_in(
            &db,
            &ApprovalRequest {
                issue_id: issue.into(),
                stage: stage.into(),
                commit_sha: SHA.into(),
                worktree: None,
                reason: None,
            },
        )
        .unwrap();
        assert!(!inserted);
        assert_eq!(same_id, notification_id);

        resolve_in(
            &db,
            &ApprovalResolve {
                issue_id: issue.into(),
                stage: stage.into(),
                commit_sha: SHA.into(),
                decision: Decision::Reject,
                approver: "owner".into(),
            },
            150,
        )
        .unwrap();
        assert!(db.get_unread_notifications().unwrap().is_empty());
        assert_eq!(db.consume_push_nonce("phone", 160).unwrap(), None);
    }

    #[test]
    fn request_is_idempotent_while_unanswered() {
        let db = Db::open_memory().unwrap();
        let (first, id) = ask(&db, SHA);
        let (second, again) = ask(&db, SHA);
        assert!(first);
        assert!(!second);
        assert_eq!(id, again);
        let pending = pending_now(&db);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].notification_id, id);
        assert_eq!(pending[0].issue_id, "linear:THE-1");
        assert_eq!(pending[0].worktree, "/wt");
    }

    #[test]
    fn answer_resolves_the_named_row_with_device_approver() {
        let db = Db::open_memory().unwrap();
        vouch(&db);
        let (_, id) = ask(&db, SHA);
        let request = answer_in(
            &db,
            &approval_request::ApprovalAnswer {
                notification_id: id,
                decision: Decision::Approve,
            },
            "device:p1",
            &["/wt".into()],
            2_000,
            0,
        )
        .unwrap()
        .unwrap();
        assert_eq!(request.approver, "device:p1");
        assert_eq!(request.issue_id, "linear:THE-1");
        assert_eq!(request.stage, "code");
        assert!(pending_now(&db).is_empty());
        assert_eq!(
            db.latest_approval("linear:THE-1", "code")
                .unwrap()
                .unwrap()
                .approver,
            "device:p1"
        );
    }

    #[test]
    fn a_trailing_slash_policy_lists_and_answers_the_request() {
        let db = Db::open_memory().unwrap();
        vouch(&db);
        let (_, id) = ask(&db, SHA);
        let answer = approval_request::ApprovalAnswer {
            notification_id: id,
            decision: Decision::Approve,
        };
        let now = thegn_core::util::now_ms();
        let sibling = ["/wt2".to_string()];
        assert!(
            pending_with_ttl(&db, now, 0, 50, Some(&sibling))
                .unwrap()
                .is_empty()
        );
        assert!(
            answer_in(&db, &answer, "device:p1", &sibling, 2_000, 0)
                .unwrap()
                .is_none()
        );

        let slashed = ["/wt/".to_string()];
        let pending = pending_with_ttl(&db, now, 0, 50, Some(&slashed)).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].notification_id, id);
        assert!(
            answer_in(&db, &answer, "device:p1", &slashed, 2_000, 0)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn answer_unknown_or_answered_id_is_none() {
        let db = Db::open_memory().unwrap();
        assert!(
            answer_in(
                &db,
                &approval_request::ApprovalAnswer {
                    notification_id: 1000,
                    decision: Decision::Approve,
                },
                "device:p1",
                &["/wt".into()],
                2_000,
                0,
            )
            .unwrap()
            .is_none()
        );
        vouch(&db);
        let (_, id) = ask(&db, SHA);
        let answer = approval_request::ApprovalAnswer {
            notification_id: id,
            decision: Decision::Reject,
        };
        assert!(
            answer_in(&db, &answer, "device:p1", &["/wt".into()], 2_000, 0)
                .unwrap()
                .is_some()
        );
        assert!(
            answer_in(&db, &answer, "device:p1", &["/wt".into()], 2_001, 0)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn answer_reject_revokes_and_voids_nonces() {
        let db = Db::open_memory().unwrap();
        vouch(&db);
        // An earlier commit was approved; the phone rejects the one that followed.
        db.grant_approval(&Approval {
            issue_id: "linear:THE-1".into(),
            stage: "code".into(),
            commit_sha: "0".repeat(40),
            approver: "previous-device".into(),
            note: None,
            granted_at_ms: 1_000,
            expires_at_ms: None,
            revoked_at_ms: None,
        })
        .unwrap();
        let (_, id) = ask(&db, SHA);
        db.put_push_nonce("nonce-hash", "linear:THE-1", "code", SHA, 1_000, 10_000)
            .unwrap();
        let result = answer_in(
            &db,
            &approval_request::ApprovalAnswer {
                notification_id: id,
                decision: Decision::Reject,
            },
            "device:p1",
            &["/wt".into()],
            2_000,
            0,
        )
        .unwrap();
        assert!(result.is_some());
        assert_eq!(db.consume_push_nonce("nonce-hash", 2_001).unwrap(), None);
        assert_eq!(
            db.latest_approval("linear:THE-1", "code")
                .unwrap()
                .unwrap()
                .revoked_at_ms,
            Some(2_000)
        );
    }

    #[test]
    fn pending_excludes_a_live_approval_for_the_requested_sha() {
        let db = Db::open_memory().unwrap();
        ask(&db, SHA);
        db.grant_approval(&Approval {
            issue_id: "linear:THE-1".into(),
            stage: "code".into(),
            commit_sha: SHA.into(),
            approver: "blake".into(),
            note: None,
            granted_at_ms: thegn_core::util::now_ms(),
            expires_at_ms: None,
            revoked_at_ms: None,
        })
        .unwrap();
        assert!(pending_now(&db).is_empty());
    }

    #[test]
    fn pending_includes_a_request_whose_approval_is_superseded() {
        let db = Db::open_memory().unwrap();
        // Approved at OTHER, now asking about SHA: superseded, still pending.
        decide(&db, OTHER, Decision::Approve);
        ask(&db, SHA);
        let pending = pending_now(&db);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].commit_sha, SHA);
    }

    #[test]
    fn resolve_approve_clears_pending() {
        let db = Db::open_memory().unwrap();
        ask(&db, SHA);
        decide(&db, SHA, Decision::Approve);
        assert!(pending_now(&db).is_empty());
        let latest = db.latest_approval("linear:THE-1", "code").unwrap().unwrap();
        assert_eq!(latest.approver, "blake");
        assert_eq!(latest.revoked_at_ms, None);
    }

    #[test]
    fn resolve_reject_clears_pending_and_revokes() {
        let db = Db::open_memory().unwrap();
        decide(&db, SHA, Decision::Approve);
        ask(&db, SHA); // pending excluded: already live
        assert!(pending_now(&db).is_empty());
        decide(&db, SHA, Decision::Reject);
        let latest = db.latest_approval("linear:THE-1", "code").unwrap().unwrap();
        assert!(latest.revoked_at_ms.is_some());
        // The request row is read, so a revoked approval does not resurrect it.
        assert!(pending_now(&db).is_empty());
        // A fresh request re-arms and is pending again (revoked is not live).
        let (requested, _) = ask(&db, SHA);
        assert!(requested);
        assert_eq!(pending_now(&db).len(), 1);
    }

    #[test]
    fn resolve_matches_a_request_raised_with_an_upper_case_sha() {
        // THE-3421: an upper-case request resolved with the lower-case sha
        // (and the reverse) must retire the row and void the phone nonce.
        let db = Db::open_memory().unwrap();
        let upper = SHA.to_ascii_uppercase();
        let (_, id) = ask(&db, &upper);
        let now = thegn_core::util::now_ms();
        db.put_push_nonce("h1", "linear:THE-1", "code", SHA, now, now + 60_000)
            .unwrap();
        decide(&db, SHA, Decision::Approve);
        assert!(
            db.get_unread_notifications()
                .unwrap()
                .iter()
                .all(|n| n.id != id),
            "the request row stays unread"
        );
        assert!(db.consume_push_nonce("h1", now + 1).unwrap().is_none());

        let (_, other_id) = ask(&db, OTHER);
        db.put_push_nonce("h2", "linear:THE-1", "code", OTHER, now, now + 60_000)
            .unwrap();
        decide(&db, &OTHER.to_ascii_uppercase(), Decision::Reject);
        assert!(
            db.get_unread_notifications()
                .unwrap()
                .iter()
                .all(|n| n.id != other_id)
        );
        assert!(db.consume_push_nonce("h2", now + 1).unwrap().is_none());
    }

    #[test]
    fn resolve_retires_a_row_stored_with_an_upper_case_sha() {
        // A row written before refs were canonical still retires.
        let db = Db::open_memory().unwrap();
        let now = thegn_core::util::now_ms();
        let legacy =
            approval_request::source_ref("linear:THE-1", "code", &SHA.to_ascii_uppercase());
        let id = db.put_notification(KIND, &legacy, "old", "/wt").unwrap();
        db.put_push_nonce(
            "legacy-mixed-case",
            "linear:THE-1",
            "code",
            &SHA.to_ascii_uppercase(),
            now,
            now + 60_000,
        )
        .unwrap();
        decide(&db, SHA, Decision::Reject);
        assert!(
            db.get_unread_notifications()
                .unwrap()
                .iter()
                .all(|n| n.id != id)
        );
        assert!(
            db.consume_push_nonce("legacy-mixed-case", now + 1)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn requests_differing_only_in_sha_case_are_one_request() {
        let db = Db::open_memory().unwrap();
        let (first, id) = ask(&db, &SHA.to_ascii_uppercase());
        let (second, again) = ask(&db, SHA);
        assert!(first);
        assert!(!second);
        assert_eq!(id, again);
        assert_eq!(pending_now(&db)[0].commit_sha, SHA);
    }

    #[test]
    fn retry_reuses_a_legacy_request_with_an_upper_case_sha() {
        let db = Db::open_memory().unwrap();
        let legacy =
            approval_request::source_ref("linear:THE-1", "code", &SHA.to_ascii_uppercase());
        let id = db
            .put_notification(KIND, &legacy, "legacy request", "/wt")
            .unwrap();

        let (inserted, retried_id) = ask(&db, SHA);

        assert!(!inserted);
        assert_eq!(retried_id, id);
        assert_eq!(pending_now(&db).len(), 1);
        assert_eq!(db.get_unread_notifications().unwrap().len(), 1);
    }

    #[test]
    fn pending_deduplicates_legacy_and_canonical_sha_rows() {
        let db = Db::open_memory().unwrap();
        let legacy =
            approval_request::source_ref("linear:THE-1", "code", &SHA.to_ascii_uppercase());
        db.put_notification(KIND, &legacy, "legacy request", "/old")
            .unwrap();
        let canonical = approval_request::source_ref("linear:THE-1", "code", SHA);
        let newest = db
            .put_notification(KIND, &canonical, "canonical request", "/new")
            .unwrap();

        let pending = pending_now(&db);

        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].notification_id, newest);
    }

    #[test]
    fn pending_ignores_foreign_attention_rows_and_respects_the_limit() {
        let db = Db::open_memory().unwrap();
        db.put_notification(KIND, "api", "unrelated", "").unwrap();
        db.put_notification(KIND, "approval:garbage", "forged", "")
            .unwrap();
        ask(&db, SHA);
        ask(&db, OTHER);
        assert_eq!(pending_now(&db).len(), 2);
        assert_eq!(
            pending_with_ttl(&db, thegn_core::util::now_ms(), 0, 1, None)
                .unwrap()
                .len(),
            1
        );
    }
}
