//! Contract tests for the control API's scope enforcement — the mobile
//! companion's guarantees, proven against the real router with a recording
//! fake behind it (no sockets; `tower::ServiceExt::oneshot`).
//!
//! The load-bearing assertion shape: an under-scoped request is rejected
//! **and the API recorded zero calls** (the spec's "rejected without
//! performing the action"), not merely rejected.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures_util::future::BoxFuture;
use http_body_util::BodyExt as _;
use tower::ServiceExt;

use thegn_core::control::{RouteToHostTokenBinding, ScopeSet, TokenKind};
use thegn_core::control_wire::EventFrame;
use thegn_core::db::Db;
use thegn_core::store::LeaseRow;

use super::auth;
use super::http::{
    ControlState, dispatch_local, layout_model_matches_session, matching_layout_delta, router,
};
use super::{
    AttachKind, AttachReply, ControlApi, ControlResult, GitFileStatus, OpenSpec, PreviewFetchReply,
    PreviewFetchRequest, SessionInfo,
};

#[test]
fn session_info_without_state_deserializes() {
    let json = serde_json::json!({
        "id": "legacy",
        "program": "sh",
        "rows": 24,
        "cols": 80,
        "created_at_ms": 1,
        "attached_clients": 0,
        "final_state": "done"
    });
    let info: SessionInfo = serde_json::from_value(json).expect("legacy session row");
    assert_eq!(info.state, None);
    assert!(!info.agent);
    assert_eq!(info.final_state.as_deref(), Some("done"));

    let json = serde_json::to_value(SessionInfo::default()).expect("default session row");
    assert!(json.get("state").is_none());
    assert!(json.get("agent").is_none());
}

/// Records every trait call; returns minimal canned data.
#[derive(Default)]
pub(super) struct FakeApi {
    calls: Mutex<Vec<String>>,
    facts: Mutex<HashMap<String, super::SessionFacts>>,
    wait_timeouts: Mutex<Vec<Option<i64>>>,
    active_attachments: Mutex<usize>,
    active_layout_admissions: Mutex<usize>,
    layout_admission_ids: Mutex<std::collections::HashMap<(String, String), u64>>,
    next_layout_admission: std::sync::atomic::AtomicU64,
    issue_filters: Mutex<Vec<thegn_core::issue::IssueFilter>>,
    issue_patches: Mutex<Vec<thegn_core::issue::IssuePatch>>,
    fail_issues_list_with_resource_exhausted: std::sync::atomic::AtomicBool,
    fail_send_input: std::sync::atomic::AtomicBool,
    fail_send_input_internal: std::sync::atomic::AtomicBool,
    hold_send_input: std::sync::atomic::AtomicBool,
    send_input_started: tokio::sync::Notify,
    release_send_input: tokio::sync::Notify,
    reject_confined_input: std::sync::atomic::AtomicBool,
    pub(super) keep_attach_open: std::sync::atomic::AtomicBool,
    hold_attach: std::sync::atomic::AtomicBool,
    attach_started: tokio::sync::Notify,
    release_attach: tokio::sync::Notify,
    suppress_pairing_frames: std::sync::atomic::AtomicBool,
    attach_sender: Mutex<Option<tokio::sync::mpsc::Sender<super::EventFrame>>>,
    events: std::sync::OnceLock<tokio::sync::broadcast::Sender<Arc<EventFrame>>>,
    /// What `list_sessions` answers (empty by default).
    sessions: Mutex<Vec<SessionInfo>>,
    /// Canned `overview.get` reply; absent keeps the trait's 501 behavior.
    overview: Mutex<Option<serde_json::Value>>,
    /// Every overview request body, in call order.
    overview_bodies: Mutex<Vec<serde_json::Value>>,
    semantic_model: Mutex<Option<super::SessionModel>>,
    /// Every `split` spec, in call order.
    split_specs: Mutex<Vec<OpenSpec>>,
    next_attachment: std::sync::atomic::AtomicU64,
    current_attachments: Mutex<std::collections::HashMap<(String, String), u64>>,
    attachment_senders:
        Mutex<std::collections::HashMap<u64, tokio::sync::mpsc::Sender<EventFrame>>>,
    /// Every daemon subscription id `attach` / `detach` saw (THE-3213).
    attached_ids: Mutex<Vec<String>>,
    detached_ids: Mutex<Vec<String>>,
}

impl FakeApi {
    fn record(&self, call: &str) {
        self.calls.lock().unwrap().push(call.to_string());
    }
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    fn publish(&self, frame: EventFrame) {
        if let Some(events) = self.events.get() {
            let _ = events.send(Arc::new(frame));
        }
    }
    fn event_receivers(&self) -> usize {
        self.events
            .get()
            .map_or(0, |events| events.receiver_count())
    }
}

impl ControlApi for FakeApi {
    fn session_facts<'a>(
        &'a self,
        session: &'a str,
    ) -> BoxFuture<'a, ControlResult<super::SessionFacts>> {
        self.record(&format!("session_facts:{session}"));
        let facts = self.facts.lock().unwrap().get(session).cloned();
        Box::pin(async move { facts.ok_or_else(|| super::ControlError::NotFound(session.into())) })
    }

    fn session_model<'a>(
        &'a self,
        _ctx: &'a super::auth::AuthCtx,
        session: &'a str,
    ) -> BoxFuture<'a, ControlResult<super::SessionModel>> {
        self.record(&format!("session_model:{session}"));
        let model = self.semantic_model.lock().unwrap().clone();
        Box::pin(
            async move { model.ok_or(super::ControlError::Unimplemented("test session model")) },
        )
    }

    fn apply_layout<'a>(
        &'a self,
        _ctx: &'a super::auth::AuthCtx,
        request: thegn_core::control_wire::ApplyLayoutRequest,
    ) -> BoxFuture<'a, ControlResult<super::LayoutApplyReply>> {
        self.record(&format!("apply_layout:{}", request.session_id));
        Box::pin(async { Err(super::ControlError::Unimplemented("test layout apply")) })
    }

    fn issues_list<'a>(
        &'a self,
        filter: &'a thegn_core::issue::IssueFilter,
        repo: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<super::IssueListing>> {
        self.issue_filters.lock().unwrap().push(filter.clone());
        self.record(&repo.map_or_else(
            || "issues_list".to_string(),
            |repo| format!("issues_list:repo={repo}"),
        ));
        Box::pin(async {
            if self
                .fail_issues_list_with_resource_exhausted
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                Err(super::ControlError::ResourceExhausted(
                    "recording issue fixture queue is full".into(),
                ))
            } else {
                Err(super::ControlError::Unimplemented(
                    "recording issue fixture",
                ))
            }
        })
    }

    fn issues_get<'a>(
        &'a self,
        id: &'a str,
        repo: Option<&'a str>,
        account: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<thegn_core::issue::IssueDetail>> {
        let mut call = repo.map_or_else(
            || format!("issues_get:{id}"),
            |repo| format!("issues_get:{id}:repo={repo}"),
        );
        if let Some(account) = account {
            write!(call, ":account={account}").expect("writing to String cannot fail");
        }
        self.record(&call);
        Box::pin(async {
            Err(super::ControlError::Unimplemented(
                "recording issue fixture",
            ))
        })
    }

    fn issues_create<'a>(
        &'a self,
        draft: &'a thegn_core::issue::IssueDraft,
        repo: Option<&'a str>,
        account: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<thegn_core::issue::Issue>> {
        self.record(&format!(
            "issues_create:{}:repo={}:account={}",
            draft.title,
            repo.unwrap_or(""),
            account.unwrap_or("")
        ));
        Box::pin(async {
            Err(super::ControlError::Unimplemented(
                "recording issue fixture",
            ))
        })
    }

    fn issues_create_confined<'a>(
        &'a self,
        draft: &'a thegn_core::issue::IssueDraft,
        _repo: Option<&'a str>,
        _account: Option<&'a str>,
        caller: super::LeadCaller,
    ) -> BoxFuture<'a, ControlResult<thegn_core::issue::Issue>> {
        self.record(&format!(
            "issues_create_confined:{}:{}",
            draft.title, caller.label
        ));
        Box::pin(async {
            Err(super::ControlError::Unimplemented(
                "recording confined issue fixture",
            ))
        })
    }

    fn issues_update<'a>(
        &'a self,
        id: &'a str,
        patch: &'a thegn_core::issue::IssuePatch,
        repo: Option<&'a str>,
        account: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<thegn_core::issue::Issue>> {
        self.issue_patches.lock().unwrap().push(patch.clone());
        let mut call = repo.map_or_else(
            || format!("issues_update:{id}"),
            |repo| format!("issues_update:{id}:repo={repo}"),
        );
        if let Some(account) = account {
            write!(call, ":account={account}").expect("writing to String cannot fail");
        }
        if let Some(title) = patch.title.as_deref() {
            write!(call, ":title={title}").expect("writing to String cannot fail");
        }
        self.record(&call);
        Box::pin(async {
            Err(super::ControlError::Unimplemented(
                "recording issue fixture",
            ))
        })
    }

    fn issues_comment<'a>(
        &'a self,
        id: &'a str,
        body: &'a str,
        repo: Option<&'a str>,
        account: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        let mut call = repo.map_or_else(
            || format!("issues_comment:{id}"),
            |repo| format!("issues_comment:{id}:repo={repo}"),
        );
        if let Some(account) = account {
            write!(call, ":account={account}").expect("writing to String cannot fail");
        }
        write!(call, ":body={body}").expect("writing to String cannot fail");
        self.record(&call);
        Box::pin(async {
            Err(super::ControlError::Unimplemented(
                "recording issue fixture",
            ))
        })
    }

    fn issues_comment_confined<'a>(
        &'a self,
        id: &'a str,
        _body: &'a str,
        _repo: Option<&'a str>,
        _account: Option<&'a str>,
        caller: super::LeadCaller,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.record(&format!("issues_comment_confined:{id}:{}", caller.label));
        Box::pin(async { Ok(()) })
    }

    fn list_sessions(&self) -> BoxFuture<'_, ControlResult<Vec<SessionInfo>>> {
        self.record("list_sessions");
        let sessions = self.sessions.lock().unwrap().clone();
        Box::pin(async move { Ok(sessions) })
    }
    fn overview_get(
        &self,
        request: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        self.overview_bodies.lock().unwrap().push(request);
        let overview = self.overview.lock().unwrap().clone();
        Box::pin(async move {
            overview.ok_or(super::ControlError::Unimplemented("overview.get"))
        })
    }
    fn split<'a>(
        &'a self,
        session: &'a str,
        _dir: super::SplitDir,
        spec: OpenSpec,
    ) -> BoxFuture<'a, ControlResult<SessionInfo>> {
        self.record(&format!("split:{session}"));
        self.split_specs.lock().unwrap().push(spec);
        Box::pin(async {
            Ok(SessionInfo {
                id: "s2".into(),
                ..Default::default()
            })
        })
    }
    fn wait<'a>(
        &'a self,
        _session: &'a str,
        cond: super::WaitCondition,
        timeout_ms: Option<i64>,
    ) -> BoxFuture<'a, ControlResult<super::WaitOutcome>> {
        self.record(&format!("wait:{cond:?}"));
        self.wait_timeouts.lock().unwrap().push(timeout_ms);
        Box::pin(async {
            Ok(super::WaitOutcome {
                matched: true,
                condition: "exited".into(),
                exit_code: None,
            })
        })
    }
    fn shared_layout<'a>(
        &'a self,
        _ctx: &'a super::auth::AuthCtx,
        session: &'a str,
    ) -> BoxFuture<'a, ControlResult<super::LayoutSnapshot>> {
        self.record(&format!("shared_layout:{session}"));
        Box::pin(async move {
            Ok(super::LayoutSnapshot {
                binding: super::LayoutBinding {
                    session_id: session.to_owned(),
                    workspace: "/w".into(),
                    owner: "owner".into(),
                    epoch: "epoch".into(),
                },
                sequence: 0,
                panes: vec![session.to_owned()],
            })
        })
    }
    fn apply_shared_layout<'a>(
        &'a self,
        _ctx: &'a super::auth::AuthCtx,
        update: super::LayoutUpdate,
    ) -> BoxFuture<'a, ControlResult<super::LayoutSnapshot>> {
        self.record(&format!("apply_shared_layout:{}", update.session_id));
        Box::pin(async move {
            Ok(super::LayoutSnapshot {
                binding: super::LayoutBinding {
                    session_id: update.session_id,
                    workspace: "/w".into(),
                    owner: "owner".into(),
                    epoch: update.expected_epoch,
                },
                sequence: update.expected_sequence + 1,
                panes: update.panes,
            })
        })
    }
    fn fleet_list(&self) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        self.record("fleet_list");
        Box::pin(async {
            Ok(serde_json::json!({
                "generated_ms": 42,
                "view": { "rows": [{ "provider": "fly" }] },
                "cost": {},
            }))
        })
    }
    fn env_status<'a>(
        &'a self,
        worktree: &'a str,
    ) -> BoxFuture<'a, ControlResult<serde_json::Value>> {
        self.record(&format!("env_status:{worktree}"));
        Box::pin(async {
            Ok(serde_json::json!({
                "sandbox_id": "sb1",
                "health": { "level": "ok" },
            }))
        })
    }
    fn record_session<'a>(
        &'a self,
        session: &'a str,
        spec: super::RecordSpec,
    ) -> BoxFuture<'a, ControlResult<super::RecordStatus>> {
        self.record(&format!("record_session:{session}:{spec:?}"));
        let result = if session == "missing" {
            Err(super::ControlError::NotFound(session.to_string()))
        } else {
            Ok(super::RecordStatus {
                recording: matches!(spec, super::RecordSpec::Start),
                path: Some("/tmp/session.cast".into()),
                bytes: 17,
                capped: false,
                truncated: None,
                dropped_bytes: 0,
                stopping: false,
            })
        };
        Box::pin(async move { result })
    }
    fn agent_sessions<'a>(
        &'a self,
        worktree: Option<&'a str>,
        harness: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<Vec<thegn_core::harness::SessionRecord>>> {
        self.record(&format!("agent_sessions:{worktree:?}:{harness:?}"));
        let result = if harness == Some("missing") {
            Err(super::ControlError::NotFound("harness".into()))
        } else {
            Ok(vec![thegn_core::harness::SessionRecord {
                harness: "claude".into(),
                id: "native-1".into(),
                worktree: Some("/w".into()),
                mtime: 7,
                summary: "task".into(),
                unlinked: false,
            }])
        };
        Box::pin(async move { result })
    }
    fn worktree_create(
        &self,
        req: super::WorktreeCreateReq,
    ) -> BoxFuture<'_, ControlResult<super::WorktreeInfo>> {
        self.record(&format!(
            "worktree_create:{:?}:{:?}:{:?}",
            req.repo, req.issue, req.branch
        ));
        let result = if req.branch.as_deref() == Some("missing") {
            Err(super::ControlError::NotFound("branch".into()))
        } else {
            Ok(super::WorktreeInfo {
                path: "/w/new".into(),
                branch: req.branch.unwrap_or_else(|| "feature-x".into()),
                repo_root: "/r".into(),
                location: String::new(),
                created_at: 9,
            })
        };
        Box::pin(async move { result })
    }
    fn list_worktrees(&self) -> BoxFuture<'_, ControlResult<Vec<super::WorktreeInfo>>> {
        self.record("list_worktrees");
        Box::pin(async {
            Ok(vec![super::WorktreeInfo {
                path: "/w".into(),
                branch: "main".into(),
                repo_root: "/r".into(),
                location: String::new(),
                created_at: 0,
            }])
        })
    }
    fn folder_assign(&self, req: super::FolderAssignReq) -> BoxFuture<'_, ControlResult<()>> {
        self.record(&format!("folder_assign:{}:{:?}", req.worktree, req.folder));
        Box::pin(async { Ok(()) })
    }
    fn worktree_sandbox_profile(
        &self,
        query: super::SandboxProfileQuery,
    ) -> BoxFuture<'_, ControlResult<super::SandboxProfileReply>> {
        self.record(&format!("sandbox_profile:{}", query.worktree));
        Box::pin(async move {
            Ok(super::SandboxProfileReply {
                worktree: query.worktree,
                profile: None,
            })
        })
    }
    fn set_worktree_sandbox_profile(
        &self,
        req: super::SandboxProfileSetReq,
    ) -> BoxFuture<'_, ControlResult<super::SandboxProfileReply>> {
        self.record(&format!(
            "sandbox_profile_set:{}:{:?}",
            req.worktree, req.profile
        ));
        Box::pin(async move {
            Ok(super::SandboxProfileReply {
                worktree: req.worktree,
                profile: req.profile,
            })
        })
    }
    fn zone_list(
        &self,
        req: super::ZoneListReq,
    ) -> BoxFuture<'_, ControlResult<super::ZoneListReply>> {
        self.record(&format!("zone_list:{:?}", req.repo));
        Box::pin(async {
            Ok(super::ZoneListReply {
                zones: vec!["dev".into()],
                current: Some("dev".into()),
            })
        })
    }
    fn zone_assign(
        &self,
        req: super::ZoneAssignReq,
    ) -> BoxFuture<'_, ControlResult<super::ZoneAssignReply>> {
        self.record(&format!("zone_assign:{}:{:?}", req.repo, req.zone));
        Box::pin(async move {
            Ok(super::ZoneAssignReply {
                repo: req.repo,
                zone: req.zone,
            })
        })
    }
    fn list_skills(&self) -> BoxFuture<'_, ControlResult<super::SkillsList>> {
        self.record("list_skills");
        Box::pin(async {
            Ok(super::SkillsList {
                skills: vec![super::SkillInfo {
                    name: "mq".into(),
                    description: "merge queue".into(),
                    harnesses: vec!["claude".into()],
                    gate: "merge_queue".into(),
                    when: vec!["explicit".into()],
                    source: thegn_core::skills::SkillSource::embedded(
                        "extensions/skills/mq/SKILL.md",
                    ),
                }],
                diagnostics: vec![],
            })
        })
    }
    fn open_confined(
        &self,
        _spec: OpenSpec,
        caller: super::LeadCaller,
    ) -> BoxFuture<'_, ControlResult<SessionInfo>> {
        self.record(&format!("open_confined:{}", caller.label));
        Box::pin(async {
            Ok(SessionInfo {
                id: "s2".into(),
                program: "coder".into(),
                rows: 24,
                cols: 80,
                ..Default::default()
            })
        })
    }
    fn open(&self, _spec: OpenSpec) -> BoxFuture<'_, ControlResult<SessionInfo>> {
        self.record("open");
        Box::pin(async {
            Ok(SessionInfo {
                id: "s1".into(),
                worktree: None,
                program: "sh".into(),
                cwd: None,
                rows: 24,
                cols: 80,
                created_at_ms: 0,
                attached_clients: 0,
                lease_expires_at: None,
                pid: None,
                ..Default::default()
            })
        })
    }
    fn attach<'a>(
        &'a self,
        client_id: &'a str,
        session: &'a str,
        _kind: AttachKind,
        _rows: u16,
        _cols: u16,
        _history: bool,
    ) -> BoxFuture<'a, ControlResult<AttachReply>> {
        Box::pin(async move {
            if self.hold_attach.load(std::sync::atomic::Ordering::Relaxed) {
                self.attach_started.notify_one();
                self.release_attach.notified().await;
            }
            self.record("attach");
            self.attached_ids.lock().unwrap().push(client_id.to_owned());
            *self.active_attachments.lock().unwrap() += 1;
            let attachment_id = self
                .next_attachment
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1;
            let previous = self
                .current_attachments
                .lock()
                .unwrap()
                .insert((session.to_string(), client_id.to_string()), attachment_id);
            if let Some(previous) = previous {
                self.attachment_senders.lock().unwrap().remove(&previous);
            }
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            if self
                .keep_attach_open
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                *self.attach_sender.lock().unwrap() = Some(tx.clone());
            }
            self.attachment_senders
                .lock()
                .unwrap()
                .insert(attachment_id, tx);
            Ok(AttachReply {
                attachment_id,
                snapshot: EventFrame::PaneSnapshot {
                    session: "s1".into(),
                    seq: 0,
                    cols: 80,
                    rows: 24,
                    bytes: vec![],
                },
                frames: rx,
            })
        })
    }
    fn admit_layout<'a>(
        &'a self,
        _ctx: &'a super::auth::AuthCtx,
        client_id: &'a str,
        session: &'a str,
    ) -> BoxFuture<'a, ControlResult<u64>> {
        self.record(&format!("admit_layout:{client_id}:{session}"));
        let admission_id = self
            .next_layout_admission
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        self.layout_admission_ids
            .lock()
            .unwrap()
            .insert((session.to_owned(), client_id.to_owned()), admission_id);
        let active = self.layout_admission_ids.lock().unwrap().len();
        *self.active_layout_admissions.lock().unwrap() = active;
        Box::pin(async move { Ok(admission_id) })
    }
    fn release_layout<'a>(
        &'a self,
        _ctx: &'a super::auth::AuthCtx,
        client_id: &'a str,
        session: &'a str,
        admission_id: u64,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.record(&format!("release_layout:{client_id}:{session}"));
        let key = (session.to_owned(), client_id.to_owned());
        let mut current = self.layout_admission_ids.lock().unwrap();
        if current.get(&key) == Some(&admission_id) {
            current.remove(&key);
            let mut admissions = self.active_layout_admissions.lock().unwrap();
            *admissions = admissions.saturating_sub(1);
        }
        Box::pin(async { Ok(()) })
    }
    fn detach<'a>(
        &'a self,
        client_id: &'a str,
        _session: &'a str,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.record("detach");
        self.detached_ids.lock().unwrap().push(client_id.to_owned());
        let mut attachments = self.active_attachments.lock().unwrap();
        *attachments = attachments.saturating_sub(1);
        Box::pin(async { Ok(()) })
    }
    fn detach_attachment<'a>(
        &'a self,
        client_id: &'a str,
        session: &'a str,
        attachment_id: u64,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.record(&format!(
            "detach_attachment:{client_id}:{session}:{attachment_id}"
        ));
        self.detached_ids.lock().unwrap().push(client_id.to_owned());
        let mut current = self.current_attachments.lock().unwrap();
        if current.get(&(session.to_string(), client_id.to_string())) == Some(&attachment_id) {
            current.remove(&(session.to_string(), client_id.to_string()));
        }
        Box::pin(async { Ok(()) })
    }
    fn send_input<'a>(
        &'a self,
        _session: &'a str,
        _bytes: Vec<u8>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.record("send_input");
        Box::pin(async move {
            self.send_input_started.notify_one();
            if self
                .hold_send_input
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                self.release_send_input.notified().await;
            }
            if self
                .fail_send_input_internal
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                Err(super::ControlError::Internal(anyhow::anyhow!(
                    "internal input write failed"
                )))
            } else if self
                .fail_send_input
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                Err(super::ControlError::ResourceExhausted(
                    "input queue is full".into(),
                ))
            } else {
                Ok(())
            }
        })
    }
    fn lead_input_precheck<'a>(
        &'a self,
        session: &'a str,
        caller: super::LeadCaller,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.record(&format!("lead_input_precheck:{}:{session}", caller.label));
        let reject = self
            .reject_confined_input
            .load(std::sync::atomic::Ordering::Relaxed);
        Box::pin(async move {
            if reject {
                Err(super::ControlError::FailedPrecondition(
                    "session is not Lead-owned".into(),
                ))
            } else {
                Ok(())
            }
        })
    }
    fn send_input_confined<'a>(
        &'a self,
        session: &'a str,
        bytes: Vec<u8>,
        caller: super::LeadCaller,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.record(&format!(
            "send_input_confined:{}:{session}:{}",
            caller.label,
            String::from_utf8_lossy(&bytes).escape_debug()
        ));
        let reject = self
            .reject_confined_input
            .load(std::sync::atomic::Ordering::Relaxed);
        Box::pin(async move {
            if reject {
                Err(super::ControlError::FailedPrecondition(
                    "session is not Lead-owned".into(),
                ))
            } else {
                Ok(())
            }
        })
    }
    fn resize<'a>(
        &'a self,
        _session: &'a str,
        _rows: u16,
        _cols: u16,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.record("resize");
        Box::pin(async { Ok(()) })
    }
    fn snapshot<'a>(&'a self, _session: &'a str) -> BoxFuture<'a, ControlResult<EventFrame>> {
        self.record("snapshot");
        Box::pin(async {
            Ok(EventFrame::PaneSnapshot {
                session: "s1".into(),
                seq: 0,
                cols: 80,
                rows: 24,
                bytes: format!("\x1b[2Jcode {SNAPSHOT_SECRET}.").into_bytes(),
            })
        })
    }
    fn kill<'a>(&'a self, _session: &'a str) -> BoxFuture<'a, ControlResult<()>> {
        self.record("kill");
        Box::pin(async { Ok(()) })
    }
    fn open_worktree<'a>(
        &'a self,
        _repo: &'a str,
        _branch: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.record("open_worktree");
        Box::pin(async { Ok(()) })
    }
    fn preview_fetch(
        &self,
        req: PreviewFetchRequest,
    ) -> BoxFuture<'_, ControlResult<PreviewFetchReply>> {
        self.record("preview_fetch");
        Box::pin(async move {
            Ok(PreviewFetchReply {
                url: req.url,
                status: 200,
                content_type: Some("text/plain".into()),
                body: "ok".into(),
                truncated: false,
                console_errors: Vec::new(),
                diagnostics_source: "unavailable".into(),
            })
        })
    }
    fn git_status<'a>(
        &'a self,
        _worktree: &'a str,
    ) -> BoxFuture<'a, ControlResult<Vec<GitFileStatus>>> {
        self.record("git_status");
        Box::pin(async { Ok(vec![]) })
    }
    fn git_stage<'a>(
        &'a self,
        _worktree: &'a str,
        _paths: &'a [String],
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.record("git_stage");
        Box::pin(async { Ok(()) })
    }
    fn git_commit<'a>(
        &'a self,
        _worktree: &'a str,
        _message: &'a str,
    ) -> BoxFuture<'a, ControlResult<String>> {
        self.record("git_commit");
        Box::pin(async { Ok("abc123".into()) })
    }
    fn merge_add<'a>(&'a self, _worktree: &'a str) -> BoxFuture<'a, ControlResult<String>> {
        self.record("merge_add");
        Box::pin(async { Ok("queued feature-x".into()) })
    }
    fn merge_clear<'a>(&'a self, _worktree: &'a str) -> BoxFuture<'a, ControlResult<usize>> {
        self.record("merge_clear");
        Box::pin(async { Ok(0) })
    }
    fn merge_list<'a>(
        &'a self,
        _worktree: &'a str,
    ) -> BoxFuture<'a, ControlResult<Vec<thegn_core::db::MergeQueueRow>>> {
        self.record("merge_list");
        Box::pin(async { Ok(vec![]) })
    }
    fn pr_status(&self) -> BoxFuture<'_, ControlResult<Vec<super::PrStatusRow>>> {
        self.record("pr_status");
        Box::pin(async {
            Ok(vec![super::PrStatusRow {
                worktree: "/w".into(),
                branch: "feature-x".into(),
                number: 42,
                title: "a change".into(),
                state: "OPEN".into(),
                url: "https://forge/pr/42".into(),
                is_draft: false,
                fetched_at: 1,
            }])
        })
    }
    fn mcp_proxy_status(&self) -> BoxFuture<'_, ControlResult<super::McpProxyStatus>> {
        self.record("mcp_proxy_status");
        Box::pin(async {
            Ok(super::McpProxyStatus {
                enabled: true,
                daemon_owned: true,
                upstreams: Vec::new(),
            })
        })
    }
    fn mcp_proxy_reload(&self) -> BoxFuture<'_, ControlResult<super::McpProxyReloadReport>> {
        self.record("mcp_proxy_reload");
        Box::pin(async {
            Ok(super::McpProxyReloadReport {
                actions: Vec::new(),
                tools_changed: false,
            })
        })
    }
    fn notify_push(&self, _note: super::PushedNote) -> BoxFuture<'_, ControlResult<i64>> {
        self.record("notify_push");
        Box::pin(async { Ok(7) })
    }
    fn automations_list(&self) -> BoxFuture<'_, ControlResult<Vec<super::AutomationRuleInfo>>> {
        self.record("automations_list");
        Box::pin(async {
            Ok(vec![super::AutomationRuleInfo {
                name: "green".into(),
                enabled: true,
                trusted_layer: "user".into(),
                event: "notification".into(),
                action: "notify.push".into(),
                inert_reason: None,
                recent_outcome: Some("succeeded".into()),
            }])
        })
    }
    fn automations_test(
        &self,
        request: super::AutomationTestRequest,
    ) -> BoxFuture<'_, ControlResult<super::AutomationTestReply>> {
        self.record("automations_test");
        Box::pin(async move {
            Ok(super::AutomationTestReply {
                rule: request.rule,
                decisions: serde_json::json!([{"outcome": "matched"}]),
                executed: false,
            })
        })
    }
    fn tools_run(
        &self,
        _request: super::ToolRunRequest,
    ) -> BoxFuture<'_, ControlResult<SessionInfo>> {
        self.record("tools_run");
        Box::pin(async {
            Ok(SessionInfo {
                id: "tool-session".into(),
                program: "trusted-tool".into(),
                rows: 24,
                cols: 80,
                ..Default::default()
            })
        })
    }
    fn lease_status(&self) -> BoxFuture<'_, ControlResult<Vec<LeaseRow>>> {
        self.record("lease_status");
        Box::pin(async { Ok(vec![]) })
    }
    fn publish_pairing(
        &self,
        pairing_id: &str,
        label: &str,
        scope: &str,
        state: thegn_core::control_wire::PairingState,
    ) {
        self.record(&format!("publish_pairing:{state:?}"));
        if !self
            .suppress_pairing_frames
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            self.publish(EventFrame::Pairing {
                pairing_id: pairing_id.into(),
                label: label.into(),
                scope: scope.into(),
                state,
            });
        }
    }
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Arc<EventFrame>> {
        self.events
            .get_or_init(|| tokio::sync::broadcast::channel(8).0)
            .subscribe()
    }
    fn shutdown(&self) -> BoxFuture<'_, ()> {
        self.record("shutdown");
        Box::pin(async {})
    }

    fn dispatches_list(
        &self,
        before: Option<i64>,
        limit: usize,
    ) -> BoxFuture<'_, ControlResult<super::DispatchPage>> {
        self.record(&format!("dispatches_list:before={before:?}:limit={limit}"));
        Box::pin(async { Ok(super::DispatchPage::default()) })
    }

    fn dispatch_put(
        &self,
        req: super::DispatchPutReq,
    ) -> BoxFuture<'_, ControlResult<thegn_core::issue::AgentDispatch>> {
        self.record(&format!(
            "dispatch_put:{}:{}:{}:{:?}",
            req.issue_id, req.worktree_path, req.agent_name, req.lead
        ));
        Box::pin(async {
            Err(super::ControlError::Unimplemented(
                "recording dispatch fixture",
            ))
        })
    }

    fn dispatch_put_confined(
        &self,
        req: super::DispatchPutReq,
        _caller: super::LeadCaller,
    ) -> BoxFuture<'_, ControlResult<thegn_core::issue::AgentDispatch>> {
        self.dispatch_put(req)
    }

    fn dispatch_set_status(
        &self,
        id: i64,
        status: thegn_core::issue::AgentDispatchStatus,
    ) -> BoxFuture<'_, ControlResult<()>> {
        self.record(&format!("dispatch_set_status:{id}:{}", status.as_str()));
        Box::pin(async { Ok(()) })
    }

    fn dispatch_set_status_led(
        &self,
        id: i64,
        status: thegn_core::issue::AgentDispatchStatus,
        lead: super::DispatchLeadReq,
    ) -> BoxFuture<'_, ControlResult<()>> {
        self.record(&format!(
            "dispatch_set_status_led:{id}:{}:{}:{}:{:?}",
            status.as_str(),
            lead.lease,
            lead.owner,
            lead.lease_gen
        ));
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn issues_list_http_decodes_team_state_and_label_filters_with_cursor() {
    let r = rig(false);
    let read = token(&r, "read");
    let request = Request::builder()
        .method("GET")
        .uri(concat!(
            "/v1/issues?state=todo&limit=2&project=project-1&query=needle&",
            "team=THE&label=Dogfood,triage&cursor=page-2"
        ))
        .header("authorization", format!("Bearer {read}"))
        .body(Body::empty())
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
    let filters = r.api.issue_filters.lock().unwrap();
    assert_eq!(filters.len(), 1);
    assert_eq!(filters[0].statuses, [thegn_core::issue::IssueStatus::Todo]);
    assert_eq!(filters[0].limit, 2);
    assert_eq!(filters[0].project_id.as_deref(), Some("project-1"));
    assert_eq!(filters[0].query.as_deref(), Some("needle"));
    assert_eq!(filters[0].team.as_deref(), Some("THE"));
    assert_eq!(
        filters[0].labels,
        vec!["Dogfood".to_string(), "triage".to_string()]
    );
    assert_eq!(filters[0].cursor.as_deref(), Some("page-2"));
}

#[tokio::test]
async fn issues_list_http_query_rejections_use_the_control_bad_request_envelope() {
    let r = rig(false);
    let read = token(&r, "read");
    for query in [
        "unknown=value",
        "limit=abc",
        "cursor=",
        "state=todo&status=backlog",
        "label=Dogfood,,triage",
    ] {
        let request = Request::builder()
            .method("GET")
            .uri(format!("/v1/issues?{query}"))
            .header("authorization", format!("Bearer {read}"))
            .body(Body::empty())
            .unwrap();
        let response = router(r.state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], "bad_request", "{query}");
    }
    assert!(r.api.calls().is_empty());
}

pub(super) struct Rig {
    pub(super) api: Arc<FakeApi>,
    pub(super) state: ControlState,
    pub(super) db: Arc<Mutex<Db>>,
}

pub(super) fn rig(local_admin: bool) -> Rig {
    let api = Arc::new(FakeApi::default());
    let db = Arc::new(Mutex::new(Db::open_memory().unwrap()));
    let state = ControlState {
        api: api.clone(),
        store: db.clone(),
        shutdown: tokio_util::sync::CancellationToken::new(),
        local_admin,
        daemon_euid: Some(1000),
        require_approval: false,
        server_label: "test thegn".into(),
        cors_origins: Vec::new(),
        event_streams: Default::default(),
        input_idempotency: Default::default(),
        lead_listener: false,
        lead_token_ttl_secs: 0,
        device_token_idle_secs: 0,
        device_token_max_secs: 0,
    };
    Rig { api, state, db }
}

#[tokio::test]
async fn generic_issue_writes_dispatch_account_and_repo_query_params() {
    let rig = rig(true);
    for (cap, params) in [
        (
            "issues.comment",
            serde_json::json!({"id":"linear:THE-1","account":"a","repo":"/repo-a","body":"x"}),
        ),
        (
            "issues.update",
            serde_json::json!({"id":"linear:THE-1","account":"a","repo":"/repo-a","title":"x"}),
        ),
    ] {
        let params = params.as_object().expect("object params").clone();
        let (method, path, body) = super::routes::build_call(cap, params).expect("route params");
        let (_status, _value) = dispatch_local(rig.state.clone(), cap, method, &path, body).await;
    }
    assert_eq!(
        rig.api.calls(),
        vec![
            "issues_comment:linear:THE-1:repo=/repo-a:account=a:body=x",
            "issues_update:linear:THE-1:repo=/repo-a:account=a:title=x",
        ]
    );
}

struct FixtureLinearApi {
    backend: crate::issue::linear::LinearBackend,
}

impl ControlApi for FixtureLinearApi {
    fn list_sessions(&self) -> BoxFuture<'_, ControlResult<Vec<SessionInfo>>> {
        panic!("unexpected list_sessions")
    }
    fn open(&self, _spec: OpenSpec) -> BoxFuture<'_, ControlResult<SessionInfo>> {
        panic!("unexpected open")
    }
    fn attach<'a>(
        &'a self,
        _client_id: &'a str,
        _session: &'a str,
        _kind: AttachKind,
        _rows: u16,
        _cols: u16,
        _history: bool,
    ) -> BoxFuture<'a, ControlResult<AttachReply>> {
        panic!("unexpected attach")
    }
    fn detach<'a>(
        &'a self,
        _client_id: &'a str,
        _session: &'a str,
    ) -> BoxFuture<'a, ControlResult<()>> {
        panic!("unexpected detach")
    }
    fn detach_attachment<'a>(
        &'a self,
        _client_id: &'a str,
        _session: &'a str,
        _attachment_id: u64,
    ) -> BoxFuture<'a, ControlResult<()>> {
        panic!("unexpected detach_attachment")
    }
    fn send_input<'a>(
        &'a self,
        _session: &'a str,
        _bytes: Vec<u8>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        panic!("unexpected send_input")
    }
    fn resize<'a>(
        &'a self,
        _session: &'a str,
        _rows: u16,
        _cols: u16,
    ) -> BoxFuture<'a, ControlResult<()>> {
        panic!("unexpected resize")
    }
    fn snapshot<'a>(&'a self, _session: &'a str) -> BoxFuture<'a, ControlResult<EventFrame>> {
        panic!("unexpected snapshot")
    }
    fn kill<'a>(&'a self, _session: &'a str) -> BoxFuture<'a, ControlResult<()>> {
        panic!("unexpected kill")
    }
    fn open_worktree<'a>(
        &'a self,
        _repo: &'a str,
        _branch: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        panic!("unexpected open_worktree")
    }
    fn merge_add<'a>(&'a self, _worktree: &'a str) -> BoxFuture<'a, ControlResult<String>> {
        panic!("unexpected merge_add")
    }
    fn merge_clear<'a>(&'a self, _worktree: &'a str) -> BoxFuture<'a, ControlResult<usize>> {
        panic!("unexpected merge_clear")
    }
    fn merge_list<'a>(
        &'a self,
        _worktree: &'a str,
    ) -> BoxFuture<'a, ControlResult<Vec<thegn_core::db::MergeQueueRow>>> {
        panic!("unexpected merge_list")
    }
    fn git_status<'a>(
        &'a self,
        _worktree: &'a str,
    ) -> BoxFuture<'a, ControlResult<Vec<GitFileStatus>>> {
        panic!("unexpected git_status")
    }
    fn git_stage<'a>(
        &'a self,
        _worktree: &'a str,
        _paths: &'a [String],
    ) -> BoxFuture<'a, ControlResult<()>> {
        panic!("unexpected git_stage")
    }
    fn git_commit<'a>(
        &'a self,
        _worktree: &'a str,
        _message: &'a str,
    ) -> BoxFuture<'a, ControlResult<String>> {
        panic!("unexpected git_commit")
    }
    fn pr_status(&self) -> BoxFuture<'_, ControlResult<Vec<super::PrStatusRow>>> {
        panic!("unexpected pr_status")
    }
    fn notify_push(&self, _note: super::PushedNote) -> BoxFuture<'_, ControlResult<i64>> {
        panic!("unexpected notify_push")
    }
    fn lease_status(&self) -> BoxFuture<'_, ControlResult<Vec<LeaseRow>>> {
        panic!("unexpected lease_status")
    }
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Arc<EventFrame>> {
        panic!("unexpected subscribe")
    }
    fn shutdown(&self) -> BoxFuture<'_, ()> {
        panic!("unexpected shutdown")
    }
    fn issues_update<'a>(
        &'a self,
        id: &'a str,
        patch: &'a thegn_core::issue::IssuePatch,
        _repo: Option<&'a str>,
        _account: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<thegn_core::issue::Issue>> {
        Box::pin(async move {
            use crate::issue::IssueBackend;
            self.backend
                .update_issue(id, patch)
                .await
                .map_err(|error| match error {
                    crate::issue::IssueError::Api(message) => {
                        super::ControlError::FailedPrecondition(message)
                    }
                    other => super::ControlError::Internal(anyhow::anyhow!(other.to_string())),
                })
        })
    }
}

#[tokio::test]
async fn issues_update_http_returns_safe_linear_reasons_for_graphql_envelopes() {
    use crate::issue::http::TrackerHttpBudget;
    use axum::Router;
    use axum::body::Body;
    use axum::extract::Request as AxumRequest;
    use axum::http::HeaderValue;
    use axum::response::IntoResponse;
    use axum::routing::any;

    for (status, payload, reason) in [
        (
            StatusCode::OK,
            serde_json::json!({
                "data": {"issueUpdate": null},
                "errors": [{"message": "You do not have permission to update this issue; token=private"}]
            }),
            "permission denied",
        ),
        (
            StatusCode::TOO_MANY_REQUESTS,
            serde_json::json!({
                "data": {"partial": true},
                "errors": [{"message": "Rate limit exceeded; request-id=private"}]
            }),
            "rate limited",
        ),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().fallback(any(move |_: AxumRequest| {
            let payload = payload.clone();
            async move {
                let mut response = (status, Body::from(payload.to_string())).into_response();
                response.headers_mut().insert(
                    reqwest::header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                );
                response
            }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let rig = rig(true);
        let state = ControlState {
            api: Arc::new(FixtureLinearApi {
                backend: crate::issue::linear::LinearBackend::new_for_test(
                    "test-token".into(),
                    None,
                    Arc::new(TrackerHttpBudget::with_permits(1)),
                    &format!("http://{address}"),
                ),
            }),
            ..rig.state
        };
        let (status, body) = dispatch_local(
            state,
            "issues.update",
            "POST",
            "/v1/issues/linear%3ATHE-1",
            Some(serde_json::json!({"title": "updated"})),
        )
        .await;
        server.abort();

        assert_eq!(status, StatusCode::PRECONDITION_FAILED);
        let message = body["error"].as_str().expect("control error text");
        assert!(message.contains(reason), "{message}");
        assert!(
            !message.contains("private"),
            "provider detail leaked: {message}"
        );
    }
}

async fn event_server(r: &Rig) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(r.state.clone());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("ws://{addr}/v1/events"), server)
}

async fn layout_server(r: &Rig) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(r.state.clone());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (
        format!("ws://{addr}/v1/sessions/s1/layout/subscribe"),
        server,
    )
}

async fn connect_event_stream(
    url: &str,
    token: &str,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    tokio_tungstenite::connect_async(request).await.unwrap().0
}

#[tokio::test]
async fn revoking_pairing_closes_event_and_attach_streams_and_refuses_input() {
    use futures_util::StreamExt as _;
    use thegn_core::store::ControlStore as _;
    use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};

    let r = rig(false);
    r.api
        .keep_attach_open
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("admin"),
        "revocation test",
        None,
        None,
        1_000,
    );
    r.db.lock().unwrap().put_pairing(&code.row).unwrap();
    let (bearer, pairing_id) = redeem_test_code(&r, &code.token).await;
    let (events_url, server) = event_server(&r).await;
    let attach_url = events_url.replace(
        "/v1/events",
        "/v1/sessions/s1/attach?client_id=pair-revocation-test",
    );
    let mut events = connect_event_stream(&events_url, &bearer).await;
    receive_hello(&mut events).await;
    let mut attach = connect_event_stream(&attach_url, &bearer).await;
    for _ in 0..2 {
        tokio::time::timeout(std::time::Duration::from_secs(2), attach.next())
            .await
            .expect("attach bootstrap deadline")
            .expect("attach bootstrap frame")
            .unwrap();
    }

    assert_eq!(
        call(
            &r,
            "DELETE",
            &format!("/v1/pairings/{pairing_id}"),
            Some(&bearer),
        )
        .await,
        StatusCode::OK
    );

    let close_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    for stream in [&mut events, &mut attach] {
        let close = tokio::time::timeout_at(close_deadline, async {
            loop {
                match stream.next().await {
                    Some(Ok(Message::Close(Some(frame)))) => break frame,
                    Some(_) => {}
                    None => panic!("revoked stream ended without a policy close frame"),
                }
            }
        })
        .await
        .expect("revoked stream close deadline");
        assert_eq!(close.code, CloseCode::Policy);
    }
    assert!(r.api.calls().iter().all(|call| call != "send_input"));
    server.abort();
}

async fn redeem_test_code(r: &Rig, code: &str) -> (String, String) {
    let pair_request = Request::builder()
        .method("POST")
        .uri("/v1/pair")
        .header("content-type", "application/json")
        .body(Body::from(format!(
            r#"{{"code":"{code}","label":"test client"}}"#
        )))
        .unwrap();
    let response = router(r.state.clone()).oneshot(pair_request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let paired: serde_json::Value = serde_json::from_slice(&body).unwrap();
    (
        paired["token"].as_str().unwrap().to_owned(),
        paired["pairing_id"].as_str().unwrap().to_owned(),
    )
}

#[tokio::test]
async fn local_pair_revoke_management_publishes_revoked_frame_when_local_admin_is_off() {
    use thegn_core::store::ControlStore as _;

    let r = rig(false);
    let code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("admin"),
        "management revoke test",
        None,
        None,
        1_000,
    );
    r.db.lock().unwrap().put_pairing(&code.row).unwrap();
    let (_bearer, pairing_id) = redeem_test_code(&r, &code.token).await;
    let mut events = r.api.subscribe();
    let request = Request::builder()
        .method("DELETE")
        .uri(format!("/_local/pairings/{pairing_id}"))
        .extension(axum::extract::ConnectInfo(
            crate::ipc::IpcConnectInfo::trusted_internal(),
        ))
        .body(Body::empty())
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let frame = tokio::time::timeout(std::time::Duration::from_secs(1), events.recv())
        .await
        .expect("revoked lifecycle frame deadline")
        .expect("revoked lifecycle frame");
    assert!(matches!(
        frame.as_ref(),
        EventFrame::Pairing {
            pairing_id: id,
            state: thegn_core::control_wire::PairingState::Revoked,
            ..
        }
            if id == &pairing_id
    ));
}

#[tokio::test]
async fn attach_refuses_input_after_revoke_before_the_periodic_check() {
    use futures_util::{SinkExt as _, StreamExt as _};
    use thegn_core::store::ControlStore as _;
    use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};

    let r = rig(false);
    r.api
        .keep_attach_open
        .store(true, std::sync::atomic::Ordering::Relaxed);
    r.api
        .suppress_pairing_frames
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("admin"),
        "input revoke test",
        None,
        None,
        1_000,
    );
    r.db.lock().unwrap().put_pairing(&code.row).unwrap();
    let (bearer, pairing_id) = redeem_test_code(&r, &code.token).await;
    let (events_url, server) = event_server(&r).await;
    let attach_url = events_url.replace(
        "/v1/events",
        "/v1/sessions/s1/attach?client_id=pair-revocation-input-test",
    );
    let mut attach = connect_event_stream(&attach_url, &bearer).await;
    for _ in 0..2 {
        tokio::time::timeout(std::time::Duration::from_secs(2), attach.next())
            .await
            .expect("attach bootstrap deadline")
            .expect("attach bootstrap frame")
            .unwrap();
    }
    attach
        .send(Message::Binary(vec![4].into()))
        .await
        .expect("live attach input send");
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while !r.api.calls().iter().any(|call| call == "send_input") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("live input reaches API before revoke");
    let before_revoke = r
        .api
        .calls()
        .iter()
        .filter(|call| *call == "send_input")
        .count();
    assert_eq!(before_revoke, 1);

    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(5)).await;
    tokio::task::yield_now().await;

    assert_eq!(
        call(
            &r,
            "DELETE",
            &format!("/v1/pairings/{pairing_id}"),
            Some(&bearer),
        )
        .await,
        StatusCode::OK
    );
    attach
        .send(Message::Binary(vec![5].into()))
        .await
        .expect("socket stays open until the input guard runs");
    let close = tokio::time::timeout(std::time::Duration::from_millis(900), async {
        loop {
            match attach.next().await {
                Some(Ok(Message::Close(Some(frame)))) => break frame,
                Some(_) => {}
                None => panic!("revoked attach ended without a policy close frame"),
            }
        }
    })
    .await
    .expect("event frame closes before one-second fallback tick");
    assert_eq!(close.code, CloseCode::Policy);
    assert_eq!(
        r.api
            .calls()
            .iter()
            .filter(|call| *call == "send_input")
            .count(),
        before_revoke,
        "post-revocation input must not reach the API"
    );
    server.abort();
}

#[tokio::test]
async fn backpressured_event_websocket_is_dropped_after_revocation() {
    use futures_util::StreamExt as _;
    use thegn_core::store::ControlStore as _;
    use tokio_tungstenite::tungstenite::Message;

    let r = rig(false);
    let minted = auth::mint(
        TokenKind::Control,
        ScopeSet::parse("admin"),
        "backpressure revoke test",
        None,
        None,
        1_000,
    );
    let pairing_id = minted.row.pairing_id.clone();
    r.db.lock().unwrap().put_pairing(&minted.row).unwrap();
    let (events_url, server) = event_server(&r).await;
    let mut events = connect_event_stream(&events_url, &minted.token).await;
    receive_hello(&mut events).await;

    // Do not read while sending enough output to fill a loopback WebSocket
    // send buffer. The lifecycle frame and expiry check must not depend on
    // that stalled write completing.
    for seq in 0..24 {
        r.api.publish(EventFrame::PaneDelta {
            session: "s1".into(),
            seq,
            bytes: vec![b'x'; 512 * 1024],
        });
    }
    assert_eq!(
        call(
            &r,
            "DELETE",
            &format!("/v1/pairings/{pairing_id}"),
            Some(&minted.token),
        )
        .await,
        StatusCode::OK
    );
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    let terminated = tokio::time::timeout(std::time::Duration::from_secs(4), async {
        loop {
            match events.next().await {
                Some(Ok(Message::Close(_))) | None => break,
                Some(Ok(_)) => {}
                Some(Err(_)) => break,
            }
        }
    })
    .await;
    assert!(
        terminated.is_ok(),
        "backpressured stream must be torn down promptly"
    );
    server.abort();
}

async fn receive_hello(
    stream: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) {
    use futures_util::StreamExt as _;
    let message = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
        .await
        .expect("hello deadline")
        .expect("hello frame")
        .unwrap();
    let tokio_tungstenite::tungstenite::Message::Binary(bytes) = message else {
        panic!("expected a binary Hello frame, got {message:?}");
    };
    assert!(matches!(
        thegn_core::control_wire::EventDecoder::decode_message(&bytes),
        Ok(EventFrame::Hello(_))
    ));
}

async fn attach_server(r: &Rig) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(r.state.clone());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (
        format!("ws://{addr}/v1/sessions/s1/attach?client_id=test-client"),
        server,
    )
}

async fn connect_attach_stream(
    url: &str,
    token: &str,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    tokio_tungstenite::connect_async(request).await.unwrap().0
}

async fn wait_for_active(metrics: &super::http::EventStreamMetrics, expected: usize) {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while metrics.active() != expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("event stream active counter did not settle");
}

/// Mint + persist a token with `scopes`, returning the bearer string.
pub(super) fn token(rig: &Rig, scopes: &str) -> String {
    let m = auth::mint(
        TokenKind::Control,
        ScopeSet::parse(scopes),
        "test",
        None,
        None,
        1_000,
    );
    use thegn_core::store::ControlStore;
    rig.db.lock().unwrap().put_pairing(&m.row).unwrap();
    m.token
}

/// An authenticated route must leave a current-thread executor schedulable
/// while its control-store mutex is held by another thread.
#[tokio::test(flavor = "current_thread")]
async fn authenticated_http_route_waits_for_store_without_blocking_executor() {
    let r = rig(false);
    let bearer = token(&r, "read");
    let db = Arc::clone(&r.db);
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _guard = db.lock().unwrap();
        held_tx.send(()).unwrap();
        release_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .is_ok()
    });
    held_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();

    let release = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        release_tx.send(()).unwrap();
    });
    assert_eq!(
        call(&r, "GET", "/v1/me", Some(&bearer)).await,
        StatusCode::OK
    );
    release.await.unwrap();
    assert!(
        holder.join().unwrap(),
        "current-thread executor could not release the deliberately held store"
    );
}

fn token_with_label(rig: &Rig, scopes: &str, label: String) -> String {
    let m = auth::mint(
        TokenKind::Control,
        ScopeSet::parse(scopes),
        &label,
        None,
        None,
        1_000,
    );
    use thegn_core::store::ControlStore;
    rig.db.lock().unwrap().put_pairing(&m.row).unwrap();
    m.token
}

async fn merge_add_for(rig: &Rig, bearer: &str, worktree: &str) -> StatusCode {
    let request = Request::builder()
        .method("POST")
        .uri("/v1/merge/add")
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({ "worktree": worktree }).to_string(),
        ))
        .unwrap();
    router(rig.state.clone())
        .oneshot(request)
        .await
        .unwrap()
        .status()
}

async fn call(rig: &Rig, method: &str, path: &str, bearer: Option<&str>) -> StatusCode {
    call_as(
        rig,
        method,
        path,
        bearer,
        Some(crate::ipc::PeerIdentity::UnixEuid(1000)),
    )
    .await
}

async fn call_as(
    rig: &Rig,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    peer: Option<crate::ipc::PeerIdentity>,
) -> StatusCode {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(t) = bearer {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    let mut req = if method == "POST" {
        req.header("content-type", "application/json")
            .body(Body::from(default_body(path)))
            .unwrap()
    } else {
        req.body(Body::empty()).unwrap()
    };
    if let Some(peer) = peer {
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(crate::ipc::IpcConnectInfo {
                endpoint: "test".into(),
                peer,
            }));
    }
    router(rig.state.clone())
        .oneshot(req)
        .await
        .unwrap()
        .status()
}

async fn call_response(
    rig: &Rig,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<&str>,
) -> axum::response::Response {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(t) = bearer {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    let body = body.unwrap_or_else(|| default_body(path));
    let req = req
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    router(rig.state.clone()).oneshot(req).await.unwrap()
}

const DEVICE_PEER: &str = "device-peer";

async fn device_call(
    rig: &Rig,
    method: &str,
    path: &str,
    bearer: Option<&str>,
) -> StatusCode {
    call_as(
        rig,
        method,
        path,
        bearer,
        Some(crate::ipc::PeerIdentity::IrohEndpointId(
            DEVICE_PEER.into(),
        )),
    )
    .await
}

async fn device_call_response(
    rig: &Rig,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<&str>,
) -> axum::response::Response {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(t) = bearer {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    let body = body.unwrap_or_else(|| default_body(path));
    let mut req = req
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(crate::ipc::IpcConnectInfo {
            endpoint: "test-iroh".into(),
            peer: crate::ipc::PeerIdentity::IrohEndpointId(DEVICE_PEER.into()),
        }));
    router(rig.state.clone()).oneshot(req).await.unwrap()
}

fn device_token(rig: &Rig, label: &str, policy: Option<&str>) -> String {
    device_token_with_scopes(rig, label, "read,admin", policy)
}

fn place(rig: &Rig, id: &str, worktree: Option<&str>, agent: bool) {
    rig.api.facts.lock().unwrap().insert(
        id.to_owned(),
        super::SessionFacts {
            worktree: worktree.map(str::to_owned),
            is_agent_pane: agent,
            live: true,
        },
    );
}

fn phone_token(rig: &Rig) -> String {
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/wt-a"])
        .to_json()
        .unwrap();
    device_token(rig, "phone", Some(&policy))
}

fn device_token_with_scopes(rig: &Rig, label: &str, scopes: &str, policy: Option<&str>) -> String {
    use thegn_core::store::ControlStore;

    let mut minted = auth::mint(
        TokenKind::Control,
        ScopeSet::parse(scopes),
        label,
        None,
        None,
        1_000,
    );
    minted.row.device_kind = Some("phone".into());
    minted.row.device_policy = policy.map(str::to_string);
    minted.row.bound_peer = Some(DEVICE_PEER.into());
    rig.db.lock().unwrap().put_pairing(&minted.row).unwrap();
    minted.token
}

#[tokio::test]
async fn device_row_with_corrupt_policy_is_401() {
    let r = rig(true);
    let corrupt = device_token(&r, "phone", Some("{not json"));
    let missing = device_token(&r, "phone", None);

    for token in [&corrupt, &missing] {
        assert_eq!(
            call_as(&r, "GET", "/v1/me", Some(token), None).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            device_call(&r, "GET", "/v1/me", Some(token)).await,
            StatusCode::UNAUTHORIZED,
            "matching Iroh peer must not bypass a missing or corrupt device policy"
        );
        assert_eq!(
            call_as(
                &r,
                "GET",
                "/v1/me",
                Some(token),
                Some(crate::ipc::PeerIdentity::UnixEuid(1000)),
            )
            .await,
            StatusCode::UNAUTHORIZED
        );
    }
}

#[tokio::test]
async fn device_token_allowed_verbs_pass() {
    use thegn_core::store::ControlStore;

    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(true);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .unwrap();
    let token = device_token(&r, "lead", Some(&policy));

    // Device labels and the Lead listener do not confine a bearer device token.
    let mut lead_state = r.state.clone();
    lead_state.lead_listener = true;
    let request = Request::builder()
        .method("GET")
        .uri("/v1/me")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let mut request = request;
    request
        .extensions_mut()
        .insert(axum::extract::ConnectInfo(crate::ipc::IpcConnectInfo {
            endpoint: "test-iroh".into(),
            peer: crate::ipc::PeerIdentity::IrohEndpointId(DEVICE_PEER.into()),
        }));
    let response = router(lead_state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        device_call(&r, "GET", "/v1/me", Some(&token)).await,
        StatusCode::OK
    );
    assert_eq!(
        device_call(&r, "GET", "/v1/sessions", Some(&token)).await,
        StatusCode::OK
    );

    // Policy permission does not grant the read scope required by `me`.
    let under_scoped = device_token_with_scopes(&r, "phone-readless", "merge_add", Some(&policy));
    assert_eq!(
        device_call(&r, "GET", "/v1/me", Some(&under_scoped)).await,
        StatusCode::FORBIDDEN
    );
    let records = captured.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(
        records[0].get("outcome").map(String::as_str),
        Some("no_scope")
    );

    // The private pairing-management route never treats a bearer device as
    // the matching Unix peer; tokenless same-UID management remains intact.
    let pairing_id = thegn_core::control::parse_token(&token).unwrap().1.id;
    assert_eq!(
        call_as(
            &r,
            "DELETE",
            &format!("/_local/pairings/{pairing_id}"),
            Some(&token),
            Some(crate::ipc::PeerIdentity::UnixEuid(1000)),
        )
        .await,
        StatusCode::UNAUTHORIZED
    );
    let row =
        r.db.lock()
            .unwrap()
            .pairing_by_id(&thegn_core::control::parse_token(&token).unwrap().1.id)
            .unwrap()
            .unwrap();
    assert_eq!(row.revoked_at, None);
    assert_eq!(
        call_as(
            &r,
            "DELETE",
            &format!("/_local/pairings/{}", row.pairing_id),
            None,
            Some(crate::ipc::PeerIdentity::UnixEuid(1000)),
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(call(&r, "GET", "/v1/me", None).await, StatusCode::OK);
}

fn device_session(id: &str, worktree: Option<&str>) -> SessionInfo {
    SessionInfo {
        id: id.into(),
        worktree: worktree.map(str::to_string),
        ..Default::default()
    }
}

fn device_overview_fixture() -> serde_json::Value {
    serde_json::json!({
        "generated_at": 123,
        "worktrees": [
            { "worktree": "/work", "workspace": "/repo" },
            { "worktree": "/other", "workspace": "/other-repo" }
        ],
        "roster": { "stage": [{ "worktree": "/other" }] },
        "merge_queue": [{ "worktree": "/other" }],
        "pr_queue": [{ "worktree": "/other" }],
        "ci_failing": [{ "worktree": "/other" }],
        "approvals_pending": [{ "worktree": "/other" }],
        "notifications": { "unread": 1 },
        "calendar_today": [{ "title": "event" }],
        "partial": ["merge_queue: unavailable"]
    })
}

fn device_policy_json() -> String {
    thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .expect("serialize device policy")
}

#[tokio::test]
async fn device_list_sessions_only_shows_allowed_worktrees() {
    let r = rig(false);
    *r.api.sessions.lock().unwrap() = vec![
        device_session("a", Some("/work")),
        device_session("b", Some("/work/")),
        device_session("c", Some("/other")),
        device_session("d", Some("/workshop")),
    ];
    let token = device_token(&r, "phone", Some(&device_policy_json()));

    let (status, reply) = get_json(&r, "/v1/sessions", &token).await;
    assert_eq!(status, StatusCode::OK);
    let ids: Vec<&str> = reply["sessions"]
        .as_array()
        .expect("sessions array")
        .iter()
        .map(|session| session["id"].as_str().expect("session id"))
        .collect();
    assert_eq!(ids, ["a", "b"]);
}

#[tokio::test]
async fn device_list_sessions_drops_sessions_without_worktree() {
    let r = rig(false);
    *r.api.sessions.lock().unwrap() = vec![
        device_session("missing", None),
        device_session("blank", Some("  ")),
        device_session("allowed", Some("/work")),
    ];
    let token = device_token(&r, "phone", Some(&device_policy_json()));

    let (status, reply) = get_json(&r, "/v1/sessions", &token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["sessions"].as_array().map(Vec::len), Some(1));
    assert_eq!(reply["sessions"][0]["id"], "allowed");
}

#[tokio::test]
async fn device_list_sessions_clears_pid_cwd_recording() {
    let r = rig(false);
    *r.api.sessions.lock().unwrap() = vec![SessionInfo {
        id: "s".into(),
        worktree: Some("/work".into()),
        pid: Some(42),
        cwd: Some("/home/example-host/private".into()),
        recording: Some("/tmp/session.cast".into()),
        forked_from: Some("source-session".into()),
        ..Default::default()
    }];
    let device = device_token(&r, "phone", Some(&device_policy_json()));
    let (status, reply) = get_json(&r, "/v1/sessions", &device).await;
    assert_eq!(status, StatusCode::OK);
    let session = &reply["sessions"][0];
    assert!(session["pid"].is_null());
    assert!(session["cwd"].is_null());
    assert!(session["recording"].is_null());
    assert!(session["forked_from"].is_null());

    let ordinary = token(&r, "read");
    let (status, reply) = get_json(&r, "/v1/sessions", &ordinary).await;
    assert_eq!(status, StatusCode::OK);
    let session = &reply["sessions"][0];
    assert_eq!(session["pid"], 42);
    assert_eq!(session["cwd"], "/home/example-host/private");
    assert_eq!(session["recording"], "/tmp/session.cast");
    assert_eq!(session["forked_from"], "source-session");
}

#[tokio::test]
async fn device_overview_only_shows_allowed_worktrees() {
    let r = rig(false);
    *r.api.overview.lock().unwrap() = Some(device_overview_fixture());
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work", "/other"])
        .to_json()
        .expect("serialize device policy");
    let token = device_token(&r, "phone", Some(&policy));

    let (status, reply) = post_json(
        &r,
        "/v1/overview",
        &token,
        serde_json::json!({ "workspace": ["ignored", "malformed"], "limit": 1 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["worktrees"].as_array().map(Vec::len), Some(1));
    assert_eq!(reply["worktrees"][0]["worktree"], "/work");
    assert_eq!(reply["device_filtered"], true);
    assert_eq!(
        *r.api.overview_bodies.lock().unwrap(),
        [serde_json::json!({ "limit": 500 })]
    );
}

#[tokio::test]
async fn device_overview_drops_cross_worktree_sections() {
    let r = rig(false);
    *r.api.overview.lock().unwrap() = Some(device_overview_fixture());
    let token = device_token(&r, "phone", Some(&device_policy_json()));

    let (status, reply) = post_json(&r, "/v1/overview", &token, serde_json::json!({})).await;
    assert_eq!(status, StatusCode::OK);
    for key in [
        "roster",
        "merge_queue",
        "pr_queue",
        "ci_failing",
        "approvals_pending",
        "notifications",
        "calendar_today",
        "partial",
    ] {
        assert!(reply.get(key).is_none(), "unexpected {key}: {reply}");
    }
}

#[tokio::test]
async fn ordinary_overview_reply_is_unchanged() {
    let r = rig(false);
    let fixture = device_overview_fixture();
    *r.api.overview.lock().unwrap() = Some(fixture.clone());
    let token = token(&r, "read");
    let body = serde_json::json!({ "workspace": "/w", "limit": 3 });
    let request = Request::builder()
        .method("POST")
        .uri("/v1/overview")
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let expected = serde_json::to_vec(&fixture).unwrap();
    assert_eq!(bytes.as_ref(), expected.as_slice());
    assert_eq!(*r.api.overview_bodies.lock().unwrap(), [body]);
    assert!(fixture.get("device_filtered").is_none());
}

#[tokio::test]
async fn device_token_open_session_is_403() {
    let r = rig(false);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .unwrap();
    let token = device_token(&r, "phone", Some(&policy));
    let response = device_call_response(&r, "POST", "/v1/sessions", Some(&token), None).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let error: super::ErrorBody = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        error.error,
        "device-policy: sessions.open is not allowed for this device"
    );
    assert!(r.api.calls().is_empty());
}

#[tokio::test]
async fn device_token_kill_session_is_403() {
    let r = rig(false);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .unwrap();
    let token = device_token(&r, "phone", Some(&policy));

    assert_eq!(
        device_call(&r, "DELETE", "/v1/sessions/s1", Some(&token)).await,
        StatusCode::FORBIDDEN
    );
    assert!(r.api.calls().is_empty());
}

#[tokio::test]
async fn device_token_with_admin_scope_still_cannot_issue_pairings() {
    use thegn_core::store::ControlStore;

    let r = rig(false);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .unwrap();
    let token = device_token(&r, "phone", Some(&policy));
    let pairings_before = r.db.lock().unwrap().pairings().unwrap();

    assert_eq!(
        device_call(&r, "POST", "/v1/pairings", Some(&token)).await,
        StatusCode::FORBIDDEN
    );
    assert!(r.api.calls().is_empty());
    assert_eq!(r.db.lock().unwrap().pairings().unwrap(), pairings_before);
}

#[tokio::test]
async fn device_token_input_over_cap_is_403() {
    let r = rig(false);
    place(&r, "s1", Some("/work"), true);
    let mut policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"]);
    policy.max_input_bytes = 512;
    let policy = policy.to_json().unwrap();
    let token = device_token(&r, "phone", Some(&policy));

    // Enter is appended as one carriage-return byte and counts toward the cap.
    let at_cap = serde_json::json!({"text": "x".repeat(511), "enter": true}).to_string();
    assert_eq!(
        device_call_response(
            &r,
            "POST",
            "/v1/sessions/s1/input",
            Some(&token),
            Some(&at_cap)
        )
        .await
        .status(),
        StatusCode::OK
    );

    let over_cap = serde_json::json!({"text": "x".repeat(512), "enter": true}).to_string();
    let response = device_call_response(
        &r,
        "POST",
        "/v1/sessions/s1/input",
        Some(&token),
        Some(&over_cap),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let error: super::ErrorBody = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        error.error,
        "device-policy: sessions.input: input is 513 bytes; this device's limit is 512"
    );
    assert_eq!(r.api.calls(), ["session_facts:s1", "send_input"]);
}

#[tokio::test]
async fn device_refusal_is_audited_with_device_policy_outcome() {
    use thegn_core::store::ControlStore;

    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .unwrap();
    let token = device_token(&r, "phone", Some(&policy));
    let pairing_id = thegn_core::control::parse_token(&token).unwrap().1.id;
    let pairings_before = r.db.lock().unwrap().pairings().unwrap();

    assert_eq!(
        device_call(&r, "POST", "/v1/pairings", Some(&token)).await,
        StatusCode::FORBIDDEN
    );

    let records = captured.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(
        records[0].get("pairing_id").map(String::as_str),
        Some(pairing_id.as_str())
    );
    assert_eq!(
        records[0].get("capability").map(String::as_str),
        Some("pairings.issue")
    );
    assert_eq!(
        records[0].get("outcome").map(String::as_str),
        Some("device_policy")
    );
    assert!(r.api.calls().is_empty());
    assert_eq!(r.db.lock().unwrap().pairings().unwrap(), pairings_before);
}

#[tokio::test]
async fn device_snapshot_in_allowed_worktree_is_ok() {
    let r = rig(false);
    place(&r, "s1", Some("/wt-a"), false);
    let token = phone_token(&r);

    assert_eq!(
        device_call(&r, "GET", "/v1/sessions/s1/snapshot", Some(&token)).await,
        StatusCode::OK
    );
    assert_eq!(r.api.calls(), ["session_facts:s1", "snapshot"]);
}

#[tokio::test]
async fn device_snapshot_outside_allowlist_is_403() {
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    place(&r, "s2", Some("/wt-b"), false);
    let token = phone_token(&r);

    let response = device_call_response(&r, "GET", "/v1/sessions/s2/snapshot", Some(&token), None).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let error: super::ErrorBody = serde_json::from_slice(&bytes).unwrap();
    assert!(error.error.starts_with("device-policy: "));
    assert!(error.error.contains("sessions.snapshot"));
    assert_eq!(r.api.calls(), ["session_facts:s2"]);
    let records = captured.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(
        records[0].get("outcome").map(String::as_str),
        Some("device_policy")
    );
    assert_eq!(records[0].get("resource").map(String::as_str), Some("s2"));
}

#[tokio::test]
async fn device_unknown_session_and_forbidden_session_look_the_same() {
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    place(&r, "s2", Some("/wt-b"), true);
    place(&r, "no_worktree", None, true);
    let token = phone_token(&r);

    let mut expected_audit_targets = Vec::new();
    for (path, method, body) in [
        ("snapshot", "GET", None),
        ("input", "POST", Some(r#"{"text":"hi","enter":true}"#)),
        (
            "wait",
            "POST",
            Some(r#"{"condition":{"kind":"exited"},"timeout_ms":1000}"#),
        ),
    ] {
        for forbidden_id in ["s2", "no_worktree"] {
            let forbidden = device_call_response(
                &r,
                method,
                &format!("/v1/sessions/{forbidden_id}/{path}"),
                Some(&token),
                body,
            )
            .await;
            let unknown = device_call_response(
                &r,
                method,
                &format!("/v1/sessions/nope/{path}"),
                Some(&token),
                body,
            )
            .await;
            assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
            assert_eq!(unknown.status(), forbidden.status());
            let forbidden_body = axum::body::to_bytes(forbidden.into_body(), 64 * 1024)
                .await
                .unwrap();
            let unknown_body = axum::body::to_bytes(unknown.into_body(), 64 * 1024)
                .await
                .unwrap();
            assert_eq!(forbidden_body, unknown_body);
            expected_audit_targets.extend([forbidden_id, "nope"]);
            let records = captured.records();
            for (expected_target, record) in expected_audit_targets
                .iter()
                .rev()
                .take(2)
                .zip(records.iter().rev().take(2))
            {
                assert_eq!(
                    record.get("outcome").map(String::as_str),
                    Some("device_policy")
                );
                assert_eq!(
                    record.get("resource").map(String::as_str),
                    Some(*expected_target)
                );
            }
        }
    }

    // A regex wait must not disclose its condition-specific refusal for an
    // unknown or worktree-forbidden target.
    let regex_body =
        Some(r#"{"condition":{"kind":"output_matches","regex":"x"},"timeout_ms":1000}"#);
    for forbidden_id in ["s2", "no_worktree"] {
        let forbidden = device_call_response(
            &r,
            "POST",
            &format!("/v1/sessions/{forbidden_id}/wait"),
            Some(&token),
            regex_body,
        )
        .await;
        let unknown = device_call_response(
            &r,
            "POST",
            "/v1/sessions/nope/wait",
            Some(&token),
            regex_body,
        )
        .await;
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
        assert_eq!(unknown.status(), forbidden.status());
        let forbidden_body = axum::body::to_bytes(forbidden.into_body(), 64 * 1024)
            .await
            .unwrap();
        let unknown_body = axum::body::to_bytes(unknown.into_body(), 64 * 1024)
            .await
            .unwrap();
        assert_eq!(forbidden_body, unknown_body);
        expected_audit_targets.extend([forbidden_id, "nope"]);
    }

    let records = captured.records();
    assert_eq!(records.len(), expected_audit_targets.len());
    assert!(
        records
            .iter()
            .all(|record| record.get("outcome").map(String::as_str) == Some("device_policy"))
    );
    assert_eq!(
        records
            .iter()
            .map(|record| record
                .get("resource")
                .map(String::as_str)
                .unwrap_or_default())
            .collect::<Vec<_>>(),
        expected_audit_targets
    );
    assert!(
        r.api
            .calls()
            .iter()
            .all(|call| call.starts_with("session_facts:"))
    );
}

#[tokio::test]
async fn device_input_to_agent_pane_is_ok() {
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    place(&r, "s1", Some("/wt-a"), true);
    let token = phone_token(&r);
    let pairing_id = thegn_core::control::parse_token(&token).unwrap().1.id;

    assert_eq!(
        device_call_response(
            &r,
            "POST",
            "/v1/sessions/s1/input",
            Some(&token),
            Some(r#"{"text":"hi","enter":true}"#),
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(r.api.calls(), ["session_facts:s1", "send_input"]);
    let records = captured.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].get("outcome").map(String::as_str), Some("ok"));
    assert_eq!(records[0].get("resource").map(String::as_str), Some("s1"));
    assert_eq!(records[0].get("pairing_id"), Some(&pairing_id));
}

#[tokio::test]
async fn device_input_to_shell_pane_is_403() {
    let r = rig(false);
    place(&r, "s1", Some("/wt-a"), false);
    let token = phone_token(&r);

    let response = device_call_response(
        &r,
        "POST",
        "/v1/sessions/s1/input",
        Some(&token),
        Some(r#"{"text":"hi","enter":true}"#),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let error: super::ErrorBody = serde_json::from_slice(&bytes).unwrap();
    assert!(error.error.contains("may only type into agent panes"));
    assert_eq!(r.api.calls(), ["session_facts:s1"]);
}

#[tokio::test]
async fn device_input_to_shell_pane_is_refused_when_policy_disables_agent_only_input() {
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    place(&r, "s1", Some("/wt-a"), false);
    let mut policy = thegn_core::device_policy::DevicePolicy::phone_default(["/wt-a"]);
    policy.input_agent_panes_only = false;
    let token = device_token(&r, "phone", Some(&policy.to_json().unwrap()));

    let response = device_call_response(
        &r,
        "POST",
        "/v1/sessions/s1/input",
        Some(&token),
        Some(r#"{"text":"hi","enter":true}"#),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let error: super::ErrorBody = serde_json::from_slice(&bytes).unwrap();
    assert!(error.error.contains("may only type into agent panes"));
    assert_eq!(r.api.calls(), ["session_facts:s1"]);
    let records = captured.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(
        records[0].get("outcome").map(String::as_str),
        Some("device_policy")
    );
    assert_eq!(records[0].get("resource").map(String::as_str), Some("s1"));
}

#[tokio::test]
async fn device_input_outside_allowlist_is_403_and_nothing_is_written() {
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    place(&r, "s2", Some("/wt-b"), true);
    let token = phone_token(&r);

    assert_eq!(
        device_call_response(
            &r,
            "POST",
            "/v1/sessions/s2/input",
            Some(&token),
            Some(r#"{"text":"hi","enter":true}"#),
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(r.api.calls(), ["session_facts:s2"]);
    let records = captured.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(
        records[0].get("outcome").map(String::as_str),
        Some("device_policy")
    );
    assert_eq!(records[0].get("resource").map(String::as_str), Some("s2"));
}

#[tokio::test]
async fn device_wait_without_timeout_is_refused() {
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    place(&r, "s1", Some("/wt-a"), false);
    let token = phone_token(&r);

    let response = device_call_response(
        &r,
        "POST",
        "/v1/sessions/s1/wait",
        Some(&token),
        Some(r#"{"condition":{"kind":"exited"}}"#),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let error: super::ErrorBody = serde_json::from_slice(&bytes).unwrap();
    assert!(error.error.contains("timeout_ms"));
    assert_eq!(r.api.calls(), ["session_facts:s1"]);
    let records = captured.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(
        records[0].get("outcome").map(String::as_str),
        Some("device_policy")
    );
    assert_eq!(records[0].get("resource").map(String::as_str), Some("s1"));
}

#[tokio::test]
async fn device_wait_timeout_is_clamped() {
    let r = rig(false);
    place(&r, "s1", Some("/wt-a"), false);
    let token = phone_token(&r);

    for (timeout_ms, expected) in [(600_000, Some(30_000)), (5_000, Some(5_000))] {
        let body =
            serde_json::json!({"condition":{"kind":"exited"},"timeout_ms":timeout_ms}).to_string();
        assert_eq!(
            device_call_response(
                &r,
                "POST",
                "/v1/sessions/s1/wait",
                Some(&token),
                Some(&body),
            )
            .await
            .status(),
            StatusCode::OK
        );
        assert_eq!(r.api.wait_timeouts.lock().unwrap().last(), Some(&expected));
    }
}

#[tokio::test]
async fn device_wait_negative_timeout_is_clamped_to_zero() {
    let r = rig(false);
    place(&r, "s1", Some("/wt-a"), false);
    let token = phone_token(&r);

    assert_eq!(
        device_call_response(
            &r,
            "POST",
            "/v1/sessions/s1/wait",
            Some(&token),
            Some(r#"{"condition":{"kind":"exited"},"timeout_ms":-5000}"#),
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(*r.api.wait_timeouts.lock().unwrap(), [Some(0)]);
}

#[tokio::test]
async fn device_wait_output_matches_is_403() {
    let r = rig(false);
    place(&r, "s1", Some("/wt-a"), false);
    let token = phone_token(&r);

    let response = device_call_response(
        &r,
        "POST",
        "/v1/sessions/s1/wait",
        Some(&token),
        Some(r#"{"condition":{"kind":"output_matches","regex":"needle"},"timeout_ms":1000}"#),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let error: super::ErrorBody = serde_json::from_slice(&bytes).unwrap();
    assert!(error.error.contains("output_matches"));
    assert_eq!(r.api.calls(), ["session_facts:s1"]);
}

#[tokio::test]
async fn ordinary_token_snapshot_does_not_call_session_facts() {
    let r = rig(false);
    let token = token(&r, "read");

    assert_eq!(
        call(&r, "GET", "/v1/sessions/s1/snapshot", Some(&token)).await,
        StatusCode::OK
    );
    assert!(
        !r.api
            .calls()
            .iter()
            .any(|call| call.starts_with("session_facts:"))
    );
    assert_eq!(
        call_response(
            &r,
            "POST",
            "/v1/sessions/s1/wait",
            Some(&token),
            Some(r#"{"condition":{"kind":"exited"}}"#),
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(*r.api.wait_timeouts.lock().unwrap(), [None]);
}

#[tokio::test]
async fn device_token_from_tcp_is_401() {
    let r = rig(false);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .unwrap();
    let token = device_token(&r, "phone", Some(&policy));
    let response = call_response(&r, "GET", "/v1/me", Some(&token), None).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response_body: super::ErrorBody = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let unknown = call_response(&r, "GET", "/v1/me", Some("tgc1_garbage"), None).await;
    assert_eq!(unknown.status(), StatusCode::UNAUTHORIZED);
    let unknown_body: super::ErrorBody = serde_json::from_slice(
        &axum::body::to_bytes(unknown.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();

    assert_eq!(response_body.code, super::ControlErrorCode::Unauthorized);
    assert_eq!(response_body.error, "invalid or revoked token");
    assert_eq!(response_body.code, unknown_body.code);
    assert_eq!(response_body.error, unknown_body.error);
    assert!(r.api.calls().is_empty());
}

#[tokio::test]
async fn device_token_from_unix_socket_is_401_even_with_local_admin_off() {
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .unwrap();
    for local_admin in [false, true] {
        let r = rig(local_admin);
        let token = device_token(&r, "phone", Some(&policy));
        assert_eq!(
            call_as(
                &r,
                "GET",
                "/v1/me",
                Some(&token),
                Some(crate::ipc::PeerIdentity::UnixEuid(1000)),
            )
            .await,
            StatusCode::UNAUTHORIZED,
            "local_admin={local_admin}"
        );
    }
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn device_token_from_other_iroh_peer_is_401() {
    use super::iroh::{bind_direct, direct_address, serve};
    use thegn_core::store::ControlStore;

    let r = rig(false);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .unwrap();
    let token = device_token(&r, "phone", Some(&policy));
    let bound_client = bind_direct([7; 32]).await.unwrap();
    let mut row = r
        .db
        .lock()
        .unwrap()
        .pairing_by_id(&thegn_core::control::parse_token(&token).unwrap().1.id)
        .unwrap()
        .unwrap();
    row.bound_peer = Some(bound_client.id().to_string());
    r.db.lock().unwrap().put_pairing(&row).unwrap();

    let endpoint = bind_direct([9; 32]).await.unwrap();
    let address = direct_address(&endpoint).unwrap();
    let server = tokio::spawn(serve(endpoint, r.state));

    async fn request(
        client: &iroh::Endpoint,
        address: &iroh::EndpointAddr,
        token: &str,
    ) -> (u16, String) {
        use tokio::io::AsyncWriteExt as _;

        let connection = client.connect(address.clone(), super::iroh::CONTROL_ALPN)
            .await
            .unwrap();
        let (mut send, mut recv) = connection.open_bi().await.unwrap();
        let request = format!(
            "GET /v1/me HTTP/1.1\r\nHost: thegn-daemon\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        );
        send.write_all(request.as_bytes()).await.unwrap();
        send.finish().unwrap();
        let response = recv.read_to_end(64 * 1024).await.unwrap();
        let response = String::from_utf8(response).unwrap();
        let (headers, body) = response.split_once("\r\n\r\n").unwrap();
        let status = headers
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap()
            .parse()
            .unwrap();
        (status, body.to_owned())
    }

    let (bound_status, _) = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        request(&bound_client, &address, &token),
    )
    .await
    .expect("bound Iroh request finishes within its timeout");
    assert_eq!(bound_status, StatusCode::OK.as_u16());

    let other_client = bind_direct([8; 32]).await.unwrap();
    assert_ne!(bound_client.id(), other_client.id());
    let (other_status, other_body) = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        request(&other_client, &address, &token),
    )
    .await
    .expect("other-peer Iroh request finishes within its timeout");
    assert_eq!(other_status, StatusCode::UNAUTHORIZED.as_u16());
    let other_error: super::ErrorBody = serde_json::from_str(&other_body).unwrap();
    assert_eq!(other_error.error, "invalid or revoked token");

    bound_client.close().await;
    other_client.close().await;
    server.abort();
}

#[tokio::test]
async fn device_token_from_bound_peer_is_ok() {
    use thegn_core::store::ControlStore;

    let r = rig(false);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .unwrap();
    let token = device_token(&r, "phone", Some(&policy));
    assert_eq!(
        device_call(&r, "GET", "/v1/me", Some(&token)).await,
        StatusCode::OK
    );
    assert_eq!(
        device_call(&r, "GET", "/v1/sessions", Some(&token)).await,
        StatusCode::OK
    );

    let unbound = device_token(&r, "unbound-phone", Some(&policy));
    let pairing_id = thegn_core::control::parse_token(&unbound).unwrap().1.id;
    let mut row = r
        .db
        .lock()
        .unwrap()
        .pairing_by_id(&pairing_id)
        .unwrap()
        .unwrap();
    row.bound_peer = None;
    r.db.lock().unwrap().put_pairing(&row).unwrap();
    assert_eq!(
        device_call(&r, "GET", "/v1/me", Some(&unbound)).await,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn peer_mismatch_is_audited_with_pairing_id() {
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .unwrap();
    let token = device_token(&r, "phone", Some(&policy));
    let pairing_id = thegn_core::control::parse_token(&token).unwrap().1.id;

    assert_eq!(
        call_as(
            &r,
            "GET",
            "/v1/me",
            Some(&token),
            Some(crate::ipc::PeerIdentity::IrohEndpointId("other-peer".into())),
        )
        .await,
        StatusCode::UNAUTHORIZED
    );

    let records = captured.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(
        records[0].get("pairing_id").map(String::as_str),
        Some(pairing_id.as_str())
    );
    assert_eq!(
        records[0].get("outcome").map(String::as_str),
        Some("device_policy")
    );
    assert_eq!(
        records[0].get("capability").map(String::as_str),
        Some("me")
    );
}

#[tokio::test]
async fn ordinary_token_is_untouched_by_device_policy() {
    let r = rig(false);
    let ordinary = token(&r, "read,admin");

    assert_eq!(
        call(&r, "GET", "/v1/me", Some(&ordinary)).await,
        StatusCode::OK
    );
    assert_eq!(
        call(&r, "POST", "/v1/pairings", Some(&ordinary)).await,
        StatusCode::OK
    );
}

#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn grpc_refuses_device_credentials_for_tcp_and_matching_unix_peer() {
    use super::grpc::proto;
    use proto::control_server::Control;

    let r = rig(false);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .unwrap();
    let token = device_token(&r, "phone", Some(&policy));
    let mut grpc = grpc_rig(&r);
    grpc.local_admin = true;
    grpc.daemon_euid = Some(1000);

    for peer in [None, Some(crate::ipc::PeerIdentity::UnixEuid(1000))] {
        let mut request = tonic::Request::new(proto::MeRequest {});
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        if let Some(peer) = peer {
            request.extensions_mut().insert(axum::extract::ConnectInfo(
                crate::ipc::IpcConnectInfo {
                    endpoint: "test".into(),
                    peer,
                },
            ));
        }
        let status = grpc.me(request).await.unwrap_err();
        assert_eq!(status.code(), tonic::Code::PermissionDenied);
        assert_eq!(
            status.message(),
            "device-policy: device tokens are HTTP-only"
        );
    }
    assert!(r.api.calls().is_empty());
}

#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn device_token_is_refused_on_every_grpc_method() {
    use super::grpc::proto;
    use proto::control_server::Control;

    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .unwrap();
    let token = device_token(&r, "phone", Some(&policy));
    let pairing_id = thegn_core::control::parse_token(&token).unwrap().1.id;
    let grpc = grpc_rig(&r);

    fn request<T>(token: &str, body: T) -> tonic::Request<T> {
        let mut request = tonic::Request::new(body);
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        request
    }

    let expected_message = "device-policy: device tokens are HTTP-only";
    let statuses = [
        grpc.list_sessions(request(&token, proto::ListSessionsRequest::default()))
            .await
            .unwrap_err(),
        grpc.send_input(request(&token, proto::SendInputRequest::default()))
            .await
            .unwrap_err(),
        grpc.open_session(request(&token, proto::OpenSessionRequest::default()))
            .await
            .unwrap_err(),
        grpc.me(request(&token, proto::MeRequest {}))
            .await
            .unwrap_err(),
    ];
    for status in statuses {
        assert_eq!(status.code(), tonic::Code::PermissionDenied);
        assert_eq!(status.message(), expected_message);
    }

    assert!(r.api.calls().is_empty());
    let records = captured.records();
    assert_eq!(records.len(), 4, "{records:?}");
    let mut capabilities = records
        .iter()
        .map(|record| {
            assert_eq!(
                record.get("outcome").map(String::as_str),
                Some("device_policy"),
                "{record:?}"
            );
            assert_eq!(
                record.get("pairing_id").map(String::as_str),
                Some(pairing_id.as_str()),
                "{record:?}"
            );
            record
                .get("capability")
                .expect("capability is recorded")
                .as_str()
        })
        .collect::<Vec<_>>();
    capabilities.sort_unstable();
    assert_eq!(
        capabilities,
        ["me", "sessions.input", "sessions.list", "sessions.open"]
    );
}

#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn ordinary_token_still_works_on_grpc() {
    use super::grpc::proto;
    use proto::control_server::Control;

    let r = rig(false);
    let grpc = grpc_rig(&r);

    grpc.list_sessions(grpc_request(
        &r,
        "read",
        proto::ListSessionsRequest::default(),
    ))
    .await
    .unwrap();
    grpc.me(grpc_request(&r, "read", proto::MeRequest {}))
        .await
        .unwrap();

    assert_eq!(r.api.calls(), ["list_sessions"]);
}

/// A syntactically valid body per POST route (contents don't matter — the
/// scope check runs first and must reject before any parsing side effect).
fn default_body(path: &str) -> &'static str {
    if path.contains("/input") {
        r#"{"text":"x"}"#
    } else if path.contains("/resize") {
        r#"{"rows":24,"cols":80}"#
    } else if path.contains("/layout") {
        r#"{"session_id":"s1","expected_epoch":"epoch","expected_sequence":0,"panes":["s1"]}"#
    } else if path.contains("/detach") {
        r#"{"client_id":"c"}"#
    } else if path.contains("/record") {
        r#"{"op":"start"}"#
    } else if path.contains("/worktrees/open") {
        r#"{"repo":"r"}"#
    } else if path.contains("/worktrees/sandbox-profile/set") {
        r#"{"worktree":"/w","profile":"sealed"}"#
    } else if path.contains("/worktrees/folder") {
        r#"{"worktree":"/w","folder":"Agents"}"#
    } else if path.contains("/preview/fetch") {
        r#"{"url":"http://localhost:3000/"}"#
    } else if path.contains("/git/stage") {
        r#"{"worktree":"/w","paths":["a"]}"#
    } else if path.contains("/git/commit") {
        r#"{"worktree":"/w","message":"m"}"#
    } else if path.contains("/merge/add") || path.contains("/merge/clear") {
        r#"{"worktree":"/w"}"#
    } else if path.ends_with("/v1/notify") {
        r#"{"title":"t","body":"b"}"#
    } else if path.ends_with("/v1/sessions") {
        r#"{"argv":["/bin/sh"],"rows":24,"cols":80}"#
    } else if path.contains("/pairings") {
        r#"{"scope":"read"}"#
    } else {
        "{}"
    }
}

async fn error_code(response: axum::response::Response) -> (StatusCode, super::ControlErrorCode) {
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let error: super::ErrorBody = serde_json::from_slice(&body).unwrap();
    (status, error.code)
}

#[tokio::test]
async fn control_unauthorized_401() {
    let r = rig(false);
    let request = Request::builder()
        .method("GET")
        .uri("/v1/sessions")
        .body(Body::empty())
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();

    assert_eq!(
        error_code(response).await,
        (
            StatusCode::UNAUTHORIZED,
            super::ControlErrorCode::Unauthorized
        )
    );
}

#[tokio::test]
async fn control_scope_forbidden_403() {
    let r = rig(false);
    let no_scopes = token(&r, "");
    let request = Request::builder()
        .method("GET")
        .uri("/v1/fleet")
        .header("authorization", format!("Bearer {no_scopes}"))
        .body(Body::empty())
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();

    assert_eq!(
        error_code(response).await,
        (StatusCode::FORBIDDEN, super::ControlErrorCode::NoScope)
    );
    assert!(r.api.calls().is_empty());
}

#[tokio::test]
async fn control_malformed_json_400_code() {
    let r = rig(false);
    let admin = token(&r, "read,write,git,admin");
    let request = Request::builder()
        .method("POST")
        .uri("/v1/sessions")
        .header("authorization", format!("Bearer {admin}"))
        .header("content-type", "application/json")
        .body(Body::from("not json"))
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();

    assert_eq!(
        error_code(response).await,
        (StatusCode::BAD_REQUEST, super::ControlErrorCode::BadRequest)
    );
    assert!(r.api.calls().is_empty());
}

#[tokio::test]
async fn control_oversized_body_413() {
    let r = rig(false);
    let admin = token(&r, "read,write,git,admin");
    let request = Request::builder()
        .method("POST")
        .uri("/v1/sessions")
        .header("authorization", format!("Bearer {admin}"))
        .header("content-type", "application/json")
        .body(Body::from(vec![b' '; 3 * 1024 * 1024]))
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();

    assert_eq!(
        error_code(response).await,
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            super::ControlErrorCode::ResourceExhausted
        )
    );
    assert!(r.api.calls().is_empty());
}

#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn control_unknown_route_404() {
    let r = rig(false);
    let request = Request::builder()
        .method("GET")
        .uri("/v1/not-a-route")
        .body(Body::empty())
        .unwrap();
    let assembled =
        router(r.state.clone()).merge(tonic::service::Routes::default().into_axum_router());
    let response = super::http::normalize_assembled_router(assembled)
        .oneshot(request)
        .await
        .unwrap();

    assert_eq!(
        error_code(response).await,
        (StatusCode::NOT_FOUND, super::ControlErrorCode::NotFound)
    );
}

#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn retired_calendar_ingest_route_returns_control_not_found() {
    let r = rig(false);
    let admin = token(&r, "read,write,git,admin");
    let request = Request::builder()
        .method("POST")
        .uri("/v1/calendar/sources/fixture/events")
        .header("authorization", format!("Bearer {admin}"))
        .header("content-type", "application/json")
        .body(Body::from(r#"{"events":[]}"#))
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();

    assert_eq!(
        error_code(response).await,
        (StatusCode::NOT_FOUND, super::ControlErrorCode::NotFound)
    );
}

#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn assembled_control_router_keeps_tonic_fallback() {
    let r = rig(false);
    let assembled =
        router(r.state.clone()).merge(tonic::service::Routes::default().into_axum_router());
    let request = Request::builder()
        .method("POST")
        .uri("/unimplemented")
        .header("content-type", "application/grpc")
        .body(Body::empty())
        .unwrap();
    let response = super::http::normalize_assembled_router(assembled)
        .oneshot(request)
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("application/grpc"))
    );
}

#[tokio::test]
async fn control_json_rejections_keep_status_code_and_framework_diagnostic() {
    let r = rig(false);
    let admin = token(&r, "read,write,git,admin");
    for (content_type, body, expected_status) in [
        (
            Some("application/json"),
            "{}",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (None, "{}", StatusCode::UNSUPPORTED_MEDIA_TYPE),
    ] {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/v1/sessions")
            .header("authorization", format!("Bearer {admin}"));
        if let Some(content_type) = content_type {
            builder = builder.header("content-type", content_type);
        }
        let response = router(r.state.clone())
            .oneshot(builder.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let error: super::ErrorBody = serde_json::from_slice(&bytes).unwrap();

        assert_eq!(status, expected_status);
        assert_eq!(error.code, super::ControlErrorCode::BadRequest);
        assert!(!error.error.is_empty());
        assert_ne!(error.error, "malformed request");
    }
    assert!(r.api.calls().is_empty());
}

#[tokio::test]
async fn authenticated_service_resource_exhausted_keeps_typed_http_envelope() {
    let r = rig(false);
    r.api
        .fail_issues_list_with_resource_exhausted
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let read = token(&r, "read");
    let request = Request::builder()
        .method("GET")
        .uri("/v1/issues")
        .header("authorization", format!("Bearer {read}"))
        .body(Body::empty())
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let error: super::ErrorBody = serde_json::from_slice(&bytes).unwrap();

    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(error.code, super::ControlErrorCode::ResourceExhausted);
    assert_eq!(
        error.error,
        "resource exhausted: recording issue fixture queue is full"
    );
    assert_eq!(r.api.calls(), ["issues_list"]);
}

#[tokio::test]
async fn read_scope_covers_exactly_the_read_surface() {
    let r = rig(false);
    let read = token(&r, "read");
    for (method, path) in [
        ("GET", "/v1/sessions"),
        ("GET", "/v1/worktrees"),
        ("GET", "/v1/skills"),
        ("GET", "/v1/leases"),
        ("GET", "/v1/me"),
        ("GET", "/v1/fleet"),
        ("GET", "/v1/sessions/s1/snapshot"),
        ("GET", "/v1/agent/sessions"),
        ("GET", "/v1/git/status?worktree=%2Fw"),
        ("GET", "/v1/merge/list?worktree=%2Fw"),
        ("GET", "/v1/pr/status"),
    ] {
        assert_eq!(
            call(&r, method, path, Some(&read)).await,
            StatusCode::OK,
            "{method} {path} must be readable with read scope"
        );
    }
}

#[tokio::test]
async fn fleet_list_is_read_scoped_and_never_reaches_the_api_without_it() {
    let r = rig(false);
    let none = token(&r, "");
    assert_eq!(
        call(&r, "GET", "/v1/fleet", Some(&none)).await,
        StatusCode::FORBIDDEN
    );
    assert!(r.api.calls().is_empty(), "refusal happens before the trait");

    let read = token(&r, "read");
    let req = Request::builder()
        .method("GET")
        .uri("/v1/fleet")
        .header("authorization", format!("Bearer {read}"))
        .body(Body::empty())
        .unwrap();
    let response = router(r.state.clone()).oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["generated_ms"], 42);
    assert_eq!(value["view"]["rows"][0]["provider"], "fly");
    assert_eq!(r.api.calls(), ["fleet_list"]);
}

#[tokio::test]
async fn preview_fetch_requires_exec_scope_before_the_api() {
    let r = rig(false);
    let none = token(&r, "");
    assert_eq!(
        call(&r, "POST", "/v1/preview/fetch", Some(&none)).await,
        StatusCode::FORBIDDEN
    );
    assert!(r.api.calls().is_empty());

    let read = token(&r, "read");
    assert_eq!(
        router(r.state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/preview/fetch")
                    .header("authorization", format!("Bearer {read}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"url":"http://127.0.0.1:2375/containers/json"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert!(r.api.calls().is_empty());
}

#[tokio::test]
async fn preview_fetch_authenticates_before_decoding_its_bounded_body() {
    let r = rig(false);
    let none = token(&r, "");
    let request = |bearer: &str| {
        Request::builder()
            .method("POST")
            .uri("/v1/preview/fetch")
            .header("authorization", format!("Bearer {bearer}"))
            .header("content-type", "application/json")
            .body(Body::from("not json"))
            .unwrap()
    };
    let response = router(r.state.clone())
        .oneshot(request(&none))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(r.api.calls().is_empty());

    let exec = token(&r, "exec");
    let response = router(r.state.clone())
        .oneshot(request(&exec))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(r.api.calls().is_empty());
}

#[tokio::test]
async fn under_scoped_requests_are_rejected_with_zero_side_effects() {
    let r = rig(false);
    let read = token(&r, "read");
    // Write and git verbs with a read-only token: 403, and the API must have
    // recorded NO calls (rejection happens before the trait).
    for (method, path) in [
        ("POST", "/v1/sessions"),
        ("POST", "/v1/sessions/s1/input"),
        ("POST", "/v1/sessions/s1/resize"),
        ("POST", "/v1/sessions/s1/record"),
        ("POST", "/v1/sessions/s1/detach"),
        ("DELETE", "/v1/sessions/s1"),
        ("POST", "/v1/worktrees/open"),
        ("POST", "/v1/worktrees"),
        ("POST", "/v1/git/stage"),
        ("POST", "/v1/git/commit"),
        ("POST", "/v1/merge/add"),
        ("POST", "/v1/merge/clear"),
        ("POST", "/v1/notify"),
        ("POST", "/v1/pairings"),
        ("GET", "/v1/pairings"),
        ("DELETE", "/v1/pairings/x"),
        ("POST", "/v1/pairings/x/approve"),
    ] {
        assert_eq!(
            call(&r, method, path, Some(&read)).await,
            StatusCode::FORBIDDEN,
            "{method} {path} must be forbidden for read scope"
        );
    }
    assert_eq!(
        r.api.calls(),
        Vec::<String>::new(),
        "no API call may run for a rejected request"
    );
}

#[tokio::test]
async fn worktrees_list_needs_read_and_is_rejected_before_the_api() {
    let r = rig(false);
    // A token with no scopes at all: forbidden, and the fake saw nothing.
    let none = token(&r, "");
    assert_eq!(
        call(&r, "GET", "/v1/worktrees", Some(&none)).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(r.api.calls(), Vec::<String>::new());
    let read = token(&r, "read");
    assert_eq!(
        call(&r, "GET", "/v1/worktrees", Some(&read)).await,
        StatusCode::OK
    );
    assert_eq!(r.api.calls(), vec!["list_worktrees".to_string()]);
}

#[tokio::test]
async fn shared_layout_routes_enforce_read_and_write_scopes() {
    let r = rig(false);
    let none = token(&r, "");
    assert_eq!(
        call(&r, "GET", "/v1/sessions/s1/layout", Some(&none)).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(&r, "POST", "/v1/sessions/s1/layout", Some(&none)).await,
        StatusCode::FORBIDDEN
    );
    assert!(
        r.api.calls().is_empty(),
        "scope denial must precede the API"
    );

    let read = token(&r, "read");
    assert_eq!(
        call(&r, "POST", "/v1/sessions/s1/layout", Some(&read)).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(&r, "GET", "/v1/sessions/s1/layout", Some(&read)).await,
        StatusCode::OK
    );
    let write = token(&r, "write");
    assert_eq!(
        call(&r, "POST", "/v1/sessions/s1/layout", Some(&write)).await,
        StatusCode::OK
    );
    assert_eq!(
        r.api.calls(),
        ["shared_layout:s1", "apply_shared_layout:s1"]
    );
}

#[tokio::test]
async fn semantic_session_routes_deny_unrelated_scopes_before_the_api() {
    let r = rig(false);
    let git = token(&r, "git");
    assert_eq!(
        call(&r, "GET", "/v1/sessions/s1/model", Some(&git)).await,
        StatusCode::FORBIDDEN,
        "model read must reject a Git-only token"
    );
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let (subscribe_url, server) = layout_server(&r).await;
    let mut subscribe = subscribe_url.into_client_request().unwrap();
    subscribe
        .headers_mut()
        .insert("authorization", format!("Bearer {git}").parse().unwrap());
    let refused = tokio_tungstenite::connect_async(subscribe).await;
    match refused {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        other => panic!("expected scope refusal before WebSocket upgrade, got {other:?}"),
    }
    server.abort();
    let request = Request::builder()
        .method("POST")
        .uri("/v1/sessions/s1/layout/apply")
        .header("authorization", format!("Bearer {git}"))
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"session_id":"s1","expected_epoch":"e1","base_revision":0,"operation_id":"op1","operations":[]}"#,
        ))
        .unwrap();
    assert_eq!(
        router(r.state.clone())
            .oneshot(request)
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN,
        "layout mutation must reject a Git-only token"
    );
    let read = token(&r, "read");
    let read_only_apply = Request::builder()
        .method("POST")
        .uri("/v1/sessions/s1/layout/apply")
        .header("authorization", format!("Bearer {read}"))
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"session_id":"s1","expected_epoch":"e1","base_revision":0,"operation_id":"op2","operations":[]}"#,
        ))
        .unwrap();
    assert_eq!(
        router(r.state.clone())
            .oneshot(read_only_apply)
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN,
        "read-only pairing must not apply layout"
    );
    assert!(
        r.api.calls().is_empty(),
        "scope denial must precede the API"
    );
}

#[tokio::test]
async fn shared_layout_update_must_match_the_route_session() {
    let r = rig(false);
    let write = token(&r, "write");
    let request = Request::builder()
        .method("POST")
        .uri("/v1/sessions/s1/layout")
        .header("authorization", format!("Bearer {write}"))
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"session_id":"s2","expected_epoch":"epoch","expected_sequence":0,"panes":["s2"]}"#,
        ))
        .unwrap();
    assert_eq!(
        router(r.state.clone())
            .oneshot(request)
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert!(
        r.api.calls().is_empty(),
        "mismatched session must not reach the API"
    );
}

#[test]
fn semantic_layout_stream_checks_snapshot_identity_and_keeps_focus_private() {
    let mismatched = super::SessionModel {
        session_id: "other-session".into(),
        revision: 4,
        model: serde_json::json!({"private": true}),
    };
    assert!(!layout_model_matches_session(&mismatched, "s1"));

    let focus = EventFrame::FocusChanged(thegn_core::control_wire::FocusChanged {
        session_id: "s1".into(),
        pane: Some(7),
    });
    // Two subscribers to the same session must both be excluded: this frame
    // describes the origin client's local view, not shared session state.
    for (_client, session) in [("client-a", "s1"), ("client-b", "s1")] {
        assert!(matching_layout_delta(&focus, session, 4).is_none());
    }
}

#[tokio::test]
async fn semantic_layout_stream_rejects_mismatched_snapshot_before_upgrade() {
    let r = rig(false);
    *r.api.semantic_model.lock().unwrap() = Some(super::SessionModel {
        session_id: "other-session".into(),
        revision: 4,
        model: serde_json::json!({"private": true}),
    });
    let read = token(&r, "read");
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let (subscribe_url, server) = layout_server(&r).await;
    let mut subscribe = subscribe_url.into_client_request().unwrap();
    subscribe
        .headers_mut()
        .insert("authorization", format!("Bearer {read}").parse().unwrap());
    let refused = tokio_tungstenite::connect_async(subscribe).await;
    match refused {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
        other => panic!("mismatched model must be refused before WebSocket upgrade: {other:?}"),
    }
    server.abort();
    assert_eq!(r.api.calls(), ["session_model:s1"]);
}

#[tokio::test]
async fn folder_assignment_requires_git_scope_and_reaches_the_control_api() {
    let r = rig(false);
    let read = token(&r, "read");
    assert_eq!(
        call(&r, "POST", "/v1/worktrees/folder", Some(&read)).await,
        StatusCode::FORBIDDEN
    );
    assert!(
        r.api.calls().is_empty(),
        "scope denial must precede the API"
    );

    let git = token(&r, "git");
    assert_eq!(
        call(&r, "POST", "/v1/worktrees/folder", Some(&git)).await,
        StatusCode::OK
    );
    assert_eq!(r.api.calls(), ["folder_assign:/w:Some(\"Agents\")"]);

    // A write token alone is not enough: folder assignment is Git-scoped.
    let write = token(&r, "write");
    assert_eq!(
        call(&r, "POST", "/v1/worktrees/folder", Some(&write)).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(r.api.calls().len(), 1, "write token must not reach the API");
}

#[tokio::test]
async fn sandbox_profile_set_requires_admin_and_read_requires_read() {
    let r = rig(false);
    let read = token(&r, "read");
    assert_eq!(
        call(
            &r,
            "GET",
            "/v1/worktrees/sandbox-profile?worktree=%2Fw",
            Some(&read)
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(r.api.calls(), ["sandbox_profile:/w"]);
    assert_eq!(
        call(&r, "POST", "/v1/worktrees/sandbox-profile/set", Some(&read)).await,
        StatusCode::FORBIDDEN
    );
    let git = token(&r, "git");
    assert_eq!(
        call(&r, "POST", "/v1/worktrees/sandbox-profile/set", Some(&git)).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        r.api.calls().len(),
        1,
        "denied tokens must not reach the API"
    );

    let admin = token(&r, "admin");
    assert_eq!(
        call(
            &r,
            "POST",
            "/v1/worktrees/sandbox-profile/set",
            Some(&admin)
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        r.api.calls(),
        [
            "sandbox_profile:/w",
            "sandbox_profile_set:/w:Some(\"sealed\")"
        ]
    );
}

async fn post_folder(r: &Rig, bearer: &str, body: &'static str) -> StatusCode {
    let req = Request::builder()
        .method("POST")
        .uri("/v1/worktrees/folder")
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    router(r.state.clone()).oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn folder_assignment_shape_is_strict_and_clearing_is_explicit() {
    let r = rig(false);
    let git = token(&r, "git");
    // Misspelled field, empty body, neither, both: all rejected before the API.
    for body in [
        r#"{"worktree":"/w","folder":"A","clera":true}"#,
        r#"{}"#,
        r#"{"worktree":"/w"}"#,
        r#"{"worktree":"/w","folder":"A","clear":true}"#,
    ] {
        let status = post_folder(&r, &git, body).await;
        assert!(status.is_client_error(), "{body} -> {status}");
    }
    assert!(r.api.calls().is_empty());
    assert_eq!(
        post_folder(&r, &git, r#"{"worktree":"/w","clear":true}"#).await,
        StatusCode::OK
    );
    assert_eq!(r.api.calls(), ["folder_assign:/w:None"]);
}

#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn grpc_folder_assignment_requires_git_scope() {
    use super::grpc::{GrpcControl, proto};
    use proto::control_server::Control;
    use thegn_core::store::ControlStore;

    let r = rig(false);
    let grpc = GrpcControl {
        api: r.api.clone(),
        store: r.db.clone() as Arc<Mutex<dyn ControlStore + Send>>,
        shutdown: r.state.shutdown.clone(),
        local_admin: false,
        daemon_euid: None,
        lead_listener: false,
        lead_token_ttl_secs: 0,
        server_label: "test thegn".into(),
    };
    let req = |scope: &str, clear: bool, folder: Option<&str>| {
        let token = token(&r, scope);
        let mut request = tonic::Request::new(proto::AssignWorktreeFolderRequest {
            worktree: "/w".into(),
            folder: folder.map(str::to_string),
            clear,
        });
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        request
    };
    for scope in ["read", "write"] {
        let error = grpc
            .assign_worktree_folder(req(scope, true, None))
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::PermissionDenied, "{scope}");
    }
    assert!(r.api.calls().is_empty(), "denial must not reach the API");
    let error = grpc
        .assign_worktree_folder(req("git", false, None))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    grpc.assign_worktree_folder(req("git", true, None))
        .await
        .unwrap();
    assert_eq!(r.api.calls(), ["folder_assign:/w:None"]);
}

#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn grpc_new_surface_handlers_match_http_scopes_shapes_and_bounds() {
    use super::grpc::{GrpcControl, proto};
    use proto::control_server::Control;
    use thegn_core::store::ControlStore;

    let r = rig(false);
    let grpc = GrpcControl {
        api: r.api.clone(),
        store: r.db.clone() as Arc<Mutex<dyn ControlStore + Send>>,
        shutdown: r.state.shutdown.clone(),
        local_admin: false,
        daemon_euid: None,
        lead_listener: false,
        lead_token_ttl_secs: 0,
        server_label: "test thegn".into(),
    };
    macro_rules! request {
        ($token:expr, $request:expr) => {{
            let mut request = tonic::Request::new($request);
            request.metadata_mut().insert(
                "authorization",
                format!("Bearer {}", $token).parse().unwrap(),
            );
            request
        }};
    }
    let read = token(&r, "read");
    let write = token(&r, "write");
    let none = token(&r, "");
    let git = token(&r, "git");

    let agent_request = proto::AgentSessionsRequest {
        worktree: "/w".into(),
        harness: "claude".into(),
    };
    assert_eq!(
        grpc.agent_sessions(request!(&none, agent_request.clone()))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    let agent_reply = grpc
        .agent_sessions(request!(&read, agent_request))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(agent_reply.sessions.len(), 1);
    assert_eq!(agent_reply.sessions[0].id, "native-1");
    let too_large = proto::AgentSessionsRequest {
        worktree: "x".repeat(64 * 1024 + 1),
        harness: String::new(),
    };
    assert_eq!(
        grpc.agent_sessions(request!(&read, too_large))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::ResourceExhausted
    );
    assert_eq!(
        grpc.agent_sessions(request!(
            &read,
            proto::AgentSessionsRequest {
                worktree: String::new(),
                harness: "missing".into(),
            }
        ))
        .await
        .unwrap_err()
        .code(),
        tonic::Code::NotFound
    );

    let record_request = proto::SessionsRecordRequest {
        session: "s1".into(),
        op: "start".into(),
    };
    assert_eq!(
        grpc.sessions_record(request!(&read, record_request.clone()))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    let record_reply = grpc
        .sessions_record(request!(&write, record_request))
        .await
        .unwrap()
        .into_inner();
    assert!(record_reply.recording);
    assert_eq!(record_reply.path.as_deref(), Some("/tmp/session.cast"));
    assert_eq!(record_reply.bytes, 17);
    assert_eq!(
        grpc.sessions_record(request!(
            &write,
            proto::SessionsRecordRequest {
                session: "s1".into(),
                op: "bogus".into(),
            }
        ))
        .await
        .unwrap_err()
        .code(),
        tonic::Code::InvalidArgument
    );
    assert_eq!(
        grpc.sessions_record(request!(
            &write,
            proto::SessionsRecordRequest {
                session: "missing".into(),
                op: "status".into(),
            }
        ))
        .await
        .unwrap_err()
        .code(),
        tonic::Code::NotFound
    );

    let create_request = proto::WorktreesCreateRequest {
        repo: Some("/r".into()),
        issue: None,
        branch: Some("feature-x".into()),
    };
    assert_eq!(
        grpc.worktrees_create(request!(&read, create_request.clone()))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    let created = grpc
        .worktrees_create(request!(&git, create_request))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(created.path, "/w/new");
    assert_eq!(created.branch, "feature-x");
    assert_eq!(
        grpc.worktrees_create(request!(
            &git,
            proto::WorktreesCreateRequest {
                repo: None,
                issue: None,
                branch: Some("missing".into()),
            }
        ))
        .await
        .unwrap_err()
        .code(),
        tonic::Code::NotFound
    );
    assert_eq!(
        grpc.worktrees_create(request!(
            &git,
            proto::WorktreesCreateRequest {
                repo: None,
                issue: None,
                branch: Some("x".repeat(64 * 1024 + 1)),
            }
        ))
        .await
        .unwrap_err()
        .code(),
        tonic::Code::ResourceExhausted
    );

    assert_eq!(
        r.api.calls(),
        [
            "agent_sessions:Some(\"/w\"):Some(\"claude\")",
            "agent_sessions:None:Some(\"missing\")",
            "record_session:s1:Start",
            "record_session:missing:Status",
            "worktree_create:Some(\"/r\"):None:Some(\"feature-x\")",
            "worktree_create:None:None:Some(\"missing\")",
        ]
    );
}

/// THE-3417 guard: a route-to-host token (the only target-bound credential)
/// holds just `merge_add`, so every gRPC session verb, `split` included, is
/// refused by the scope check before the API — the same as its HTTP twin.
/// Target binding only narrows `merge.add`/`merge.drain`. gRPC has no
/// `merge.drain` RPC and checks `merge.add` in `authed_merge_add`.
#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn grpc_session_verbs_refuse_a_route_to_host_token_like_http() {
    use super::grpc::{GrpcControl, proto};
    use proto::control_server::Control;
    use thegn_core::store::ControlStore;

    let r = rig(false);
    let grpc = GrpcControl {
        api: r.api.clone(),
        store: r.db.clone() as Arc<Mutex<dyn ControlStore + Send>>,
        shutdown: r.state.shutdown.clone(),
        local_admin: false,
        daemon_euid: None,
        lead_listener: false,
        lead_token_ttl_secs: 0,
        server_label: "test thegn".into(),
    };
    let bound = token_with_label(
        &r,
        "merge_add",
        RouteToHostTokenBinding {
            owner: "provider/account/sandbox-a".into(),
            worktree: "/w".into(),
        }
        .label(),
    );
    fn authed<T>(bearer: &str, msg: T) -> tonic::Request<T> {
        let mut request = tonic::Request::new(msg);
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {bearer}").parse().unwrap());
        request
    }
    let denied = |status: tonic::Status| status.code() == tonic::Code::PermissionDenied;
    let split = proto::SplitRequest {
        session: "s1".into(),
        ..Default::default()
    };
    assert!(denied(grpc.split(authed(&bound, split)).await.unwrap_err()));
    let fork = proto::ForkSessionRequest {
        session: "s1".into(),
        ..Default::default()
    };
    assert!(denied(
        grpc.fork_session(authed(&bound, fork)).await.unwrap_err()
    ));
    let kill = proto::KillSessionRequest {
        session: "s1".into(),
    };
    assert!(denied(
        grpc.kill_session(authed(&bound, kill)).await.unwrap_err()
    ));
    let input = proto::SendInputRequest {
        session: "s1".into(),
        bytes: b"x".to_vec(),
    };
    assert!(denied(
        grpc.send_input(authed(&bound, input)).await.unwrap_err()
    ));
    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());

    // The HTTP twin refuses the same token on the same session.
    let (status, _) = post_json(
        &r,
        "/v1/sessions/s1/split",
        &bound,
        serde_json::json!({"dir": "right", "argv": []}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());
}

#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn grpc_mcp_proxy_reload_requires_write_before_calling_api() {
    use super::grpc::{GrpcControl, proto};
    use proto::control_server::Control;
    use thegn_core::store::ControlStore;

    let r = rig(false);
    let grpc = GrpcControl {
        api: r.api.clone(),
        store: r.db.clone() as Arc<Mutex<dyn ControlStore + Send>>,
        shutdown: r.state.shutdown.clone(),
        local_admin: false,
        daemon_euid: None,
        lead_listener: false,
        lead_token_ttl_secs: 0,
        server_label: "test thegn".into(),
    };
    let bearer = token(&r, "read");
    let mut request = tonic::Request::new(proto::McpProxyReloadRequest {});
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {bearer}").parse().unwrap());
    let error = grpc.mcp_proxy_reload(request).await.unwrap_err();
    assert_eq!(error.code(), tonic::Code::PermissionDenied);
    assert!(r.api.calls().is_empty(), "denial must not reach the API");

    let read = token(&r, "read");
    let mut status_request = tonic::Request::new(proto::McpProxyStatusRequest {});
    status_request
        .metadata_mut()
        .insert("authorization", format!("Bearer {read}").parse().unwrap());
    let status = grpc.mcp_proxy_status(status_request).await.unwrap();
    let status_json: serde_json::Value =
        serde_json::from_str(&status.into_inner().status_json).unwrap();
    assert_eq!(status_json["enabled"], true);

    let writer = token(&r, "write");
    let mut reload_request = tonic::Request::new(proto::McpProxyReloadRequest {});
    reload_request
        .metadata_mut()
        .insert("authorization", format!("Bearer {writer}").parse().unwrap());
    let report = grpc.mcp_proxy_reload(reload_request).await.unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&report.into_inner().report_json).unwrap()["tools_changed"],
        false
    );
    assert_eq!(r.api.calls(), ["mcp_proxy_status", "mcp_proxy_reload"]);
}

#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn grpc_issue_handlers_authenticate_and_forward_context() {
    use super::grpc::{GrpcControl, proto};
    use proto::control_server::Control;
    use thegn_core::store::ControlStore;

    let r = rig(false);
    let grpc = GrpcControl {
        api: r.api.clone(),
        store: r.db.clone() as Arc<Mutex<dyn ControlStore + Send>>,
        shutdown: r.state.shutdown.clone(),
        local_admin: false,
        daemon_euid: None,
        lead_listener: false,
        lead_token_ttl_secs: 0,
        server_label: "test thegn".into(),
    };
    let bearer = token(&r, "read");
    let mut list_request = tonic::Request::new(proto::IssuesListRequest {
        status: vec!["todo".into()],
        limit: 3,
        project: "project-1".into(),
        query: "needle".into(),
        repo: "/tmp/repo".into(),
        cursor: Some("page-2".into()),
    });
    list_request
        .metadata_mut()
        .insert("authorization", format!("Bearer {bearer}").parse().unwrap());
    assert_eq!(
        grpc.issues_list(list_request).await.unwrap_err().code(),
        tonic::Code::Unimplemented
    );

    let mut get_request = tonic::Request::new(proto::IssuesGetRequest {
        id: "linear:ABC-1".into(),
        repo: "/tmp/repo".into(),
        account: "work".into(),
    });
    get_request
        .metadata_mut()
        .insert("authorization", format!("Bearer {bearer}").parse().unwrap());
    assert_eq!(
        grpc.issues_get(get_request).await.unwrap_err().code(),
        tonic::Code::Unimplemented
    );
    assert_eq!(
        r.api.calls(),
        [
            "issues_list:repo=/tmp/repo",
            "issues_get:linear:ABC-1:repo=/tmp/repo:account=work"
        ]
    );
    let filters = r.api.issue_filters.lock().unwrap();
    assert_eq!(filters[0].statuses, [thegn_core::issue::IssueStatus::Todo]);
    assert_eq!(filters[0].limit, 3);
    assert_eq!(filters[0].project_id.as_deref(), Some("project-1"));
    assert_eq!(filters[0].query.as_deref(), Some("needle"));
    assert_eq!(filters[0].cursor.as_deref(), Some("page-2"));
}

#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn grpc_agent_write_and_dispatch_handlers_match_http_auth_and_shapes() {
    use super::grpc::{GrpcControl, proto};
    use proto::control_server::Control;
    use thegn_core::store::ControlStore;

    let r = rig(false);
    let grpc = GrpcControl {
        api: r.api.clone(),
        store: r.db.clone() as Arc<Mutex<dyn ControlStore + Send>>,
        shutdown: r.state.shutdown.clone(),
        local_admin: false,
        daemon_euid: None,
        lead_listener: false,
        lead_token_ttl_secs: 0,
        server_label: "test thegn".into(),
    };
    macro_rules! request {
        ($token:expr, $request:expr) => {{
            let mut request = tonic::Request::new($request);
            request.metadata_mut().insert(
                "authorization",
                format!("Bearer {}", $token).parse().unwrap(),
            );
            request
        }};
    }
    let read = token(&r, "read");
    let write = token(&r, "write");
    let merge_only = token(&r, "merge_add");

    let update = proto::IssuesUpdateRequest {
        id: "linear:ABC-1".into(),
        patch: Some(proto::IssuePatch {
            status: Some("in_progress".into()),
            title: Some("new title".into()),
            assignee_me: Some(true),
            priority: Some("high".into()),
        }),
        repo: "/tmp/repo".into(),
        account: "work".into(),
    };
    assert_eq!(
        grpc.issues_update(request!(&read, update.clone()))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    assert!(r.api.calls().is_empty(), "denial must not reach the API");
    assert_eq!(
        grpc.issues_update(request!(&write, update))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::Unimplemented
    );
    let patch = r.api.issue_patches.lock().unwrap().pop().unwrap();
    assert_eq!(
        patch.status,
        Some(thegn_core::issue::IssueStatus::InProgress)
    );
    assert_eq!(patch.title.as_deref(), Some("new title"));
    assert_eq!(patch.assignee_me, Some(true));
    assert_eq!(patch.priority, Some(thegn_core::issue::IssuePriority::High));

    let comment = proto::IssuesCommentRequest {
        id: "linear:ABC-1".into(),
        body: "done".into(),
        repo: "/tmp/repo".into(),
        account: "work".into(),
    };
    assert_eq!(
        grpc.issues_comment(request!(&read, comment.clone()))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        grpc.issues_comment(request!(&write, comment))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::Unimplemented
    );

    let list = proto::DispatchesListRequest {
        before: Some(7),
        limit: 5,
    };
    assert_eq!(
        grpc.dispatches_list(request!(&merge_only, list))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    let list_reply = grpc
        .dispatches_list(request!(&read, list))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(list_reply.dispatches_json, "[]");
    assert!(!list_reply.truncated);
    assert_eq!(list_reply.next_before, None);

    let invalid_limit = proto::DispatchesListRequest {
        before: None,
        limit: 4097,
    };
    assert_eq!(
        grpc.dispatches_list(request!(&read, invalid_limit))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::InvalidArgument
    );

    let put = proto::DispatchesPutRequest {
        issue_id: "linear:ABC-1".into(),
        worktree_path: "/tmp/wt".into(),
        agent_name: "coder".into(),
        stage: Some("code".into()),
        parent_id: Some(4),
        session_id: Some("session-1".into()),
        artifact_path: Some("handoff.md".into()),
        lead: Some(proto::DispatchLead {
            lease: "repo:linear:ABC-1".into(),
            owner: "lead".into(),
            lease_gen: Some(2),
        }),
    };
    assert_eq!(
        grpc.dispatches_put(request!(&read, put.clone()))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        grpc.dispatches_put(request!(&write, put))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::Unimplemented
    );

    let set_status = proto::DispatchesSetStatusRequest {
        id: 42,
        status: "running".into(),
        lead: None,
    };
    assert_eq!(
        grpc.dispatches_set_status(request!(&read, set_status.clone()))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    let status = grpc
        .dispatches_set_status(request!(&write, set_status))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(status.id, 42);
    assert_eq!(status.status, "running");

    assert_eq!(
        r.api.calls(),
        [
            "issues_update:linear:ABC-1:repo=/tmp/repo:account=work:title=new title",
            "issues_comment:linear:ABC-1:repo=/tmp/repo:account=work:body=done",
            "dispatches_list:before=Some(7):limit=5",
            "dispatch_put:linear:ABC-1:/tmp/wt:coder:Some(DispatchLeadReq { lease: \"repo:linear:ABC-1\", owner: \"lead\", lease_gen: Some(2) })",
            "dispatch_set_status:42:running",
        ]
    );
}

#[tokio::test]
async fn skills_list_is_metadata_only_and_read_scoped() {
    let r = rig(false);
    let none = token(&r, "");
    assert_eq!(
        call(&r, "GET", "/v1/skills", Some(&none)).await,
        StatusCode::FORBIDDEN
    );
    assert!(r.api.calls().is_empty());
    let read = token(&r, "read");
    let req = Request::builder()
        .method("GET")
        .uri("/v1/skills")
        .header("authorization", format!("Bearer {read}"))
        .body(Body::empty())
        .unwrap();
    let response = router(r.state.clone()).oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["skills"][0]["name"], "mq");
    assert!(value.get("worktree").is_none());
    assert_eq!(r.api.calls(), ["list_skills"]);
}

#[tokio::test]
async fn git_scope_commits_but_cannot_type_into_terminals() {
    let r = rig(false);
    let git = token(&r, "git");
    // The mobile stage/commit contract: git scope routes stage/commit…
    assert_eq!(
        call(&r, "POST", "/v1/git/stage", Some(&git)).await,
        StatusCode::OK
    );
    assert_eq!(
        call(&r, "POST", "/v1/git/commit", Some(&git)).await,
        StatusCode::OK
    );
    // …and the git-adjacent merge add/clear verbs.
    assert_eq!(
        call(&r, "POST", "/v1/merge/add", Some(&git)).await,
        StatusCode::OK
    );
    assert_eq!(
        call(&r, "POST", "/v1/merge/clear", Some(&git)).await,
        StatusCode::OK
    );
    assert_eq!(
        r.api.calls(),
        vec![
            "git_stage".to_string(),
            "git_commit".to_string(),
            "merge_add".to_string(),
            "merge_clear".to_string(),
        ]
    );
    // …but must NOT reach a terminal (Git ⊅ Write) or admin surface.
    assert_eq!(
        call(&r, "POST", "/v1/sessions/s1/input", Some(&git)).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(&r, "GET", "/v1/pairings", Some(&git)).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(r.api.calls().len(), 4, "rejections added no calls");
}

#[tokio::test]
async fn merge_add_scope_reaches_only_the_return_route() {
    let r = rig(false);
    let token = token(&r, "merge_add");
    assert_eq!(
        call(&r, "POST", "/v1/merge/add", Some(&token)).await,
        StatusCode::FORBIDDEN,
        "a generic MergeAdd token has no worktree binding and must fail closed"
    );
    for (method, path) in [
        ("GET", "/v1/merge/list?worktree=%2Fw"),
        ("POST", "/v1/merge/clear"),
        ("POST", "/v1/git/stage"),
        ("POST", "/v1/git/commit"),
        ("GET", "/v1/worktrees"),
    ] {
        assert_eq!(
            call(&r, method, path, Some(&token)).await,
            StatusCode::FORBIDDEN,
            "{method} {path} escaped the merge-add-only grant"
        );
    }
    assert!(
        r.api.calls().is_empty(),
        "rejections must not reach the API"
    );
}

#[tokio::test]
async fn route_to_host_token_cannot_enqueue_another_remote_or_local_worktree() {
    let r = rig(false);
    let token = token_with_label(
        &r,
        "merge_add",
        RouteToHostTokenBinding {
            owner: "provider/account/sandbox-a".into(),
            worktree: "/opaque/remote-a".into(),
        }
        .label(),
    );

    assert_eq!(
        merge_add_for(&r, &token, "/opaque/remote-a").await,
        StatusCode::OK
    );
    assert_eq!(
        merge_add_for(&r, &token, "/opaque/remote-b").await,
        StatusCode::FORBIDDEN,
        "a route token must not enqueue another remote worktree"
    );
    assert_eq!(
        merge_add_for(&r, &token, "/host/local-worktree").await,
        StatusCode::FORBIDDEN,
        "a route token must not enqueue a registered local worktree"
    );
    assert_eq!(r.api.calls(), ["merge_add"]);
}

#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn grpc_generic_merge_add_token_without_a_worktree_binding_fails_closed() {
    use super::grpc::{GrpcControl, proto};
    use proto::control_server::Control;
    use thegn_core::control::Verb;
    use thegn_core::store::ControlStore;

    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    let token = token(&r, "merge_add");
    let grpc = GrpcControl {
        api: r.api.clone(),
        store: r.db.clone() as Arc<Mutex<dyn ControlStore + Send>>,
        shutdown: r.state.shutdown.clone(),
        local_admin: false,
        daemon_euid: None,
        lead_listener: false,
        lead_token_ttl_secs: 0,
        server_label: "test thegn".into(),
    };
    let mut request = tonic::Request::new(proto::MergeAddRequest {
        worktree: "/host/local-worktree".into(),
    });
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());

    let error = grpc.merge_add(request).await.unwrap_err();
    assert_eq!(error.code(), tonic::Code::PermissionDenied);
    assert!(error.message().contains("not authorized for this worktree"));
    assert!(r.api.calls().is_empty(), "rejection must not reach the API");
    assert_eq!(
        audit_resource(&captured.records(), Verb::MergeAdd, "no_scope").as_deref(),
        Some(""),
        "the scope check uses the supplied worktree without logging it"
    );
}

#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn grpc_attach_and_events_end_with_permission_denied_after_revocation() {
    use super::grpc::{GrpcControl, proto};
    use futures_util::StreamExt as _;
    use proto::control_server::Control;
    use thegn_core::store::ControlStore;

    let r = rig(false);
    r.api
        .keep_attach_open
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let minted = auth::mint(
        TokenKind::Control,
        ScopeSet::parse("admin"),
        "grpc stream revocation",
        None,
        None,
        1_000,
    );
    let pairing_id = minted.row.pairing_id.clone();
    r.db.lock().unwrap().put_pairing(&minted.row).unwrap();
    let grpc = GrpcControl {
        api: r.api.clone(),
        store: r.db.clone() as Arc<Mutex<dyn ControlStore + Send>>,
        shutdown: r.state.shutdown.clone(),
        local_admin: false,
        daemon_euid: None,
        lead_listener: false,
        lead_token_ttl_secs: 0,
        server_label: "test thegn".into(),
    };
    let mut events_request = tonic::Request::new(proto::EventsRequest {
        kinds: Vec::new(),
        session: String::new(),
        signal_lag: false,
    });
    events_request.metadata_mut().insert(
        "authorization",
        format!("Bearer {}", minted.token).parse().unwrap(),
    );
    let mut events = grpc.events(events_request).await.unwrap().into_inner();
    let mut attach_request = tonic::Request::new(proto::AttachRequest {
        client_id: "grpc-revoke-test".into(),
        session: "s1".into(),
        observer: false,
        rows: 24,
        cols: 80,
    });
    attach_request.metadata_mut().insert(
        "authorization",
        format!("Bearer {}", minted.token).parse().unwrap(),
    );
    let mut attach = grpc.attach(attach_request).await.unwrap().into_inner();
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        events.next().await.expect("gRPC events hello").unwrap();
        attach.next().await.expect("gRPC attach snapshot").unwrap();
    })
    .await
    .expect("gRPC stream bootstrap deadline");

    r.db.lock()
        .unwrap()
        .revoke_pairing(&pairing_id, super::http::now_ms())
        .unwrap();
    for stream in [&mut events, &mut attach] {
        let item = tokio::time::timeout(std::time::Duration::from_secs(3), stream.next())
            .await
            .expect("revoked gRPC stream deadline")
            .expect("gRPC stream should return a terminal status");
        assert_eq!(item.unwrap_err().code(), tonic::Code::PermissionDenied);
    }
}

#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn grpc_events_stream_ends_when_shutdown_is_cancelled() {
    use super::grpc::proto::{self, control_server::Control as _};
    use futures_util::StreamExt as _;

    let r = rig(false);
    let grpc = grpc_rig(&r);
    let request = grpc_request(
        &r,
        "read",
        proto::EventsRequest {
            kinds: Vec::new(),
            session: String::new(),
            signal_lag: false,
        },
    );
    let mut events = grpc.events(request).await.unwrap().into_inner();
    events.next().await.expect("gRPC events hello").unwrap();

    r.state.shutdown.cancel();
    let ended = tokio::time::timeout(std::time::Duration::from_secs(1), events.next())
        .await
        .expect("gRPC event stream shutdown deadline");
    assert!(
        ended.is_none(),
        "shutdown should close the gRPC event stream"
    );
}

#[tokio::test]
async fn sse_observer_starts_with_the_same_mandatory_hello_as_other_transports() {
    let r = rig(false);
    let read = token(&r, "read");
    let request = Request::builder()
        .method("GET")
        .uri("/v1/events/sse?kinds=activity")
        .header("authorization", format!("Bearer {read}"))
        .body(Body::empty())
        .unwrap();
    let mut response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let frame = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        response.body_mut().frame(),
    )
    .await
    .expect("SSE hello deadline")
    .expect("SSE body open")
    .expect("SSE body frame");
    let data = frame.into_data().expect("SSE data frame");
    let text = String::from_utf8(data.to_vec()).unwrap();
    assert!(
        text.contains("event:hello") || text.contains("event: hello"),
        "{text:?}"
    );
    assert!(text.contains(r#""kind":"hello""#), "{text:?}");
}

#[tokio::test]
async fn sse_observer_terminates_when_pairing_expires() {
    use thegn_core::store::ControlStore as _;

    let r = rig(false);
    let now = super::http::now_ms();
    let minted = auth::mint(
        TokenKind::Control,
        ScopeSet::parse("read"),
        "sse expiry test",
        None,
        Some(now + 250),
        now,
    );
    r.db.lock().unwrap().put_pairing(&minted.row).unwrap();
    let request = Request::builder()
        .method("GET")
        .uri("/v1/events/sse")
        .header("authorization", format!("Bearer {}", minted.token))
        .body(Body::empty())
        .unwrap();
    let mut response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response
        .body_mut()
        .frame()
        .await
        .expect("SSE hello frame")
        .expect("valid SSE hello");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let ended = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if response.body_mut().frame().await.is_none() {
                break;
            }
        }
    })
    .await;
    assert!(
        ended.is_ok(),
        "expired SSE stream should terminate promptly"
    );
}

#[tokio::test]
async fn sse_observer_terminates_when_shutdown_is_cancelled() {
    let r = rig(false);
    let read = token(&r, "read");
    let request = Request::builder()
        .method("GET")
        .uri("/v1/events/sse")
        .header("authorization", format!("Bearer {read}"))
        .body(Body::empty())
        .unwrap();
    let mut response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response
        .body_mut()
        .frame()
        .await
        .expect("SSE hello frame")
        .expect("valid SSE hello");

    r.state.shutdown.cancel();
    let ended = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        response.body_mut().frame(),
    )
    .await
    .expect("SSE shutdown deadline");
    assert!(ended.is_none(), "shutdown should close the SSE body");
}

#[tokio::test]
async fn sse_rejects_attach_only_filters_as_bad_requests() {
    let r = rig(false);
    let read = token(&r, "read");
    for path in [
        "/v1/events/sse?kinds=snapshot",
        "/v1/events/sse?kinds=delta",
    ] {
        let request = Request::builder()
            .method("GET")
            .uri(path)
            .header("authorization", format!("Bearer {read}"))
            .body(Body::empty())
            .unwrap();
        let response = router(r.state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let error: super::ErrorBody = serde_json::from_slice(&body).unwrap();
        assert_eq!(error.code, super::ControlErrorCode::BadRequest);
        assert!(error.error.contains("supported observer kinds:"));
    }
}

#[tokio::test]
async fn event_websocket_close_after_hello_releases_receiver_and_repeated_connections() {
    use futures_util::StreamExt as _;

    let r = rig(false);
    let token = token(&r, "read");
    let (url, server) = event_server(&r).await;
    let metrics = r.state.event_streams.clone();
    for _ in 0..24 {
        let mut stream = connect_event_stream(&url, &token).await;
        receive_hello(&mut stream).await;
        wait_for_active(&metrics, 1).await;
        assert_eq!(r.api.event_receivers(), 1);
        stream.close(None).await.unwrap();
        let closed = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
            .await
            .expect("server must release the closed peer promptly");
        assert!(
            closed.is_none()
                || matches!(
                    closed,
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_)))
                )
        );
        wait_for_active(&metrics, 0).await;
        assert_eq!(r.api.event_receivers(), 0);
    }
    assert_eq!(metrics.active(), 0);
    assert_eq!(metrics.rejected(), 0);
    server.abort();
}

#[tokio::test]
async fn event_websocket_answers_ping_and_discards_client_data() {
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::Message;

    let r = rig(false);
    let token = token(&r, "read");
    let (url, server) = event_server(&r).await;
    let mut stream = connect_event_stream(&url, &token).await;
    receive_hello(&mut stream).await;
    stream
        .send(Message::Text("must be ignored".into()))
        .await
        .unwrap();
    stream.send(Message::Ping(vec![7, 8].into())).await.unwrap();
    let pong = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
        .await
        .expect("pong deadline")
        .expect("pong frame")
        .unwrap();
    assert_eq!(pong, Message::Pong(vec![7, 8].into()));
    // `Vec::<String>::new()`, not `[]`: an empty array literal leaves the
    // element type uninferable (E0282). This is the file's own idiom elsewhere.
    assert_eq!(
        r.api.calls(),
        Vec::<String>::new(),
        "client data must not invoke control APIs"
    );

    r.api.publish(EventFrame::Sessions);
    let event = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
        .await
        .expect("event delivery deadline")
        .expect("event frame")
        .unwrap();
    assert!(matches!(event, Message::Binary(_)));
    stream.close(None).await.unwrap();
    wait_for_active(&r.state.event_streams, 0).await;
    server.abort();
}

#[tokio::test]
async fn event_websocket_skips_oversized_event_and_continues_on_same_socket() {
    use futures_util::StreamExt as _;
    use tokio_tungstenite::tungstenite::Message;

    let r = rig(false);
    let token = token(&r, "read");
    let (url, server) = event_server(&r).await;
    let mut stream = connect_event_stream(&url, &token).await;
    receive_hello(&mut stream).await;

    r.api.publish(EventFrame::Activity {
        json: "x".repeat(thegn_core::control_wire::MAX_WIRE_PAYLOAD + 1),
    });
    r.api.publish(EventFrame::Sessions);

    let message = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
        .await
        .expect("valid event after oversized event deadline")
        .expect("subscription must remain open")
        .unwrap();
    let Message::Binary(bytes) = message else {
        panic!("expected the valid binary event, got {message:?}");
    };
    assert_eq!(
        thegn_core::control_wire::EventDecoder::decode_message(&bytes),
        Ok(EventFrame::Sessions)
    );

    stream.close(None).await.unwrap();
    wait_for_active(&r.state.event_streams, 0).await;
    server.abort();
}

#[tokio::test]
async fn attach_websocket_closes_when_hello_exceeds_wire_cap_and_cleans_admission() {
    use futures_util::StreamExt as _;
    use tokio_tungstenite::tungstenite::Message;

    let mut r = rig(false);
    r.state.server_label = "x".repeat(thegn_core::control_wire::MAX_WIRE_PAYLOAD + 1);
    let token = token(&r, "write");
    let (url, server) = attach_server(&r).await;
    let mut stream = connect_attach_stream(&url, &token).await;

    let first = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
        .await
        .expect("attach should close after an unencodable Hello");
    match first {
        None | Some(Ok(Message::Close(_))) => {}
        other => panic!("attach must end without pane data, got {other:?}"),
    }
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while r.api.calls().len() < 4 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("attach cleanup should finish");
    assert_eq!(
        r.api.calls(),
        vec![
            "admit_layout:test-client:s1",
            "attach",
            "detach",
            "release_layout:test-client:s1",
        ]
    );
    assert_eq!(*r.api.active_attachments.lock().unwrap(), 0);
    assert_eq!(*r.api.active_layout_admissions.lock().unwrap(), 0);
    server.abort();
}

#[tokio::test]
async fn event_websocket_connection_cap_rejects_with_close_and_counts_rejection() {
    use futures_util::StreamExt as _;
    use tokio_tungstenite::tungstenite::Message;

    let r = rig(false);
    let token = token(&r, "read");
    let (url, server) = event_server(&r).await;
    let metrics = r.state.event_streams.clone();
    let mut streams = Vec::new();
    for _ in 0..128 {
        let mut stream = connect_event_stream(&url, &token).await;
        receive_hello(&mut stream).await;
        streams.push(stream);
    }
    wait_for_active(&metrics, 128).await;

    let mut refused = connect_event_stream(&url, &token).await;
    let close = tokio::time::timeout(std::time::Duration::from_secs(2), refused.next())
        .await
        .expect("cap close deadline")
        .expect("cap close frame")
        .unwrap();
    match close {
        Message::Close(Some(frame)) => {
            assert!(frame.reason.contains("connection limit"));
        }
        other => panic!("expected reasoned cap close, got {other:?}"),
    }
    assert_eq!(metrics.active(), 128);
    assert_eq!(metrics.rejected(), 1);

    for stream in &mut streams {
        let _ = stream.close(None).await;
    }
    wait_for_active(&metrics, 0).await;
    server.abort();
}

#[tokio::test]
async fn slow_event_websocket_does_not_block_publication_or_healthy_consumer() {
    use futures_util::StreamExt as _;
    use tokio_tungstenite::tungstenite::Message;

    let r = rig(false);
    let token = token(&r, "read");
    let (url, server) = event_server(&r).await;
    let mut slow = connect_event_stream(&url, &token).await;
    receive_hello(&mut slow).await;
    let mut healthy = connect_event_stream(&url, &token).await;
    receive_hello(&mut healthy).await;

    // The API's broadcast send is synchronous and bounded. Flooding past its
    // capacity may lag/drop the slow receiver, but must not delay publication.
    let started = std::time::Instant::now();
    for n in 0..128 {
        r.api.publish(EventFrame::SessionExit {
            session: format!("s{n}"),
            code: Some(n),
        });
    }
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
    let mut saw_event = false;
    for _ in 0..16 {
        let message = tokio::time::timeout(std::time::Duration::from_secs(2), healthy.next())
            .await
            .expect("healthy consumer deadline")
            .expect("healthy consumer remains connected")
            .unwrap();
        if matches!(message, Message::Binary(_)) {
            saw_event = true;
            break;
        }
    }
    assert!(
        saw_event,
        "healthy consumer should receive broadcast events"
    );
    let _ = slow.close(None).await;
    let _ = healthy.close(None).await;
    wait_for_active(&r.state.event_streams, 0).await;
    server.abort();
}

#[tokio::test]
async fn missing_revoked_and_expired_tokens_are_401() {
    let r = rig(false);
    assert_eq!(
        call(&r, "GET", "/v1/sessions", None).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(&r, "GET", "/v1/sessions", Some("garbage")).await,
        StatusCode::UNAUTHORIZED
    );
    // Revoked.
    let t = token(&r, "read");
    {
        use thegn_core::store::ControlStore;
        let (_, parts) = thegn_core::control::parse_token(&t).unwrap();
        r.db.lock()
            .unwrap()
            .revoke_pairing(&parts.id, 2_000)
            .unwrap();
    }
    assert_eq!(
        call(&r, "GET", "/v1/sessions", Some(&t)).await,
        StatusCode::UNAUTHORIZED
    );
    // Expired: the HTTP layer checks wall-clock time, so an epoch-ms expiry
    // of 2_000 is long past. Same scopes as a live token, still refused.
    let expired = auth::mint(
        TokenKind::Control,
        ScopeSet::parse("read"),
        "test",
        None,
        Some(2_000),
        1_000,
    );
    {
        use thegn_core::store::ControlStore;
        r.db.lock().unwrap().put_pairing(&expired.row).unwrap();
    }
    assert_eq!(
        call(&r, "GET", "/v1/sessions", Some(&expired.token)).await,
        StatusCode::UNAUTHORIZED
    );
    assert!(r.api.calls().is_empty());
    // Control: an otherwise identical unexpired token is accepted, so the
    // 401s above are the revocation and expiry, not the fixture.
    let live = token(&r, "read");
    assert_eq!(
        call(&r, "GET", "/v1/sessions", Some(&live)).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn me_reflects_the_presented_token_scope_switch() {
    // "Switch account or scope": stateless bearer — switching tokens between
    // requests changes the authorized scope, visible via /v1/me.
    let r = rig(false);
    let read = token(&r, "read");
    let admin = token(&r, "read,write,git,admin");
    for (tok, expect) in [(&read, "read"), (&admin, "read,write,git,admin")] {
        let req = Request::builder()
            .method("GET")
            .uri("/v1/me")
            .header("authorization", format!("Bearer {tok}"))
            .body(Body::empty())
            .unwrap();
        let res = router(r.state.clone()).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v.get("scopes").and_then(|s| s.as_str()), Some(expect));
    }
}

#[tokio::test]
async fn device_me_reports_expiry_fields() {
    use thegn_core::store::ControlStore;

    let mut r = rig(false);
    r.state.device_token_idle_secs = 30 * 86_400;
    r.state.device_token_max_secs = 90 * 86_400;
    let created_at = super::http::now_ms() - 30 * 86_400_000 + 60_000;
    let expires_at = created_at + 30 * 86_400_000;
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"]);
    let mut minted = auth::mint(
        TokenKind::Control,
        ScopeSet::parse("read"),
        "phone",
        None,
        Some(expires_at),
        created_at,
    );
    minted.row.device_kind = Some("phone".into());
    minted.row.device_policy = Some(policy.to_json().unwrap());
    r.db.lock().unwrap().put_pairing(&minted.row).unwrap();

    let (status, body) = get_json(&r, "/v1/me", &minted.token).await;
    assert_eq!(status, StatusCode::OK);
    let stored_expiry = r
        .db
        .lock()
        .unwrap()
        .pairing_by_id(&minted.row.pairing_id)
        .unwrap()
        .unwrap()
        .expires_at
        .unwrap();
    assert!(stored_expiry > expires_at);
    assert_eq!(body["expires_at"], stored_expiry);
    assert_eq!(body["hard_expires_at"], created_at + 90 * 86_400_000);
}

#[tokio::test]
async fn legacy_device_at_hard_cap_is_unauthorized() {
    use thegn_core::store::ControlStore;

    let mut r = rig(false);
    r.state.device_token_idle_secs = 30;
    r.state.device_token_max_secs = 90;
    let created_at = super::http::now_ms() - 90_000;
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"]);
    let mut minted = auth::mint(
        TokenKind::Control,
        ScopeSet::parse("read"),
        "phone",
        None,
        None,
        created_at,
    );
    minted.row.device_kind = Some("phone".into());
    minted.row.device_policy = Some(policy.to_json().unwrap());
    r.db.lock().unwrap().put_pairing(&minted.row).unwrap();

    let (status, _) = get_json(&r, "/v1/me", &minted.token).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        r.db
            .lock()
            .unwrap()
            .pairing_by_id(&minted.row.pairing_id)
            .unwrap()
            .unwrap()
            .expires_at,
        None
    );
}

#[tokio::test]
async fn device_deadline_above_new_cap_is_unauthorized_at_cap() {
    use thegn_core::store::ControlStore;

    let mut r = rig(false);
    r.state.device_token_idle_secs = 30;
    r.state.device_token_max_secs = 90;
    let created_at = super::http::now_ms() - 90_000;
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"]);
    let mut minted = auth::mint(
        TokenKind::Control,
        ScopeSet::parse("read"),
        "phone",
        None,
        Some(created_at + 7 * 86_400_000),
        created_at,
    );
    minted.row.device_kind = Some("phone".into());
    minted.row.device_policy = Some(policy.to_json().unwrap());
    r.db.lock().unwrap().put_pairing(&minted.row).unwrap();

    let (status, _) = get_json(&r, "/v1/me", &minted.token).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn ordinary_me_reply_is_unchanged() {
    let r = rig(false);
    let bearer = token(&r, "read");
    let (status, body) = get_json(&r, "/v1/me", &bearer).await;
    assert_eq!(status, StatusCode::OK);
    let mut keys = body
        .as_object()
        .expect("me response is an object")
        .keys()
        .map(String::as_str)
        .collect::<Vec<_>>();
    keys.sort_unstable();
    assert_eq!(keys, vec!["label", "pairing_id", "scopes"]);
}

#[tokio::test]
async fn unauthenticated_pair_redeem_mints_a_scoped_token() {
    let r = rig(false);
    // Issue a code directly (the serve-startup path).
    // No expiry: the HTTP layer checks real wall-clock time, so a tiny
    // epoch-ms expiry would be "expired" before the request runs.
    let code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("read,git"),
        "",
        None,
        None,
        1_000,
    );
    {
        use thegn_core::store::ControlStore;
        r.db.lock().unwrap().put_pairing(&code.row).unwrap();
    }
    let req = Request::builder()
        .method("POST")
        .uri("/v1/pair")
        .header("content-type", "application/json")
        .body(Body::from(format!(
            r#"{{"code":"{}","label":"phone"}}"#,
            code.token
        )))
        .unwrap();
    let res = router(r.state.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let minted = v.get("token").and_then(|t| t.as_str()).unwrap().to_string();
    // The minted token works, with the code's scopes; the code is burnt.
    assert_eq!(
        call(&r, "GET", "/v1/sessions", Some(&minted)).await,
        StatusCode::OK
    );
    assert_eq!(
        call(&r, "POST", "/v1/git/stage", Some(&minted)).await,
        StatusCode::OK
    );
    assert_eq!(
        call(&r, "POST", "/v1/sessions/s1/input", Some(&minted)).await,
        StatusCode::FORBIDDEN
    );
    let reuse = Request::builder()
        .method("POST")
        .uri("/v1/pair")
        .header("content-type", "application/json")
        .body(Body::from(format!(
            r#"{{"code":"{}","label":"again"}}"#,
            code.token
        )))
        .unwrap();
    assert_eq!(
        router(r.state.clone())
            .oneshot(reuse)
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn direct_iroh_pairing_is_token_scoped_reconnectable_and_revocable() {
    use super::client::{ControlAddr, ControlClient, ControlRequestError};
    use thegn_core::store::ControlStore;

    let r = rig(true); // direct serve must override this local-only admin setting.
    let code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("read"),
        "",
        None,
        None,
        1_000,
    );
    r.db.lock().unwrap().put_pairing(&code.row).unwrap();
    let expired = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("read"),
        "expired direct invitation",
        None,
        Some(1),
        1,
    );
    r.db.lock().unwrap().put_pairing(&expired.row).unwrap();

    let endpoint = super::iroh::bind_direct([9; 32]).await.unwrap();
    let address = super::iroh::direct_address(&endpoint).unwrap();
    let server = tokio::spawn(super::iroh::serve(endpoint, r.state));

    let impostor = super::iroh::bind_direct([8; 32]).await.unwrap();
    let wrong_peer = ControlClient::new(ControlAddr::Iroh {
        endpoint: iroh::EndpointAddr::from_parts(impostor.id(), address.addrs.clone()),
        relay: super::iroh::RelayPolicy::Disabled,
        token: code.token.clone(),
    });
    let wrong_identity = wrong_peer
        .pair(&code.token, "wrong identity peer")
        .await
        .expect_err("wrong endpoint identity must fail before pairing redemption");
    assert!(
        wrong_identity
            .chain()
            .any(|cause| cause.to_string() == "connect to Iroh control endpoint"),
        "wrong endpoint identity must fail during Iroh connect: {wrong_identity:#}"
    );
    assert!(
        r.db.lock()
            .unwrap()
            .pairing_by_id(&code.row.pairing_id)
            .unwrap()
            .unwrap()
            .redeemed_at
            .is_none(),
        "wrong identity must leave the invitation unredeemed"
    );
    impostor.close().await;

    let anonymous = ControlClient::new(ControlAddr::Iroh {
        endpoint: address.clone(),
        relay: super::iroh::RelayPolicy::Disabled,
        token: String::new(),
    });
    assert!(
        anonymous.me().await.is_err(),
        "Iroh peer identity must not imply local admin"
    );
    let expired_error = anonymous
        .pair(&expired.token, "expired direct peer")
        .await
        .expect_err("expired direct invitation must be refused");
    assert_eq!(
        expired_error
            .downcast_ref::<ControlRequestError>()
            .map(ControlRequestError::status),
        Some(401),
        "expired invitation must be rejected by the control API"
    );

    let pairing = anonymous
        .pair(&code.token, "direct test peer")
        .await
        .unwrap();
    assert_eq!(pairing["approved"], true);
    let pairing_id = pairing["pairing_id"].as_str().unwrap().to_owned();
    let token = pairing["token"].as_str().unwrap().to_owned();
    assert_eq!(pairing["scopes"].as_str(), Some("read"));
    let replay_error = anonymous
        .pair(&code.token, "replayed direct peer")
        .await
        .expect_err("single-use direct invitation must reject replay");
    assert_eq!(
        replay_error
            .downcast_ref::<ControlRequestError>()
            .map(ControlRequestError::status),
        Some(401),
        "replayed invitation must be rejected by the control API"
    );

    // A fresh ControlClient/QUIC connection proves the saved peer address and
    // minted bearer can reconnect through the existing scoped API.
    let reconnect = ControlClient::new(ControlAddr::Iroh {
        endpoint: address,
        relay: super::iroh::RelayPolicy::Disabled,
        token,
    });
    assert_eq!(
        reconnect.me().await.unwrap()["scopes"].as_str(),
        Some("read")
    );
    let shutdown_error = reconnect
        .call_raw("POST", "/v1/daemon/shutdown", None)
        .await
        .expect_err("read-only direct pairing must not authorize an admin operation");
    assert_eq!(
        shutdown_error
            .downcast_ref::<ControlRequestError>()
            .map(ControlRequestError::status),
        Some(403),
        "read-only direct pairing must receive a forbidden response"
    );
    assert!(
        r.api.calls().is_empty(),
        "unauthorized direct shutdown must not reach the API"
    );

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    r.db.lock()
        .unwrap()
        .revoke_pairing(&pairing_id, now)
        .unwrap();
    assert!(
        reconnect.me().await.is_err(),
        "revoked token must fail on a new connection"
    );
    server.abort();
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn iroh_client_default_still_refuses_relay_addresses() {
    use super::client::{ControlAddr, ControlClient};
    use super::iroh::RelayPolicy;
    use iroh::TransportAddr;

    let id = iroh::SecretKey::from_bytes(&[3; 32]).public();
    let relay: iroh::RelayUrl = "https://relay.example.test".parse().unwrap();
    for addrs in [
        vec![
            TransportAddr::Ip("127.0.0.1:4433".parse().unwrap()),
            TransportAddr::Relay(relay.clone()),
        ],
        vec![TransportAddr::Relay(relay.clone())],
    ] {
        let client = ControlClient::new(ControlAddr::Iroh {
            endpoint: iroh::EndpointAddr::from_parts(id, addrs),
            relay: RelayPolicy::Disabled,
            token: String::new(),
        });
        let err = client.me().await.unwrap_err();
        assert!(
            format!("{err:#}").contains("Iroh direct control refuses relay addresses"),
            "{err:#}"
        );
    }
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn iroh_client_custom_relay_refuses_unlisted_relay_url() {
    use super::client::{ControlAddr, ControlClient};
    use super::iroh::RelayPolicy;
    use iroh::TransportAddr;

    let id = iroh::SecretKey::from_bytes(&[3; 32]).public();
    let policy = RelayPolicy::Custom(vec!["https://allowed.example.test".parse().unwrap()]);
    let address = iroh::EndpointAddr::from_parts(
        id,
        [
            TransportAddr::Ip("127.0.0.1:4433".parse().unwrap()),
            TransportAddr::Relay(
                "https://user:pw@other.example.test/?token=secret"
                    .parse()
                    .unwrap(),
            ),
        ],
    );
    let client = ControlClient::new(ControlAddr::Iroh {
        endpoint: address,
        relay: policy.clone(),
        token: String::new(),
    });
    let err = client.me().await.unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("not in the custom relay policy"),
        "{message}"
    );
    assert!(!message.contains("pw"), "{message}");
    assert!(!message.contains("secret"), "{message}");

    let listed: iroh::RelayUrl = "https://allowed.example.test".parse().unwrap();
    let invalid_ip = iroh::EndpointAddr::from_parts(
        id,
        [
            TransportAddr::Ip("0.0.0.0:0".parse().unwrap()),
            TransportAddr::Relay(listed),
        ],
    );
    let client = ControlClient::new(ControlAddr::Iroh {
        endpoint: invalid_ip,
        relay: policy,
        token: String::new(),
    });
    let err = client.me().await.unwrap_err();
    assert!(
        format!("{err:#}").contains("must have a concrete IP and port"),
        "{err:#}"
    );
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn iroh_client_does_not_probe_allowed_relay_omitted_from_address() {
    use super::client::{ControlAddr, ControlClient};
    use super::iroh::RelayPolicy;
    use iroh::TransportAddr;

    let (_map, relay_url, relay) = iroh::test_utils::run_relay_server().await.unwrap();
    let policy = RelayPolicy::Custom(vec![relay_url]);
    let address = iroh::EndpointAddr::from_parts(
        iroh::SecretKey::from_bytes(&[7; 32]).public(),
        [TransportAddr::Ip("127.0.0.1:9".parse().unwrap())],
    );
    let client = ControlClient::new(ControlAddr::Iroh {
        endpoint: address,
        relay: policy,
        token: String::new(),
    });
    let _ = tokio::time::timeout(std::time::Duration::from_secs(10), client.me()).await;

    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert_eq!(
        relay.metrics().accepts.get(),
        0,
        "a configured relay omitted from the peer address must receive no client traffic"
    );
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn iroh_client_rejects_credentials_on_a_listed_relay_url() {
    use super::client::{ControlAddr, ControlClient};
    use super::iroh::RelayPolicy;
    use iroh::TransportAddr;

    let id = iroh::SecretKey::from_bytes(&[8; 32]).public();
    let relay: iroh::RelayUrl = "https://user:password@relay.example.test/?token=secret"
        .parse()
        .unwrap();
    let policy = RelayPolicy::Custom(vec![relay.clone()]);
    let address = iroh::EndpointAddr::from_parts(id, [TransportAddr::Relay(relay)]);
    let client = ControlClient::new(ControlAddr::Iroh {
        endpoint: address,
        relay: policy,
        token: String::new(),
    });

    let err = client.me().await.unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("must not contain credentials"),
        "{message}"
    );
    assert!(!message.contains("password"), "{message}");
    assert!(!message.contains("secret"), "{message}");
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn iroh_client_reports_direct_path_on_loopback() {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        use super::client::{ControlAddr, ControlClient, ControlPath};
        use super::iroh::{direct_address, serve};
        use iroh::endpoint::presets::Minimal;
        use thegn_core::store::ControlStore;

        let r = rig(true);
        let code = auth::mint(
            TokenKind::PairingCode,
            ScopeSet::parse("read"),
            "",
            None,
            None,
            1_000,
        );
        r.db.lock().unwrap().put_pairing(&code.row).unwrap();

        let endpoint = iroh::Endpoint::builder(Minimal)
            .alpns(vec![super::iroh::CONTROL_ALPN.to_vec()])
            .secret_key(iroh::SecretKey::from_bytes(&[9; 32]))
            .relay_mode(iroh::endpoint::RelayMode::Disabled)
            .clear_address_lookup()
            .clear_ip_transports()
            .bind_addr("127.0.0.1:0")
            .unwrap()
            .bind()
            .await
            .unwrap();
        let address = direct_address(&endpoint).unwrap();
        let expected = address.ip_addrs().next().unwrap();
        assert!(expected.ip().is_loopback());
        let server = tokio::spawn(serve(endpoint, r.state));
        let anonymous = ControlClient::new(ControlAddr::Iroh {
            endpoint: address.clone(),
            relay: super::iroh::RelayPolicy::Disabled,
            token: String::new(),
        });
        let pairing = anonymous
            .pair(&code.token, "direct path test")
            .await
            .unwrap();
        let reconnect = ControlClient::new(ControlAddr::Iroh {
            endpoint: address.clone(),
            relay: super::iroh::RelayPolicy::Disabled,
            token: pairing["token"].as_str().unwrap().to_owned(),
        });
        let reply = reconnect.me_with_path().await.unwrap();
        assert_eq!(reply.me["scopes"].as_str(), Some("read"));
        assert!(matches!(
            &reply.path,
            Some(ControlPath::Direct(addr)) if *addr == expected
        ));
        assert_eq!(serde_json::to_value(&reply.path).unwrap()["kind"], "direct");
        assert_eq!(
            serde_json::to_value(&reply.path).unwrap()["addr"],
            serde_json::json!(expected.to_string())
        );
        server.abort();
    })
    .await
    .expect("direct Iroh path request should complete within 30 seconds");
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn iroh_client_reports_relay_path_when_no_direct_address() {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        use super::client::{ControlAddr, ControlClient, ControlPath};
        use super::iroh::{RelayPolicy, control_address, relay_mode, relay_tls, serve};
        use iroh::endpoint::presets::Minimal;
        use thegn_core::store::ControlStore;

        let (_map, relay_url, _relay) = iroh::test_utils::run_relay_server().await.unwrap();
        let policy = RelayPolicy::Custom(vec![relay_url.clone()]);
        let r = rig(true);
        let code = auth::mint(
            TokenKind::PairingCode,
            ScopeSet::parse("read"),
            "",
            None,
            None,
            1_000,
        );
        r.db.lock().unwrap().put_pairing(&code.row).unwrap();

        let endpoint = relay_tls(
            iroh::Endpoint::builder(Minimal)
                .alpns(vec![super::iroh::CONTROL_ALPN.to_vec()])
                .secret_key(iroh::SecretKey::from_bytes(&[5; 32]))
                .relay_mode(relay_mode(&policy).unwrap())
                .clear_ip_transports(),
            &policy,
        )
        .clear_address_lookup()
        .bind()
        .await
        .unwrap();
        let relay_only = control_address(&endpoint, &policy).await.unwrap();
        assert_eq!(relay_only.ip_addrs().count(), 0);
        let server = tokio::spawn(serve(endpoint, r.state));
        let anonymous = ControlClient::new(ControlAddr::Iroh {
            endpoint: relay_only.clone(),
            relay: policy.clone(),
            token: String::new(),
        });
        let pairing = anonymous
            .pair(&code.token, "relay path test")
            .await
            .unwrap();
        let reconnect = ControlClient::new(ControlAddr::Iroh {
            endpoint: relay_only,
            relay: policy,
            token: pairing["token"].as_str().unwrap().to_owned(),
        });
        let reply = reconnect.me_with_path().await.unwrap();
        assert_eq!(reply.me["scopes"].as_str(), Some("read"));
        assert!(matches!(
            &reply.path,
            Some(ControlPath::Relay(url)) if url == &relay_url.to_string()
        ));
        assert_eq!(serde_json::to_value(&reply.path).unwrap()["kind"], "relay");
        server.abort();
    })
    .await
    .expect("relay-only Iroh path request should complete within 30 seconds");
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn iroh_relay_only_pairing_round_trip() {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        use super::client::{ControlAddr, ControlClient};
        use super::iroh::{RelayPolicy, bind_control, control_address, serve};
        use thegn_core::store::ControlStore;

        let (_map, relay_url, _relay) = iroh::test_utils::run_relay_server().await.unwrap();
        let policy = RelayPolicy::Custom(vec![relay_url.clone()]);
        let r = rig(true);
        let code = auth::mint(
            TokenKind::PairingCode,
            ScopeSet::parse("read"),
            "",
            None,
            None,
            1_000,
        );
        r.db.lock().unwrap().put_pairing(&code.row).unwrap();

        let endpoint = bind_control([5; 32], &policy).await.unwrap();
        let address = control_address(&endpoint, &policy).await.unwrap();
        assert!(address.relay_urls().any(|url| url == &relay_url));
        let relay_only = iroh::EndpointAddr::from_parts(
            address.id,
            address
                .relay_urls()
                .cloned()
                .map(iroh::TransportAddr::Relay),
        );
        assert_eq!(relay_only.ip_addrs().count(), 0);
        let server = tokio::spawn(serve(endpoint, r.state));
        let client = ControlClient::new(ControlAddr::Iroh {
            endpoint: relay_only.clone(),
            relay: policy.clone(),
            token: String::new(),
        });
        let pairing = client.pair(&code.token, "relay peer").await.unwrap();
        assert_eq!(pairing["approved"], true);
        assert_eq!(pairing["scopes"].as_str(), Some("read"));
        let reconnect = ControlClient::new(ControlAddr::Iroh {
            endpoint: relay_only,
            relay: policy,
            token: pairing["token"].as_str().unwrap().to_owned(),
        });
        assert_eq!(
            reconnect.me().await.unwrap()["scopes"].as_str(),
            Some("read")
        );
        server.abort();
    })
    .await
    .expect("relay-only pairing should complete within 30 seconds");
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn relay_policy_disabled_matches_bind_direct() {
    use super::iroh::{RelayPolicy, bind_control, bind_direct, control_address, direct_address};

    let endpoint = bind_control([7; 32], &RelayPolicy::Disabled).await.unwrap();
    let address = control_address(&endpoint, &RelayPolicy::Disabled)
        .await
        .unwrap();
    assert_eq!(
        address.relay_urls().count(),
        0,
        "Disabled must not carry a relay"
    );
    assert!(address.ip_addrs().count() > 0, "Disabled needs a direct IP");
    assert_eq!(address, direct_address(&endpoint).unwrap());
    assert!(
        endpoint.address_lookup().unwrap().is_empty(),
        "address lookup must stay cleared"
    );

    let direct = bind_direct([7; 32]).await.unwrap();
    assert_eq!(direct.id(), endpoint.id());
    assert!(direct.address_lookup().unwrap().is_empty());
    direct.close().await;
    endpoint.close().await;
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn relay_policy_custom_unreachable_relay_times_out_naming_url() {
    use super::iroh::{RelayPolicy, bind_control, control_address};

    // A loopback port with nothing listening: the endpoint can never reach a
    // home relay, so the bounded online wait must fail and name the relay.
    let port = std::net::TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let relay_url: iroh::RelayUrl = format!("https://127.0.0.1:{port}").parse().unwrap();
    let policy = RelayPolicy::Custom(vec![relay_url.clone()]);
    let endpoint = bind_control([6; 32], &policy).await.unwrap();
    assert!(
        endpoint.address_lookup().unwrap().is_empty(),
        "relay mode must not enable address lookup"
    );

    let started = std::time::Instant::now();
    let err = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        control_address(&endpoint, &policy),
    )
    .await
    .expect("control address must honor its production deadline")
    .unwrap_err();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(15),
        "online wait must be bounded"
    );
    let message = err.to_string();
    assert!(message.contains("did not reach a home relay"), "{message}");
    assert!(
        message.contains(relay_url.as_str()),
        "error must name the relay URL: {message}"
    );
    endpoint.close().await;
}

#[cfg(feature = "iroh")]
#[test]
fn relay_policy_custom_reports_home_relay_url() {
    use super::iroh::{RelayPolicy, assemble_control_address};
    use iroh::{EndpointAddr, SecretKey, TransportAddr};

    let relay_url: iroh::RelayUrl = "https://relay.example.test:3340".parse().unwrap();
    let policy = RelayPolicy::Custom(vec![relay_url.clone()]);
    let id = SecretKey::from_bytes(&[8; 32]).public();
    let ip: std::net::SocketAddr = "192.0.2.10:4433".parse().unwrap();
    let input = EndpointAddr::from_parts(
        id,
        [
            TransportAddr::Ip(ip),
            TransportAddr::Relay(relay_url.clone()),
        ],
    );
    let address = assemble_control_address(input, &policy).unwrap();

    assert_eq!(address.id, id);
    assert_eq!(address.ip_addrs().collect::<Vec<_>>(), vec![&ip]);
    assert_eq!(address.relay_urls().collect::<Vec<_>>(), vec![&relay_url]);
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn relay_policy_error_redacts_custom_url_credentials_and_query() {
    use super::iroh::{RelayPolicy, assemble_control_address};
    use iroh::{EndpointAddr, SecretKey, TransportAddr};

    let relay_url: iroh::RelayUrl = "https://user:password@example-host/relay?token=secret-token"
        .parse()
        .unwrap();
    let policy = RelayPolicy::Custom(vec![relay_url]);
    let id = SecretKey::from_bytes(&[9; 32]).public();
    let ip: std::net::SocketAddr = "192.0.2.10:4433".parse().unwrap();
    let address = EndpointAddr::from_parts(id, [TransportAddr::Ip(ip)]);

    let message = assemble_control_address(address, &policy)
        .unwrap_err()
        .to_string();
    assert!(
        message.contains("example-host"),
        "destination should remain identifiable: {message}"
    );
    assert!(
        !message.contains("user"),
        "username leaked in error: {message}"
    );
    assert!(
        !message.contains("password"),
        "password leaked in error: {message}"
    );
    assert!(
        !message.contains("secret-token"),
        "query token leaked in error: {message}"
    );
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn relay_policy_n0_address_error_lists_default_relay_destinations() {
    use super::iroh::{RelayPolicy, assemble_control_address};
    use iroh::{EndpointAddr, SecretKey, TransportAddr, endpoint::RelayMode};

    let id = SecretKey::from_bytes(&[10; 32]).public();
    let ip: std::net::SocketAddr = "192.0.2.10:4433".parse().unwrap();
    let address = EndpointAddr::from_parts(id, [TransportAddr::Ip(ip)]);
    let message = assemble_control_address(address, &RelayPolicy::N0)
        .unwrap_err()
        .to_string();

    for relay_url in RelayMode::Default.relay_map().urls::<Vec<_>>() {
        assert!(message.contains(relay_url.host_str().unwrap()), "{message}");
    }
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn control_address_relay_mode_allows_no_direct_ip() {
    use super::iroh::{RelayPolicy, assemble_control_address};
    use iroh::{EndpointAddr, RelayUrl, SecretKey, TransportAddr};

    let id = SecretKey::from_bytes(&[5; 32]).public();
    let url: RelayUrl = "https://relay.invalid".parse().unwrap();
    let relay_only = EndpointAddr::from_parts(id, [TransportAddr::Relay(url.clone())]);

    let custom = RelayPolicy::Custom(vec![url.clone()]);
    let addr = assemble_control_address(relay_only.clone(), &custom).unwrap();
    assert_eq!(addr.ip_addrs().count(), 0);
    assert_eq!(addr.relay_urls().collect::<Vec<_>>(), vec![&url]);
    assert!(assemble_control_address(relay_only.clone(), &RelayPolicy::N0).is_ok());

    let err = assemble_control_address(relay_only, &RelayPolicy::Disabled).unwrap_err();
    assert!(
        err.to_string().contains("concrete direct IP"),
        "Disabled keeps the direct-only error: {err}"
    );

    let ip: std::net::SocketAddr = "192.0.2.10:4433".parse().unwrap();
    let mixed = EndpointAddr::from_parts(id, [TransportAddr::Ip(ip), TransportAddr::Relay(url)]);
    let direct = assemble_control_address(mixed, &RelayPolicy::Disabled).unwrap();
    assert_eq!(direct.relay_urls().count(), 0, "Disabled strips relay URLs");
    assert_eq!(direct.ip_addrs().collect::<Vec<_>>(), vec![&ip]);

    let no_relay = EndpointAddr::from_parts(id, [TransportAddr::Ip(ip)]);
    let err = assemble_control_address(no_relay, &custom).unwrap_err();
    assert!(err.to_string().contains("no home relay URL"), "{err}");
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn relay_policy_custom_rejects_empty_url_list() {
    use super::iroh::{RelayPolicy, bind_control};

    let err = bind_control([4; 32], &RelayPolicy::Custom(Vec::new()))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("at least one relay URL"), "{err}");
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn device_code_over_tcp_is_401_and_still_redeemable_over_iroh() {
    use super::client::{ControlAddr, ControlClient};
    use thegn_core::store::ControlStore;

    let r = rig(false); // server approval is disabled; phone codes still park.
    let code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("read"),
        "",
        None,
        None,
        1_000,
    );
    let mut device_row = code.row.clone();
    device_row.device_kind = Some("phone".into());
    device_row.device_policy =
        Some(r#"{"capabilities":["sessions.list"],"worktree_limit":1}"#.into());
    r.db.lock().unwrap().put_pairing(&device_row).unwrap();
    let ordinary_code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("read"),
        "",
        None,
        None,
        1_000,
    );
    r.db.lock()
        .unwrap()
        .put_pairing(&ordinary_code.row)
        .unwrap();

    let tcp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tcp_addr = tcp_listener.local_addr().unwrap();
    let tcp_state = r.state.clone();
    let tcp_server = tokio::spawn(async move {
        let _ = axum::serve(tcp_listener, router(tcp_state)).await;
    });
    let http_client = crate::reqwest_client_builder().no_proxy().build().unwrap();
    let tcp_response = http_client
        .post(format!("http://{tcp_addr}/v1/pair"))
        .json(&serde_json::json!({ "code": &code.token, "label": "phone" }))
        .send()
        .await
        .unwrap();
    assert_eq!(tcp_response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        r.db.lock()
            .unwrap()
            .pairing_by_id(&device_row.pairing_id)
            .unwrap()
            .unwrap()
            .redeemed_at,
        None,
        "TCP refusal must leave the device code redeemable"
    );
    let ordinary_response = http_client
        .post(format!("http://{tcp_addr}/v1/pair"))
        .json(&serde_json::json!({ "code": &ordinary_code.token, "label": "desktop" }))
        .send()
        .await
        .unwrap();
    assert_eq!(ordinary_response.status(), StatusCode::OK);
    let ordinary_reply: serde_json::Value = ordinary_response.json().await.unwrap();
    assert_eq!(ordinary_reply["approved"], true);
    tcp_server.abort();

    let mut events = r.api.subscribe();
    let endpoint = super::iroh::bind_direct([9; 32]).await.unwrap();
    let address = super::iroh::direct_address(&endpoint).unwrap();
    let server = tokio::spawn(super::iroh::serve(endpoint, r.state));
    let client = ControlClient::new(ControlAddr::Iroh {
        endpoint: address,
        relay: super::iroh::RelayPolicy::Disabled,
        token: String::new(),
    });
    let reply = client.pair(&code.token, "phone").await.unwrap();
    assert_eq!(reply["approved"], false);
    let pairing_id = reply["pairing_id"].as_str().unwrap();
    let requested = tokio::time::timeout(std::time::Duration::from_secs(2), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        requested.as_ref(),
        EventFrame::Pairing {
            pairing_id: id,
            state: thegn_core::control_wire::PairingState::Requested,
            ..
        } if id == pairing_id
    ));
    let parked =
        r.db.lock()
            .unwrap()
            .pairing_by_id(pairing_id)
            .unwrap()
            .unwrap();
    assert_eq!(parked.approved_at, None);
    assert_eq!(parked.device_kind.as_deref(), Some("phone"));
    assert_eq!(parked.device_policy, device_row.device_policy);
    assert!(parked.bound_peer.is_some());
    server.abort();
}

#[tokio::test]
async fn device_pair_reply_reports_unapproved_and_policy_summary() {
    use thegn_core::device_policy::DevicePolicy;
    use thegn_core::store::ControlStore;

    let r = rig(false);
    let mut policy = DevicePolicy::phone_default(["/work/a", "/work/b"]);
    policy.capabilities.remove("sessions.wait");
    let policy = policy.to_json().unwrap();
    let device_code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("read"),
        "",
        None,
        None,
        1_000,
    );
    let mut device_row = device_code.row.clone();
    device_row.device_kind = Some("phone".into());
    device_row.device_policy = Some(policy);
    r.db.lock().unwrap().put_pairing(&device_row).unwrap();

    let mut events = r.api.subscribe();
    let request = Request::builder()
        .method("POST")
        .uri("/v1/pair")
        .header("content-type", "application/json")
        .body(Body::from(format!(
            r#"{{"code":"{}","label":"phone"}}"#,
            device_code.token
        )))
        .unwrap();
    let mut request = request;
    request
        .extensions_mut()
        .insert(axum::extract::ConnectInfo(crate::ipc::IpcConnectInfo {
            endpoint: "test-iroh".into(),
            peer: crate::ipc::PeerIdentity::IrohEndpointId("device-peer".into()),
        }));
    let response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let reply: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(reply["device_kind"], "phone");
    assert_eq!(
        reply["device_policy"]["capability_ids"],
        serde_json::json!([
            "me",
            "overview.get",
            "sessions.input",
            "sessions.list",
            "sessions.snapshot"
        ])
    );
    assert_eq!(reply["device_policy"]["worktree_count"], 2);
    assert_eq!(reply["approved"], false);
    let pairing_id = reply["pairing_id"].as_str().unwrap();
    let requested = events.try_recv().unwrap();
    assert!(matches!(
        requested.as_ref(),
        EventFrame::Pairing {
            pairing_id: id,
            state: thegn_core::control_wire::PairingState::Requested,
            ..
        } if id == pairing_id
    ));

    let ordinary_code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("read"),
        "",
        None,
        None,
        1_000,
    );
    r.db.lock()
        .unwrap()
        .put_pairing(&ordinary_code.row)
        .unwrap();
    let request = Request::builder()
        .method("POST")
        .uri("/v1/pair")
        .header("content-type", "application/json")
        .body(Body::from(format!(
            r#"{{"code":"{}","label":"desktop"}}"#,
            ordinary_code.token
        )))
        .unwrap();
    let response = router(r.state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let reply: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(reply["approved"], true);
    assert!(reply.get("device_kind").is_none());
    assert!(reply.get("device_policy").is_none());
}

#[tokio::test]
async fn pair_rejects_phone_codes_with_missing_or_malformed_policy_before_consuming() {
    use thegn_core::store::ControlStore;

    for policy in [None, Some("not-json".to_string())] {
        let r = rig(false);
        let code = auth::mint(
            TokenKind::PairingCode,
            ScopeSet::parse("read"),
            "",
            None,
            None,
            1_000,
        );
        let mut row = code.row.clone();
        row.device_kind = Some("phone".into());
        row.device_policy = policy;
        r.db.lock().unwrap().put_pairing(&row).unwrap();

        let mut events = r.api.subscribe();
        let mut request = pair_request(&code.token, "phone");
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(crate::ipc::IpcConnectInfo {
                endpoint: "test-iroh".into(),
                peer: crate::ipc::PeerIdentity::IrohEndpointId("device-peer".into()),
            }));
        let response = router(r.state).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let reply: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(reply.get("token").is_none());

        let stored_code = thegn_core::control::parse_token(&code.token).unwrap().1.id;
        let db = r.db.lock().unwrap();
        let stored = db.pairing_by_id(&stored_code).unwrap().unwrap();
        assert_eq!(stored.redeemed_at, None);
        assert_eq!(db.pairings().unwrap().len(), 1);
        drop(db);
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        assert!(r.api.calls().is_empty());
    }
}

/// The pairing lifecycle must be visible on the event feed: redeem announces
/// `Requested` (the `require_approval` park that used to be silent), approve
/// announces `Approved`, revoke announces `Revoked`.
#[tokio::test]
async fn pairing_lifecycle_publishes_feed_frames() {
    let api = Arc::new(FakeApi::default());
    let db = Arc::new(Mutex::new(Db::open_memory().unwrap()));
    let state = ControlState {
        api: api.clone(),
        store: db.clone(),
        shutdown: tokio_util::sync::CancellationToken::new(),
        local_admin: true,
        daemon_euid: Some(1000),
        require_approval: true, // redeemed tokens park ⇒ Requested
        server_label: "test thegn".into(),
        cors_origins: Vec::new(),
        event_streams: Default::default(),
        input_idempotency: Default::default(),
        lead_listener: false,
        lead_token_ttl_secs: 0,
        device_token_idle_secs: 0,
        device_token_max_secs: 0,
    };
    let code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("read"),
        "",
        None,
        None,
        1_000,
    );
    {
        use thegn_core::store::ControlStore;
        db.lock().unwrap().put_pairing(&code.row).unwrap();
    }

    // Redeem → Requested.
    let req = Request::builder()
        .method("POST")
        .uri("/v1/pair")
        .header("content-type", "application/json")
        .body(Body::from(format!(
            r#"{{"code":"{}","label":"phone"}}"#,
            code.token
        )))
        .unwrap();
    let res = router(state.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v.get("approved").and_then(|a| a.as_bool()), Some(false));
    let pid = v
        .get("pairing_id")
        .and_then(|p| p.as_str())
        .unwrap()
        .to_string();

    // Approve → Approved; revoke → Revoked (local_admin listener: no token).
    for (method, path) in [
        ("POST", format!("/v1/pairings/{pid}/approve")),
        ("DELETE", format!("/v1/pairings/{pid}")),
    ] {
        let req = Request::builder()
            .method(method)
            .uri(&path)
            .body(Body::empty())
            .unwrap();
        let mut req = req;
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(crate::ipc::IpcConnectInfo {
                endpoint: "test".into(),
                peer: crate::ipc::PeerIdentity::UnixEuid(1000),
            }));
        let res = router(state.clone()).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{method} {path}");
    }

    let published: Vec<String> = api
        .calls()
        .into_iter()
        .filter(|c| c.starts_with("publish_pairing:"))
        .collect();
    assert_eq!(
        published,
        vec![
            "publish_pairing:Requested".to_string(),
            "publish_pairing:Approved".to_string(),
            "publish_pairing:Revoked".to_string(),
        ]
    );
}

/// Once the pair job has started, dropping its HTTP waiter must not lose the
/// Requested event for a redeemed token parked for operator approval.
#[tokio::test(flavor = "current_thread")]
async fn cancelled_pair_request_still_publishes_requested_after_redemption() {
    let r = rig(false);
    let code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("read"),
        "",
        None,
        None,
        1_000,
    );
    {
        use thegn_core::store::ControlStore;
        r.db.lock().unwrap().put_pairing(&code.row).unwrap();
    }
    let mut state = r.state.clone();
    state.require_approval = true;

    let db = Arc::clone(&r.db);
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _guard = db.lock().unwrap();
        held_tx.send(()).unwrap();
        release_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
    });
    held_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();

    let request = Request::builder()
        .method("POST")
        .uri("/v1/pair")
        .header("content-type", "application/json")
        .body(Body::from(format!(
            r#"{{"code":"{}","label":"phone"}}"#,
            code.token
        )))
        .unwrap();
    let request = tokio::spawn(async move { router(state).oneshot(request).await });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    request.abort();
    let _ = request.await;
    release_tx.send(()).unwrap();
    holder.join().unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if r.api
                .calls()
                .iter()
                .any(|call| call == "publish_pairing:Requested")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cancelled pair request lost the Requested event");
}

/// THE-3454: approve/revoke of a missing, revoked, already-approved, expired
/// or code pairing must not answer 200 nor publish a lifecycle frame — the
/// approval overlay would otherwise show a token approved that cannot auth.
#[tokio::test]
async fn approve_and_revoke_refuse_unmatched_pairings_without_publishing() {
    use thegn_core::store::ControlStore;
    let r = rig(true); // local_admin: no bearer needed

    // Missing ids: 404.
    assert_eq!(
        call(&r, "POST", "/v1/pairings/bogus/approve", None).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(&r, "DELETE", "/v1/pairings/bogus", None).await,
        StatusCode::NOT_FOUND
    );

    let parked = |id: &str, kind: &str, expires_at: Option<i64>| thegn_core::store::PairingRow {
        pairing_id: id.into(),
        kind: kind.into(),
        token_hash: "h".into(),
        scope: "read".into(),
        label: "phone".into(),
        parent_id: None,
        created_at: 1_000,
        expires_at,
        redeemed_at: None,
        approved_at: None,
        revoked_at: None,
        device_kind: None,
        device_policy: None,
        bound_peer: None,
    };
    {
        let db = r.db.lock().unwrap();
        db.put_pairing(&parked("tok-ok", "token", None)).unwrap();
        db.put_pairing(&parked("tok-rev", "token", None)).unwrap();
        db.put_pairing(&parked("tok-exp", "token", Some(2_000)))
            .unwrap();
        db.put_pairing(&parked("code-1", "code", None)).unwrap();
        assert!(db.revoke_pairing("tok-rev", 1_500).unwrap());
    }

    // Existing but not approvable: 409.
    for id in ["tok-rev", "tok-exp", "code-1"] {
        assert_eq!(
            call(&r, "POST", &format!("/v1/pairings/{id}/approve"), None).await,
            StatusCode::CONFLICT,
            "{id}"
        );
    }
    // First approve succeeds; a second is a conflict.
    assert_eq!(
        call(&r, "POST", "/v1/pairings/tok-ok/approve", None).await,
        StatusCode::OK
    );
    assert_eq!(
        call(&r, "POST", "/v1/pairings/tok-ok/approve", None).await,
        StatusCode::CONFLICT
    );
    // Revoking an already-revoked pairing is a conflict.
    assert_eq!(
        call(&r, "DELETE", "/v1/pairings/tok-rev", None).await,
        StatusCode::CONFLICT
    );

    let published: Vec<String> = r
        .api
        .calls()
        .into_iter()
        .filter(|c| c.starts_with("publish_pairing:"))
        .collect();
    assert_eq!(published, vec!["publish_pairing:Approved".to_string()]);
}

/// The two client-API verbs that used to be SURFACE_GAPS excuses: the PR
/// status projection answers reads, and a pushed note reaches the API with
/// the parsed body and returns the stored row id.
#[tokio::test]
async fn pr_status_and_notify_push_route_to_the_api() {
    let r = rig(false);
    let read = token(&r, "read");
    let write = token(&r, "write");

    // GET /v1/pr/status with read scope: the fake's row comes back verbatim.
    let req = Request::builder()
        .method("GET")
        .uri("/v1/pr/status")
        .header("authorization", format!("Bearer {read}"))
        .body(Body::empty())
        .unwrap();
    let res = router(r.state.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let rows: Vec<super::PrStatusRow> = serde_json::from_value(v["prs"].clone()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].number, 42);
    assert_eq!(rows[0].worktree, "/w");
    assert_eq!(rows[0].state, "OPEN");

    // POST /v1/notify with write scope: 200 + the stored row id.
    let req = Request::builder()
        .method("POST")
        .uri("/v1/notify")
        .header("authorization", format!("Bearer {write}"))
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"title":"build done","body":"all green","urgency":"alert","source":"ci"}"#,
        ))
        .unwrap();
    let res = router(r.state.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["id"], 7);

    assert_eq!(
        r.api.calls(),
        vec!["pr_status".to_string(), "notify_push".to_string()]
    );
}

#[tokio::test]
async fn in_process_dispatch_rechecks_the_admitted_capability_after_routing() {
    let r = rig(true);
    let body = serde_json::json!({"body": "fixture"});
    let (status, _) = dispatch_local(
        r.state.clone(),
        "issues.update",
        "POST",
        "/v1/issues/plugin:demo:ABC/comment",
        Some(body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(r.api.calls().is_empty(), "mismatched route reached the API");

    let (status, _) = dispatch_local(
        r.state.clone(),
        "issues.comment",
        "POST",
        "/v1/issues/plugin:demo:ABC/comment",
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(
        r.api.calls(),
        vec!["issues_comment:plugin:demo:ABC:body=fixture".to_string()]
    );

    let params = serde_json::json!({"id": "plugin:demo:ABC/comment"})
        .as_object()
        .cloned()
        .unwrap();
    let (method, path, body) = super::routes::build_call("issues.update", params).unwrap();
    assert_eq!(path, "/v1/issues/plugin%3Ademo%3AABC%2Fcomment");
    let encoded = rig(true);
    let (status, _) =
        dispatch_local(encoded.state.clone(), "issues.update", method, &path, body).await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(
        encoded.api.calls(),
        vec!["issues_update:plugin:demo:ABC/comment".to_string()]
    );
}

#[tokio::test]
async fn dispatch_status_http_routes_to_proof_or_legacy_api_method() {
    let r = rig(true);
    let (without_lead, _) = dispatch_local(
        r.state.clone(),
        "dispatches.set_status",
        "POST",
        "/v1/dispatches/42/status",
        Some(serde_json::json!({"status": "running"})),
    )
    .await;
    assert_eq!(without_lead, StatusCode::OK);
    assert_eq!(
        r.api.calls(),
        vec!["dispatch_set_status:42:running".to_string()]
    );

    let (with_lead, _) = dispatch_local(
        r.state.clone(),
        "dispatches.set_status",
        "POST",
        "/v1/dispatches/43/status",
        Some(serde_json::json!({
            "status": "done",
            "lead": {
                "lease": "repo:linear:A-1",
                "owner": "lead-a",
                "lease_gen": 7
            }
        })),
    )
    .await;
    assert_eq!(with_lead, StatusCode::OK);
    assert_eq!(
        r.api.calls(),
        vec![
            "dispatch_set_status:42:running".to_string(),
            "dispatch_set_status_led:43:done:repo:linear:A-1:lead-a:Some(7)".to_string()
        ]
    );
}

#[tokio::test]
async fn automation_and_tool_verbs_have_catalog_routes_and_exact_scopes() {
    for (capability, path) in [
        ("automations.list", "/v1/automations"),
        ("automations.test", "/v1/automations/test"),
        ("tools.run", "/v1/tools/run"),
    ] {
        assert!(
            super::routes::ROUTES
                .iter()
                .any(|route| route.path == path && route.caps.contains(&capability)),
            "missing route/catalog projection for {capability}"
        );
        assert!(
            thegn_core::capability::CATALOG
                .iter()
                .any(|entry| entry.id.as_str() == capability),
            "missing capability catalog row for {capability}"
        );
    }

    let r = rig(false);
    let read = token(&r, "read");
    let exec = token(&r, "exec");

    assert_eq!(
        call(&r, "GET", "/v1/automations", Some(&read)).await,
        StatusCode::OK
    );
    let test_request = Request::builder()
        .method("POST")
        .uri("/v1/automations/test")
        .header("authorization", format!("Bearer {read}"))
        .header("content-type", "application/json")
        .body(Body::from(r#"{"rule":"green","event":{}}"#))
        .unwrap();
    assert_eq!(
        router(r.state.clone())
            .oneshot(test_request)
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    let tool_request = |bearer: &str| {
        Request::builder()
            .method("POST")
            .uri("/v1/tools/run")
            .header("authorization", format!("Bearer {bearer}"))
            .header("content-type", "application/json")
            .body(Body::from(r#"{"name":"trusted-tool","worktree":"/w"}"#))
            .unwrap()
    };
    assert_eq!(
        router(r.state.clone())
            .oneshot(tool_request(&read))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    // THE-3419: the Exec-only success above already fails if the route is
    // loosened to Write, since Exec does not satisfy Write. This assertion
    // directly proves that a write-capable token is refused before the handler.
    let write = token(&r, "read,write,git");
    assert_eq!(
        router(r.state.clone())
            .oneshot(tool_request(&write))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert!(
        !r.api.calls().iter().any(|call| call == "tools_run"),
        "refused tools.run reached the handler: {:?}",
        r.api.calls()
    );
    assert_eq!(
        router(r.state.clone())
            .oneshot(tool_request(&exec))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        r.api.calls(),
        ["automations_list", "automations_test", "tools_run"]
    );
}

#[tokio::test]
async fn lead_verbs_have_catalog_routes_and_exact_scopes() {
    use thegn_core::control::{Scope, required_scope};
    // THE-2172: every Lead verb is a POST route, an API_CALLS row and one
    // catalog row, at exactly the batch's scope.
    let lead = [
        ("overview.get", "/v1/overview", Scope::Read),
        ("producers.status", "/v1/producers/status", Scope::Read),
        ("notifications.list", "/v1/notifications/list", Scope::Read),
        ("notifications.ack", "/v1/notifications/ack", Scope::Write),
        ("automations.put", "/v1/automations/put", Scope::Write),
        ("automations.rm", "/v1/automations/rm", Scope::Write),
        ("automations.enable", "/v1/automations/enable", Scope::Write),
        ("automations.runs", "/v1/automations/runs", Scope::Read),
        ("approvals.list", "/v1/approvals/list", Scope::Read),
        ("approvals.request", "/v1/approvals/request", Scope::Write),
        ("approvals.resolve", "/v1/approvals/resolve", Scope::Admin),
        ("merge.drain", "/v1/merge/drain", Scope::MergeAdd),
    ];
    for (capability, path, scope) in lead {
        assert!(
            super::routes::ROUTES
                .iter()
                .any(|route| route.path == path && route.caps == [capability]),
            "missing route for {capability}"
        );
        assert!(
            super::routes::API_CALLS.contains(&(capability, "POST", path)),
            "missing POST API_CALLS row for {capability}"
        );
        let entry = thegn_core::capability::lookup(capability)
            .unwrap_or_else(|| panic!("missing capability catalog row for {capability}"));
        assert_eq!(required_scope(entry.verb), scope, "{capability}");
    }
    assert_eq!(
        required_scope(
            thegn_core::capability::lookup("approvals.resolve")
                .unwrap()
                .verb
        ),
        Scope::Admin
    );

    let r = rig(false);
    let read = token(&r, "read");
    let write = token(&r, "write");
    let git = token(&r, "git");
    let merge_add = token(&r, "merge_add");
    let admin = token(&r, "admin");
    let confined = token_with_label(
        &r,
        "read,merge_add",
        RouteToHostTokenBinding {
            owner: "provider/account/sandbox-a".into(),
            worktree: "/w".into(),
        }
        .label(),
    );
    let post = |path: &'static str, bearer: String, body: &'static str| {
        let state = r.state.clone();
        async move {
            let request = Request::builder()
                .method("POST")
                .uri(path)
                .header("authorization", format!("Bearer {bearer}"))
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap();
            router(state).oneshot(request).await.unwrap().status()
        }
    };
    // The fake leaves every Lead method at its `Unimplemented` default, so an
    // authorized call answers 501 and a refused one 403.
    let authorized = StatusCode::NOT_IMPLEMENTED;
    assert_eq!(post("/v1/overview", read.clone(), "{}").await, authorized);
    assert_eq!(
        post("/v1/notifications/ack", read.clone(), r#"{"all":true}"#).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post("/v1/notifications/ack", write.clone(), r#"{"all":true}"#).await,
        authorized
    );
    // Granting is Admin: a write token is refused, admin passes.
    assert_eq!(
        post("/v1/approvals/resolve", write.clone(), "{}").await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(post("/v1/approvals/resolve", admin, "{}").await, authorized);
    // A non-object body is a 400 once authorized.
    assert_eq!(
        post("/v1/approvals/list", read.clone(), "[]").await,
        StatusCode::BAD_REQUEST
    );
    // merge.drain: an unbound caller needs git; a naked merge_add grant fails.
    assert_eq!(
        post("/v1/merge/drain", git, r#"{"worktree":"/w"}"#).await,
        authorized
    );
    assert_eq!(
        post("/v1/merge/drain", merge_add, r#"{"worktree":"/w"}"#).await,
        StatusCode::FORBIDDEN
    );
    // A worktree-confined route-to-host token never reaches a Lead verb, not
    // even the cross-worktree reads its `read` grant would otherwise allow.
    assert_eq!(
        post("/v1/merge/drain", confined.clone(), r#"{"worktree":"/w"}"#).await,
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(
        post("/v1/overview", confined, "{}").await,
        StatusCode::PRECONDITION_FAILED
    );
}

/// THE-2878: every worker verb is a POST route, an API_CALLS row and one
/// catalog row at its scope; under-scoped calls never reach the API, the Lead
/// reaches only the daemon-gated verbs, and approving is operator-only.
#[tokio::test]
async fn worker_verbs_have_routes_exact_scopes_and_lead_gates() {
    use thegn_core::control::{Scope, required_scope};
    let workers = [
        ("workers.spawn", "/v1/workers/spawn", Scope::Write),
        ("workers.list", "/v1/workers/list", Scope::Read),
        ("workers.status", "/v1/workers/status", Scope::Read),
        ("workers.transcript", "/v1/workers/transcript", Scope::Read),
        ("workers.send", "/v1/workers/send", Scope::Write),
        ("workers.interrupt", "/v1/workers/interrupt", Scope::Write),
        ("workers.collect", "/v1/workers/collect", Scope::Git),
        ("workers.cancel", "/v1/workers/cancel", Scope::Write),
    ];
    for (capability, path, scope) in workers {
        assert!(
            super::routes::ROUTES
                .iter()
                .any(|route| route.path == path && route.caps == [capability]),
            "missing route for {capability}"
        );
        assert!(
            super::routes::API_CALLS.contains(&(capability, "POST", path)),
            "missing POST API_CALLS row for {capability}"
        );
        let entry = thegn_core::capability::lookup(capability).unwrap();
        assert_eq!(required_scope(entry.verb), scope, "{capability}");
    }

    let r = rig(false);
    let read = token(&r, "read");
    let write = token(&r, "write");
    let git = token(&r, "git");
    let admin = token(&r, "admin");
    let lead = token_with_label(&r, "read,write,git,admin", LEAD_LABEL.to_string());
    // The fake leaves `workers_call` at `Unimplemented`: authorized = 501.
    let authorized = StatusCode::NOT_IMPLEMENTED;
    let id = serde_json::json!({ "id": format!("wk-{}", "a".repeat(32)) });
    for (path, under, enough) in [
        ("/v1/workers/list", None, &read),
        ("/v1/workers/status", None, &read),
        ("/v1/workers/transcript", None, &read),
        ("/v1/workers/spawn", Some(&read), &write),
        ("/v1/workers/send", Some(&read), &write),
        ("/v1/workers/interrupt", Some(&read), &write),
        ("/v1/workers/cancel", Some(&read), &write),
        ("/v1/workers/collect", Some(&write), &git),
    ] {
        if let Some(under) = under {
            assert_eq!(
                post_json(&r, path, under, id.clone()).await.0,
                StatusCode::FORBIDDEN,
                "{path} under-scoped"
            );
        }
        assert_eq!(
            post_json(&r, path, enough, id.clone()).await.0,
            authorized,
            "{path}"
        );
    }
    assert_eq!(
        post_json(&r, "/v1/workers/approve", &write, id.clone())
            .await
            .0,
        StatusCode::FORBIDDEN,
        "write scope cannot grant an approval"
    );
    assert_eq!(
        post_json(&r, "/v1/workers/approve", &admin, id.clone())
            .await
            .0,
        authorized,
        "operator scope reaches the approval boundary"
    );
    assert!(
        !r.api.calls().iter().any(|call| call.starts_with("workers")),
        "the fake records no worker calls: {:?}",
        r.api.calls()
    );
    // The Lead reaches reads and daemon-gated worker operations; approval
    // remains an operator-only action.
    for path in [
        "/v1/workers/list",
        "/v1/workers/spawn",
        "/v1/workers/send",
        "/v1/workers/interrupt",
        "/v1/workers/cancel",
    ] {
        assert_eq!(
            post_json(&r, path, &lead, id.clone()).await.0,
            authorized,
            "{path} for the Lead"
        );
    }
    // Collect is allowed to the Lead only for an owned worker and its
    // registered target worktree; a bare id names neither.
    assert_eq!(
        post_json(&r, "/v1/workers/collect", &lead, id.clone())
            .await
            .0,
        StatusCode::FORBIDDEN,
        "/v1/workers/collect for the Lead without an owned target"
    );
    for path in ["/v1/workers/approve"] {
        let (status, body) = post_json(&r, path, &lead, id.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        assert!(
            refusal_text(&body).starts_with(thegn_core::lead_confine::REFUSAL_PREFIX),
            "{body}"
        );
    }
    // A non-object body is refused once authorized.
    assert_eq!(
        post_json(&r, "/v1/workers/list", &read, serde_json::json!([]))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
}

/// THE-2197: pause is Write, resume is Admin, and a Lead token is refused
/// resume even when it somehow holds admin scope.
#[tokio::test]
async fn automations_pause_is_write_and_resume_refuses_write_and_lead_tokens() {
    use thegn_core::control::{Scope, required_scope};
    for (capability, path, scope) in [
        ("automations.pause", "/v1/automations/pause", Scope::Write),
        ("automations.resume", "/v1/automations/resume", Scope::Admin),
    ] {
        assert!(
            super::routes::ROUTES
                .iter()
                .any(|route| route.path == path && route.caps == [capability]),
            "missing route for {capability}"
        );
        assert!(
            super::routes::API_CALLS.contains(&(capability, "POST", path)),
            "missing POST API_CALLS row for {capability}"
        );
        let entry = thegn_core::capability::lookup(capability).unwrap();
        assert_eq!(required_scope(entry.verb), scope, "{capability}");
    }

    let r = rig(false);
    let read = token(&r, "read");
    let write = token(&r, "write");
    let admin = token(&r, "admin");
    let lead = token_with_label(&r, "read,write,admin", LEAD_LABEL.to_string());
    // The fake leaves both methods at `Unimplemented`: authorized = 501.
    let authorized = StatusCode::NOT_IMPLEMENTED;
    let pause = "/v1/automations/pause";
    let resume = "/v1/automations/resume";
    let empty = serde_json::json!({});
    assert_eq!(
        post_json(&r, pause, &read, empty.clone()).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post_json(&r, pause, &write, empty.clone()).await.0,
        authorized
    );
    assert_eq!(
        post_json(&r, pause, &lead, empty.clone()).await.0,
        authorized
    );
    assert_eq!(
        post_json(&r, resume, &write, empty.clone()).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post_json(&r, resume, &admin, empty.clone()).await.0,
        authorized
    );
    let (status, body) = post_json(&r, resume, &lead, empty).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let text = refusal_text(&body);
    assert!(
        text.starts_with(thegn_core::lead_confine::REFUSAL_PREFIX),
        "{body}"
    );
    assert!(
        text.contains("only the operator resumes automations"),
        "{body}"
    );
}

/// The new wire types survive a serde round-trip, and `PushedNote`'s optional
/// fields default when absent (the minimal `{"title": …}` push is valid).
#[test]
fn pr_status_row_and_pushed_note_serde_round_trip() {
    let row = super::PrStatusRow {
        worktree: "/w/x".into(),
        branch: "feat".into(),
        number: 7,
        title: "t".into(),
        state: "MERGED".into(),
        url: "https://forge/pr/7".into(),
        is_draft: true,
        fetched_at: 123,
    };
    let back: super::PrStatusRow =
        serde_json::from_str(&serde_json::to_string(&row).unwrap()).unwrap();
    assert_eq!(back, row);

    let note = super::PushedNote {
        title: "hi".into(),
        body: "there".into(),
        urgency: Some("alert".into()),
        source: Some("ci".into()),
        kind: None,
        worktree: None,
        automation_origin: None,
    };
    let back: super::PushedNote =
        serde_json::from_str(&serde_json::to_string(&note).unwrap()).unwrap();
    assert_eq!(back, note);

    let minimal: super::PushedNote = serde_json::from_str(r#"{"title":"t","body":""}"#).unwrap();
    assert_eq!(minimal.title, "t");
    assert!(minimal.body.is_empty());
    assert_eq!(minimal.urgency, None);
    assert_eq!(minimal.source, None);
    assert_eq!(minimal.kind, None);
    assert_eq!(minimal.worktree, None);
    assert_eq!(minimal.automation_origin, None);
}

#[tokio::test]
async fn removed_browser_route_is_stably_unknown_while_preview_remains_available() {
    let r = rig(true);
    assert_eq!(call(&r, "GET", "/v1/sessions", None).await, StatusCode::OK);
    assert_eq!(call(&r, "GET", "/v1/pairings", None).await, StatusCode::OK);
    // Old HTTP clients get the router's stable unknown-route behavior, not an
    // advertised operation that can only answer Unimplemented.
    let calls_before_removed_route = r.api.calls();
    assert_eq!(
        call(&r, "POST", "/v1/browser", None).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(r.api.calls(), calls_before_removed_route);

    let exec = token(&r, "exec");
    assert_eq!(
        call(&r, "POST", "/v1/preview/fetch", Some(&exec)).await,
        StatusCode::OK
    );
    assert_eq!(
        r.api.calls().last().map(String::as_str),
        Some("preview_fetch")
    );
    // Push registration is reserved for AI 422/423 — absent in v1 (404).
    assert_eq!(
        call(&r, "POST", "/v1/push/register", None).await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn local_admin_fails_closed_for_mismatched_or_unknown_peer_but_tokens_escape() {
    let r = rig(true);
    let read = token(&r, "read");
    let mismatch = Some(crate::ipc::PeerIdentity::UnixEuid(1001));
    let unavailable = Some(crate::ipc::PeerIdentity::Unavailable("test failure".into()));

    assert_eq!(
        call_as(&r, "GET", "/v1/sessions", None, mismatch.clone()).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call_as(&r, "GET", "/v1/sessions", Some(&read), mismatch).await,
        StatusCode::OK
    );
    assert_eq!(
        call_as(&r, "GET", "/v1/sessions", None, unavailable.clone()).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call_as(&r, "GET", "/v1/sessions", Some(&read), unavailable).await,
        StatusCode::OK
    );
    assert_eq!(
        call_as(&r, "GET", "/v1/sessions", None, None).await,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn local_admin_off_requires_token_even_for_same_uid() {
    let r = rig(false);
    assert_eq!(
        call(&r, "GET", "/v1/sessions", None).await,
        StatusCode::UNAUTHORIZED
    );
    let read = token(&r, "read");
    assert_eq!(
        call(&r, "GET", "/v1/sessions", Some(&read)).await,
        StatusCode::OK
    );
}

/// `daemon.shutdown` is admin-scoped: a read/git token is rejected before any
/// shutdown begins; an admin token (or a local_admin listener) reaches it.
#[tokio::test]
async fn daemon_shutdown_is_admin_scoped() {
    let r = rig(false);
    let git = token(&r, "git");
    assert_eq!(
        call(&r, "POST", "/v1/daemon/shutdown", Some(&git)).await,
        StatusCode::FORBIDDEN
    );
    assert!(
        r.api.calls().is_empty(),
        "no shutdown for a non-admin token"
    );
    let admin = token(&r, "admin");
    assert_eq!(
        call(&r, "POST", "/v1/daemon/shutdown", Some(&admin)).await,
        StatusCode::OK
    );
    assert_eq!(r.api.calls(), vec!["shutdown".to_string()]);
}

/// `GET /pair` serves an unauthenticated, self-contained redeem page with a
/// restrictive CSP and no external assets.
#[tokio::test]
async fn pair_page_is_self_contained_and_unauthenticated() {
    let r = rig(false);
    let req = Request::builder()
        .method("GET")
        .uri("/pair")
        .body(Body::empty())
        .unwrap();
    let res = router(r.state.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let ctype = res
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(ctype.contains("text/html"), "{ctype}");
    let csp = res
        .headers()
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(csp.contains("default-src 'none'"), "{csp}");
    let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
        .await
        .unwrap();
    let html = String::from_utf8(body.to_vec()).unwrap();
    assert!(html.contains("Pair a client"), "{html}");
    // Self-contained: no external asset loads (no src=/href= to a remote URL).
    assert!(!html.contains("src=\"http"), "external script");
    assert!(!html.contains("href=\"http"), "external stylesheet");
    assert!(
        r.api.calls().is_empty(),
        "the page performs no control call"
    );
}

/// A minimal capturing subscriber for the `thegn::control::audit` target, so
/// the audit-record emission can be asserted without a tracing framework dep.
mod audit_capture {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use tracing::field::{Field, Visit};
    use tracing::span;
    use tracing::{Event, Metadata, Subscriber};

    #[derive(Default, Clone)]
    pub struct Captured(pub Arc<Mutex<Vec<BTreeMap<String, String>>>>);

    impl Captured {
        pub fn records(&self) -> Vec<BTreeMap<String, String>> {
            self.0.lock().unwrap().clone()
        }
    }

    struct FieldVisitor(BTreeMap<String, String>);
    impl Visit for FieldVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0
                .insert(field.name().to_string(), format!("{value:?}"));
        }
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name().to_string(), value.to_string());
        }
    }

    /// Install an [`AuditSubscriber`] as this thread's default and return its
    /// guard.
    ///
    /// Keep at least two dispatchers registered before capture dispatchers are
    /// installed. With one dispatcher tracing-core 0.1.36 uses `JustOne`,
    /// which does not hold the registry lock while updating callsite interest;
    /// two persistent placeholders force registration and rebuilds to share
    /// the registry lock. The rebuild also repairs callsites registered before
    /// a capture subscriber existed.
    pub fn prepare_registry() {
        static PLACEHOLDERS: std::sync::OnceLock<[tracing::Dispatch; 2]> =
            std::sync::OnceLock::new();
        PLACEHOLDERS.get_or_init(|| {
            [
                tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()),
                tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()),
            ]
        });
    }

    /// Install a thread-local capture for this test's `thegn::control::audit`
    /// records, robustly against the parallel test harness.
    ///
    /// tracing-core caches each callsite's interest the first time any thread
    /// hits it. While only one dispatcher is live it takes a shortcut and asks
    /// just the *hitting thread's* default — so a parallel test with no capture
    /// that reaches the shared audit callsite first caches `never`, and every
    /// capture installed later sees no records (THE-3418). A second dispatcher
    /// kept alive for the whole process disables that shortcut: callsite
    /// registration then consults every live dispatcher, this capture
    /// included, and installing a capture rebuilds every cached interest.
    pub fn install(captured: &Captured) -> tracing::subscriber::DefaultGuard {
        install_with_setup(captured, || {})
    }

    pub fn install_with_setup(
        captured: &Captured,
        during_setup: impl FnOnce(),
    ) -> tracing::subscriber::DefaultGuard {
        let _setup = crate::control::http::AUDIT_CAPTURE_SETUP.lock().unwrap();
        during_setup();
        prepare_registry();
        let guard = tracing::subscriber::set_default(AuditSubscriber(captured.clone()));
        tracing::callsite::rebuild_interest_cache();
        guard
    }

    pub struct AuditSubscriber(pub Captured);
    impl Subscriber for AuditSubscriber {
        fn register_callsite(
            &self,
            metadata: &'static Metadata<'static>,
        ) -> tracing::subscriber::Interest {
            if metadata.target() == "thegn::control::audit" {
                tracing::subscriber::Interest::always()
            } else {
                tracing::subscriber::Interest::never()
            }
        }
        fn enabled(&self, meta: &Metadata<'_>) -> bool {
            meta.target() == "thegn::control::audit"
        }
        fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
            span::Id::from_u64(1)
        }
        fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
        fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
        fn event(&self, event: &Event<'_>) {
            if event.metadata().target() != "thegn::control::audit" {
                return;
            }
            let mut v = FieldVisitor(BTreeMap::new());
            event.record(&mut v);
            self.0.0.lock().unwrap().push(v.0);
        }
        fn enter(&self, _: &span::Id) {}
        fn exit(&self, _: &span::Id) {}
    }
}

/// Regression (THE-3416): install the shared dispatch registry before a
/// different thread registers an audit callsite, then ensure the capture sees
/// a later event after rebuilding the interest cache.
#[test]
fn audit_capture_survives_callsite_registered_on_another_thread() {
    fn emit() {
        tracing::info!(target: "thegn::control::audit", probe = "the-3416");
    }
    audit_capture::prepare_registry();
    std::thread::spawn(emit).join().unwrap();
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    emit();
    let recs = captured.records();
    assert_eq!(recs.len(), 1, "{recs:?}");
    assert_eq!(recs[0].get("probe").map(String::as_str), Some("the-3416"));
}

/// THE-3418: an audit callsite first reached by a parallel test thread that has
/// no capture must still deliver to this thread's capture. Without the
/// keep-alive dispatcher in `audit_capture::install`, the other thread caches
/// `never` for the callsite and the record below is silently dropped.
#[test]
fn audit_capture_survives_a_callsite_first_hit_on_another_thread() {
    let captured = audit_capture::Captured::default();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let mut emitter = None;
    let _guard = audit_capture::install_with_setup(&captured, || {
        emitter = Some(std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            super::http::audit_lead_refusal(
                "pairing",
                "test",
                thegn_core::control::Verb::OpenSession,
                "worktree",
            );
        }));
        started_rx.recv().unwrap();
    });
    // The other thread hit the callsite first, with no capture of its own; the
    // capture is thread-local, so only this thread's record lands in it.
    emitter.unwrap().join().unwrap();
    super::http::audit_lead_refusal(
        "pairing",
        "test",
        thegn_core::control::Verb::OpenSession,
        "worktree",
    );
    let recs = captured.records();
    assert_eq!(recs.len(), 1, "{recs:?}");
    assert_eq!(
        recs[0].get("outcome").map(String::as_str),
        Some("lead_confined")
    );
}

/// Every mutating control call, the network-reaching exec-scoped preview fetch,
/// and every scope rejection emits one structured audit record on
/// `thegn::control::audit`, naming the caller, capability, resource and outcome
/// — never a secret.
#[tokio::test]
async fn mutating_calls_and_rejections_emit_audit_records() {
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);

    let r = rig(false);
    let git = token(&r, "git");
    // git.commit with git scope → an ok record naming the worktree ("/w").
    assert_eq!(
        call(&r, "POST", "/v1/git/commit", Some(&git)).await,
        StatusCode::OK
    );
    // sessions.input with git (lacks write) → a no_scope record.
    assert_eq!(
        call(&r, "POST", "/v1/sessions/s1/input", Some(&git)).await,
        StatusCode::FORBIDDEN
    );
    // A read GET emits nothing (not a mutating verb, and it authorized).
    let read = token(&r, "read");
    assert_eq!(
        call(&r, "GET", "/v1/sessions", Some(&read)).await,
        StatusCode::OK
    );
    let exec = token(&r, "exec");
    assert_eq!(
        call(&r, "POST", "/v1/preview/fetch", Some(&exec)).await,
        StatusCode::OK
    );

    let recs = captured.records();
    let ok = recs.iter().find(|m| {
        m.get("capability").map(String::as_str) == Some("git.commit")
            && m.get("outcome").map(String::as_str) == Some("ok")
    });
    let ok = ok.expect("git.commit ok record");
    assert_eq!(ok.get("resource").map(String::as_str), Some("/w"));
    assert!(ok.contains_key("pairing_id"));
    assert!(recs.iter().any(|m| {
        m.get("capability").map(String::as_str) == Some("sessions.input")
            && m.get("outcome").map(String::as_str) == Some("no_scope")
    }));
    assert!(recs.iter().any(|m| {
        m.get("capability").map(String::as_str) == Some("preview.fetch")
            && m.get("outcome").map(String::as_str) == Some("ok")
    }));
    // A read GET produced no record.
    assert!(
        !recs
            .iter()
            .any(|m| m.get("capability").map(String::as_str) == Some("sessions.list")),
        "read verbs are not audited: {recs:?}"
    );
    // No record carries a token secret (only the public pairing id half).
    for m in &recs {
        for v in m.values() {
            // THE-3419: check every bearer this test used, and the secret
            // prefix anywhere in a value, not only at its start.
            assert!(!v.contains(&git), "audit record leaked a token: {m:?}");
            assert!(!v.contains(&read), "audit record leaked a token: {m:?}");
            assert!(!v.contains("tgc1_"), "audit record leaked a token: {m:?}");
        }
    }
}

/// Use the shipping client encoder and the real Axum extractor/handlers. In
/// particular a literal `%2F` in an opaque plugin key must survive one decode.
#[tokio::test]
async fn issue_identity_roundtrips_client_encoding_through_real_router() {
    for id in [
        "github:owner/repo#42",
        "plugin:demo:客户/任务#7%2Fnext: key?",
    ] {
        for (method, suffix, operation) in [
            ("GET", "", "issues_get"),
            ("POST", "", "issues_update"),
            ("POST", "/comment", "issues_comment"),
        ] {
            let r = rig(false);
            let admin = token(&r, "admin");
            let path = super::client::encoded_issue_path(id, suffix).unwrap();
            let request = Request::builder()
                .method(method)
                .uri(path)
                .header("authorization", format!("Bearer {admin}"))
                .header("content-type", "application/json")
                .body(Body::from(if suffix.is_empty() {
                    "{}"
                } else {
                    r#"{"body":"fixture"}"#
                }))
                .unwrap();
            let response = router(r.state.clone()).oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
            let expected = if operation == "issues_comment" {
                format!("{operation}:{id}:body=fixture")
            } else {
                format!("{operation}:{id}")
            };
            assert_eq!(r.api.calls(), vec![expected]);
        }
    }
}

#[tokio::test]
async fn issue_routes_forward_optional_repo_context() {
    let encoded_repo = "%2Ftmp%2Frepo%20with%20space";
    let cases = [
        ("GET", "/v1/issues".to_string(), "", "issues_list"),
        (
            "GET",
            format!("/v1/issues?repo={encoded_repo}"),
            "",
            "issues_list:repo=/tmp/repo with space",
        ),
        (
            "GET",
            format!("/v1/issues/ABC?repo={encoded_repo}"),
            "",
            "issues_get:ABC:repo=/tmp/repo with space",
        ),
        (
            "POST",
            format!("/v1/issues/ABC?repo={encoded_repo}"),
            "{}",
            "issues_update:ABC:repo=/tmp/repo with space",
        ),
        (
            "POST",
            format!("/v1/issues/ABC/comment?repo={encoded_repo}"),
            r#"{"body":"fixture"}"#,
            "issues_comment:ABC:repo=/tmp/repo with space:body=fixture",
        ),
    ];
    for (method, path, body, call) in cases {
        let r = rig(false);
        let admin = token(&r, "admin");
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {admin}"))
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let response = router(r.state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
        assert_eq!(r.api.calls(), vec![call.to_string()]);
    }
}

#[tokio::test]
async fn issue_routes_forward_an_account() {
    let cases = [
        (
            "GET",
            "/v1/issues/ABC?account=work",
            "",
            "issues_get:ABC:account=work",
        ),
        (
            "POST",
            "/v1/issues/ABC?account=work",
            "{}",
            "issues_update:ABC:account=work",
        ),
        (
            "POST",
            "/v1/issues/ABC/comment?account=work",
            r#"{"body":"fixture"}"#,
            "issues_comment:ABC:account=work:body=fixture",
        ),
        (
            "GET",
            "/v1/issues/ABC?repo=%2Ftmp%2Fr&account=work",
            "",
            "issues_get:ABC:repo=/tmp/r:account=work",
        ),
        (
            "POST",
            "/v1/issues/ABC?repo=%2Ftmp%2Fr&account=work",
            "{}",
            "issues_update:ABC:repo=/tmp/r:account=work",
        ),
        (
            "POST",
            "/v1/issues/ABC/comment?repo=%2Ftmp%2Fr&account=work",
            r#"{"body":"fixture"}"#,
            "issues_comment:ABC:repo=/tmp/r:account=work:body=fixture",
        ),
    ];
    for (method, path, body, call) in cases {
        let r = rig(false);
        let admin = token(&r, "admin");
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {admin}"))
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let response = router(r.state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
        assert_eq!(r.api.calls(), vec![call.to_string()]);
    }
}

#[tokio::test]
async fn issue_get_rejects_list_filters_with_400() {
    let r = rig(false);
    let admin = token(&r, "admin");
    let request = Request::builder()
        .method("GET")
        .uri("/v1/issues/ABC?status=open")
        .header("authorization", format!("Bearer {admin}"))
        .body(Body::empty())
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(r.api.calls().is_empty());
}

#[tokio::test]
async fn malformed_issue_identity_reaches_no_control_api_operation() {
    for encoded in [
        "linear%3Abad%20key",
        "github%3Ao%2Fr%230",
        "github%3A--help%2Frepo%231",
        "plugin%3Ademo%3Abad%00key",
        "%FF",
    ] {
        for (method, suffix) in [("GET", ""), ("POST", ""), ("POST", "/comment")] {
            let r = rig(false);
            let admin = token(&r, "admin");
            let request = Request::builder()
                .method(method)
                .uri(format!("/v1/issues/{encoded}{suffix}"))
                .header("authorization", format!("Bearer {admin}"))
                .header("content-type", "application/json")
                .body(Body::from(if suffix.is_empty() {
                    "{}"
                } else {
                    r#"{"body":"fixture"}"#
                }))
                .unwrap();
            let response = router(r.state.clone()).oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert!(r.api.calls().is_empty());
        }
    }
}

#[tokio::test]
async fn dispatches_list_page_params_reach_the_api() {
    let r = rig(false);
    let read = token(&r, "read");
    let request = Request::builder()
        .method("GET")
        .uri("/v1/dispatches?limit=5&before=7")
        .header("authorization", format!("Bearer {read}"))
        .body(Body::empty())
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
        serde_json::json!({"dispatches": [], "truncated": false, "next_before": null})
    );
    assert_eq!(
        r.api.calls(),
        vec!["dispatches_list:before=Some(7):limit=5"]
    );

    let r = rig(false);
    let read = token(&r, "read");
    let request = Request::builder()
        .method("GET")
        .uri("/v1/dispatches")
        .header("authorization", format!("Bearer {read}"))
        .body(Body::empty())
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        r.api.calls(),
        vec!["dispatches_list:before=None:limit=2048"]
    );
}

#[tokio::test]
async fn dispatches_list_refuses_an_out_of_range_limit_before_the_api() {
    for limit in [0, 4097] {
        let r = rig(false);
        let read = token(&r, "read");
        let request = Request::builder()
            .method("GET")
            .uri(format!("/v1/dispatches?limit={limit}"))
            .header("authorization", format!("Bearer {read}"))
            .body(Body::empty())
            .unwrap();
        let response = router(r.state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(r.api.calls().is_empty());
    }
}

#[test]
fn ci_logs_reply_without_warnings_still_decodes() {
    let reply: super::CiLogsReply = serde_json::from_value(serde_json::json!({
        "worktree": "/repo",
        "run_id": "run",
        "job_id": "job",
        "logs": [],
        "source": "cache",
        "fetched_at": 1,
        "truncated": false,
        "redacted": true
    }))
    .unwrap();

    assert!(reply.warnings.is_empty());
    let encoded = serde_json::to_value(reply).unwrap();
    assert!(encoded.get("warnings").is_none());
}

#[test]
fn ci_logs_reply_carries_redaction_changed_and_older_replies_decode() {
    let legacy: super::CiLogsReply = serde_json::from_value(serde_json::json!({
        "worktree": "/repo",
        "run_id": "run",
        "job_id": "job",
        "logs": [],
        "source": "cache",
        "fetched_at": 1,
        "truncated": false,
        "redacted": true
    }))
    .unwrap();
    assert_eq!(legacy.redaction_changed, None);

    let changed: super::CiLogsReply = serde_json::from_value(serde_json::json!({
        "worktree": "/repo",
        "run_id": "run",
        "job_id": "job",
        "logs": [],
        "source": "cache",
        "fetched_at": 1,
        "truncated": false,
        "redacted": true,
        "redaction_changed": true
    }))
    .unwrap();
    assert_eq!(changed.redaction_changed, Some(true));

    let unchanged: super::CiLogsReply = serde_json::from_value(serde_json::json!({
        "worktree": "/repo",
        "run_id": "run",
        "job_id": "job",
        "logs": [],
        "source": "cache",
        "fetched_at": 1,
        "truncated": false,
        "redacted": true,
        "redaction_changed": false
    }))
    .unwrap();
    assert_eq!(unchanged.redaction_changed, Some(false));

    let encoded_legacy = serde_json::to_value(&legacy).unwrap();
    assert_eq!(
        encoded_legacy.get("redaction_changed"),
        Some(&serde_json::Value::Null)
    );
    let encoded_changed = serde_json::to_value(super::CiLogsReply {
        redaction_changed: Some(true),
        ..legacy
    })
    .unwrap();
    assert_eq!(
        encoded_changed.get("redaction_changed"),
        Some(&serde_json::json!(true))
    );
}

#[test]
fn issue_listing_serializes_issues_complete_and_incomplete() {
    let encoded = serde_json::to_value(super::IssueListing {
        issues: vec![],
        cursor: Some("page-2".into()),
        complete: false,
        incomplete: vec![super::IssueListGap {
            account: "work".into(),
            provider: "linear".into(),
            kind: "partial".into(),
            reason: "page cap".into(),
        }],
    })
    .unwrap();

    assert!(
        encoded
            .get("issues")
            .is_some_and(serde_json::Value::is_array)
    );
    assert_eq!(
        encoded.get("complete"),
        Some(&serde_json::Value::Bool(false))
    );
    assert_eq!(encoded["incomplete"][0]["kind"], "partial");
    assert_eq!(encoded["cursor"], "page-2");
    let old_reply: super::IssueListing = serde_json::from_value(serde_json::json!({
        "issues": [], "complete": true, "incomplete": []
    }))
    .unwrap();
    assert_eq!(old_reply.cursor, None);
    assert!(serde_json::from_value::<super::IssueListing>(serde_json::json!({})).is_err());
}

#[test]
fn plugins_status_reply_defaults_decode_and_round_trip() {
    let minimal: super::PluginsStatusReply =
        serde_json::from_str(r#"{"published":false,"live":false}"#).unwrap();
    assert_eq!(minimal, super::PluginsStatusReply::default());
    let full = super::PluginsStatusReply {
        published: true,
        live: true,
        pid: Some(17),
        published_at_ms: Some(123),
        rows: vec![thegn_core::plugin_status::PluginStatusRow {
            plugin: "sample".into(),
            rejected: 2,
            ..Default::default()
        }],
    };
    let encoded = serde_json::to_vec(&full).unwrap();
    assert_eq!(
        serde_json::from_slice::<super::PluginsStatusReply>(&encoded).unwrap(),
        full
    );
}

struct PluginsStatusApi {
    reply: super::PluginsStatusReply,
    calls: std::sync::atomic::AtomicUsize,
}

impl ControlApi for PluginsStatusApi {
    fn list_sessions(&self) -> BoxFuture<'_, ControlResult<Vec<SessionInfo>>> {
        panic!("unexpected list_sessions")
    }
    fn open(&self, _spec: OpenSpec) -> BoxFuture<'_, ControlResult<SessionInfo>> {
        panic!("unexpected open")
    }
    fn attach<'a>(
        &'a self,
        _client_id: &'a str,
        _session: &'a str,
        _kind: AttachKind,
        _rows: u16,
        _cols: u16,
        _history: bool,
    ) -> BoxFuture<'a, ControlResult<AttachReply>> {
        panic!("unexpected attach")
    }
    fn detach<'a>(
        &'a self,
        _client_id: &'a str,
        _session: &'a str,
    ) -> BoxFuture<'a, ControlResult<()>> {
        panic!("unexpected detach")
    }
    fn detach_attachment<'a>(
        &'a self,
        _client_id: &'a str,
        _session: &'a str,
        _attachment_id: u64,
    ) -> BoxFuture<'a, ControlResult<()>> {
        panic!("unexpected detach_attachment")
    }
    fn send_input<'a>(
        &'a self,
        _session: &'a str,
        _bytes: Vec<u8>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        panic!("unexpected send_input")
    }
    fn resize<'a>(
        &'a self,
        _session: &'a str,
        _rows: u16,
        _cols: u16,
    ) -> BoxFuture<'a, ControlResult<()>> {
        panic!("unexpected resize")
    }
    fn snapshot<'a>(&'a self, _session: &'a str) -> BoxFuture<'a, ControlResult<EventFrame>> {
        panic!("unexpected snapshot")
    }
    fn kill<'a>(&'a self, _session: &'a str) -> BoxFuture<'a, ControlResult<()>> {
        panic!("unexpected kill")
    }
    fn open_worktree<'a>(
        &'a self,
        _repo: &'a str,
        _branch: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        panic!("unexpected open_worktree")
    }
    fn merge_add<'a>(&'a self, _worktree: &'a str) -> BoxFuture<'a, ControlResult<String>> {
        panic!("unexpected merge_add")
    }
    fn merge_clear<'a>(&'a self, _worktree: &'a str) -> BoxFuture<'a, ControlResult<usize>> {
        panic!("unexpected merge_clear")
    }
    fn merge_list<'a>(
        &'a self,
        _worktree: &'a str,
    ) -> BoxFuture<'a, ControlResult<Vec<thegn_core::db::MergeQueueRow>>> {
        panic!("unexpected merge_list")
    }
    fn git_status<'a>(
        &'a self,
        _worktree: &'a str,
    ) -> BoxFuture<'a, ControlResult<Vec<GitFileStatus>>> {
        panic!("unexpected git_status")
    }
    fn git_stage<'a>(
        &'a self,
        _worktree: &'a str,
        _paths: &'a [String],
    ) -> BoxFuture<'a, ControlResult<()>> {
        panic!("unexpected git_stage")
    }
    fn git_commit<'a>(
        &'a self,
        _worktree: &'a str,
        _message: &'a str,
    ) -> BoxFuture<'a, ControlResult<String>> {
        panic!("unexpected git_commit")
    }
    fn pr_status(&self) -> BoxFuture<'_, ControlResult<Vec<super::PrStatusRow>>> {
        panic!("unexpected pr_status")
    }
    fn notify_push(&self, _note: super::PushedNote) -> BoxFuture<'_, ControlResult<i64>> {
        panic!("unexpected notify_push")
    }
    fn lease_status(&self) -> BoxFuture<'_, ControlResult<Vec<LeaseRow>>> {
        panic!("unexpected lease_status")
    }
    fn plugins_status(&self) -> BoxFuture<'_, ControlResult<super::PluginsStatusReply>> {
        self.calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let reply = self.reply.clone();
        Box::pin(async move { Ok(reply) })
    }
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Arc<EventFrame>> {
        panic!("unexpected subscribe")
    }
    fn shutdown(&self) -> BoxFuture<'_, ()> {
        panic!("unexpected shutdown")
    }
}

#[tokio::test]
async fn plugins_status_route_requires_read_scope_and_serves_the_api_result() {
    let rig = rig(false);
    let reply = super::PluginsStatusReply {
        published: true,
        live: false,
        pid: Some(42),
        published_at_ms: Some(456),
        rows: vec![thegn_core::plugin_status::PluginStatusRow {
            plugin: "route-test".into(),
            ..Default::default()
        }],
    };
    let api = Arc::new(PluginsStatusApi {
        reply: reply.clone(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let mut state = rig.state.clone();
    state.api = api.clone();
    let no_scope = token(&rig, "");
    let denied = Request::builder()
        .method("GET")
        .uri("/v1/plugins/status")
        .header("authorization", format!("Bearer {no_scope}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router(state.clone())
            .oneshot(denied)
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(api.calls.load(std::sync::atomic::Ordering::Relaxed), 0);

    let read = token(&rig, "read");
    let response = router(state)
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/plugins/status")
                .header("authorization", format!("Bearer {read}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<super::PluginsStatusReply>(&body).unwrap(),
        reply
    );
    assert_eq!(api.calls.load(std::sync::atomic::Ordering::Relaxed), 1);
}

async fn post_zone_assign(r: &Rig, bearer: &str) -> StatusCode {
    let req = Request::builder()
        .method("POST")
        .uri("/v1/zones/assign")
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .body(Body::from(r#"{"repo":"/w","zone":"dev"}"#))
        .unwrap();
    router(r.state.clone()).oneshot(req).await.unwrap().status()
}

async fn post_sandbox_profile_set(r: &Rig, bearer: &str, body: &'static str) -> StatusCode {
    let req = Request::builder()
        .method("POST")
        .uri("/v1/worktrees/sandbox-profile/set")
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    router(r.state.clone()).oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn sandbox_profile_set_shape_is_strict_and_clearing_is_explicit() {
    let r = rig(false);
    let admin = token(&r, "admin");
    for body in [
        // A misspelled key must never clear the pin.
        r#"{"worktree":"/w","profle":"sealed"}"#,
        // Neither `profile` nor `clear: true`.
        r#"{"worktree":"/w"}"#,
        // Both.
        r#"{"worktree":"/w","profile":"sealed","clear":true}"#,
    ] {
        let status = post_sandbox_profile_set(&r, &admin, body).await;
        assert!(status.is_client_error(), "{body} -> {status}");
    }
    assert!(r.api.calls().is_empty());
    assert_eq!(
        post_sandbox_profile_set(&r, &admin, r#"{"worktree":"/w","clear":true}"#).await,
        StatusCode::OK
    );
    assert_eq!(r.api.calls(), ["sandbox_profile_set:/w:None"]);
}

#[tokio::test]
async fn zones_list_and_assign_require_read_and_git_scopes() {
    let r = rig(false);
    let read = token(&r, "read");
    assert_eq!(
        call(&r, "GET", "/v1/zones?repo=%2Fw", Some(&read)).await,
        StatusCode::OK
    );
    assert_eq!(r.api.calls(), ["zone_list:Some(\"/w\")"]);
    let write = token(&r, "write");
    assert_eq!(post_zone_assign(&r, &write).await, StatusCode::FORBIDDEN);
    let git = token(&r, "git");
    assert_eq!(post_zone_assign(&r, &git).await, StatusCode::OK);
    assert_eq!(
        r.api.calls(),
        ["zone_list:Some(\"/w\")", "zone_assign:/w:Some(\"dev\")"]
    );
}

// --- Lead confinement (`thegn_core::lead_confine`) ------------------------------

const LEAD_LABEL: &str = "lead:g/0";

/// A pairing-code-shaped string the fake's pane snapshot shows (b155).
const SNAPSHOT_SECRET: &str =
    "tgp1_0123abcd_ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";

async fn get_json(rig: &Rig, path: &str, bearer: &str) -> (StatusCode, serde_json::Value) {
    let request = Request::builder()
        .method("GET")
        .uri(path)
        .header("authorization", format!("Bearer {bearer}"))
        .body(Body::empty())
        .unwrap();
    let response = router(rig.state.clone()).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, value)
}

fn snapshot_text(body: &serde_json::Value) -> String {
    use base64::Engine as _;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(body["ansi_b64"].as_str().unwrap())
        .unwrap();
    String::from_utf8(raw).unwrap()
}

/// b155 (6d): a Lead-confined `issues.comment` reaches the daemon's
/// `issues_comment_confined` gate with the verified label; an ordinary
/// caller still reaches the plain method.
#[tokio::test]
async fn lead_confined_issue_comment_routes_to_the_confined_method() {
    let r = rig(false);
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let write = token(&r, "write");
    let (status, _) = post_json(
        &r,
        "/v1/issues/linear:THE-1/comment",
        &lead,
        serde_json::json!({ "body": "hello" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = post_json(
        &r,
        "/v1/issues/linear:THE-1/comment",
        &write,
        serde_json::json!({ "body": "hello" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_IMPLEMENTED,
        "the fake's plain method"
    );
    assert_eq!(
        r.api.calls(),
        [
            format!("issues_comment_confined:linear:THE-1:{LEAD_LABEL}"),
            "issues_comment:linear:THE-1:body=hello".to_string(),
        ]
    );
    // A confined update reaches the defaulted confined method, which fails
    // closed without touching the tracker.
    let (status, _) = post_json(
        &r,
        "/v1/issues/linear:THE-1",
        &lead,
        serde_json::json!({ "title": "x" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    assert!(r.api.issue_patches.lock().unwrap().is_empty());
}

#[tokio::test]
async fn issues_create_requires_write_scope_before_the_api_call() {
    let r = rig(false);
    let read = token(&r, "read");
    let write = token(&r, "write");
    let draft = serde_json::json!({ "title": "Follow-up", "body": "details" });
    let (status, _) = post_json(
        &r,
        "/v1/issues?account=repo-linear&repo=%2Frepo",
        &read,
        draft.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        r.api.calls().is_empty(),
        "read-only refusal must happen before tracker routing"
    );

    let (status, _) = post_json(
        &r,
        "/v1/issues?account=repo-linear&repo=%2Frepo",
        &write,
        draft,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_IMPLEMENTED,
        "the fake API records granted writes"
    );
    assert_eq!(
        r.api.calls(),
        ["issues_create:Follow-up:repo=/repo:account=repo-linear"]
    );

    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let (status, _) = post_json(
        &r,
        "/v1/issues",
        &lead,
        serde_json::json!({ "title": "Lead follow-up" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    let calls = r.api.calls();
    assert_eq!(
        calls.last().map(String::as_str),
        Some(format!("issues_create_confined:Lead follow-up:{LEAD_LABEL}").as_str())
    );
}

/// b155: a Lead-confined `sessions.snapshot` has token shapes redacted; an
/// ordinary caller sees the screen unchanged.
#[tokio::test]
async fn lead_confined_snapshot_is_redacted() {
    let r = rig(false);
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let read = token(&r, "read");
    let (status, body) = get_json(&r, "/v1/sessions/s1/snapshot", &lead).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let text = snapshot_text(&body);
    assert!(!text.contains(SNAPSHOT_SECRET), "{text}");
    assert!(
        text.contains(thegn_core::lead_confine::REDACTED_CREDENTIAL),
        "{text}"
    );
    let (status, body) = get_json(&r, "/v1/sessions/s1/snapshot", &read).await;
    assert_eq!(status, StatusCode::OK);
    assert!(snapshot_text(&body).contains(SNAPSHOT_SECRET));
}

/// b155: redeem is Write and refused for the Lead; halt is Admin (a Write
/// token is refused); profile_env is Read and reaches the daemon for the
/// Lead; none of the three is an MCP surface.
#[tokio::test]
async fn b155_spine_verbs_scope_and_lead_rows() {
    use thegn_core::control::{Scope, required_scope};
    for (capability, path, scope) in [
        ("approvals.redeem", "/v1/approvals/redeem", Scope::Write),
        ("automations.halt", "/v1/automations/halt", Scope::Admin),
        (
            "mcp_proxy.profile_env",
            "/v1/mcp_proxy/profile_env",
            Scope::Read,
        ),
    ] {
        assert!(
            super::routes::ROUTES
                .iter()
                .any(|route| route.path == path && route.caps == [capability]),
            "missing route for {capability}"
        );
        assert!(
            super::routes::API_CALLS.contains(&(capability, "POST", path)),
            "missing POST API_CALLS row for {capability}"
        );
        let entry = thegn_core::capability::lookup(capability).unwrap();
        assert_eq!(required_scope(entry.verb), scope, "{capability}");
        assert!(
            !entry
                .surfaces
                .contains(thegn_core::capability::Surface::Mcp),
            "{capability} must never be an MCP tool"
        );
    }
    let r = rig(false);
    let write = token(&r, "write");
    let admin = token(&r, "admin");
    let lead = token_with_label(&r, "read,write,admin", LEAD_LABEL.to_string());
    let authorized = StatusCode::NOT_IMPLEMENTED;
    let halt = "/v1/automations/halt";
    let empty = serde_json::json!({});
    assert_eq!(
        post_json(&r, halt, &write, empty.clone()).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post_json(&r, halt, &admin, empty.clone()).await.0,
        authorized
    );
    let (status, body) = post_json(&r, halt, &lead, empty).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        refusal_text(&body).contains("only the operator halts automations"),
        "{body}"
    );
    let redeem = "/v1/approvals/redeem";
    let answer = serde_json::json!({ "nonce": "n", "decision": "approve" });
    assert_eq!(
        post_json(&r, redeem, &write, answer.clone()).await.0,
        StatusCode::PRECONDITION_FAILED
    );
    let (status, body) = post_json(&r, redeem, &lead, answer).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(refusal_text(&body).contains("phone"), "{body}");
    // profile_env: the Lead passes the transport (the daemon decides).
    let env = serde_json::json!({ "profile": "lead" });
    assert_eq!(
        post_json(&r, "/v1/mcp_proxy/profile_env", &lead, env)
            .await
            .0,
        authorized
    );
}

/// b155 review: a non-Lead Write token on a token-authenticated listener
/// cannot redeem (the code alone must not approve; only the signed inbox,
/// dispatching as implicit local admin, may). The API is never reached for
/// the token caller; a same-uid implicit-local-admin caller reaches it.
#[tokio::test]
async fn approvals_redeem_refuses_token_callers_but_not_implicit_local_admin() {
    let r = rig(false);
    let write = token(&r, "write");
    let answer = serde_json::json!({ "nonce": "n", "decision": "approve" });
    let (status, body) = post_json(&r, "/v1/approvals/redeem", &write, answer).await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{body}");
    assert!(refusal_text(&body).contains("signed push inbox"), "{body}");
    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());

    let local = rig(true);
    // The FakeApi keeps the trait's default (NOT_IMPLEMENTED), which proves
    // the call got past the transport to the API method.
    assert_eq!(
        call(&local, "POST", "/v1/approvals/redeem", None).await,
        StatusCode::NOT_IMPLEMENTED
    );
}

async fn post_json(
    rig: &Rig,
    path: &str,
    bearer: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .header("x-thegn-caller", "user")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = router(rig.state.clone()).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, value)
}

fn refusal_text(body: &serde_json::Value) -> String {
    body["error"].as_str().unwrap_or_default().to_string()
}

fn agent_open_body() -> serde_json::Value {
    serde_json::json!({
        "argv": [],
        "rows": 24,
        "cols": 80,
        "worktree": "/w/feature",
        "agent": { "agent": "coder", "prompt": "review the diff" },
    })
}

/// A Lead token asking `sessions.open` for a raw argv (or an env override) is
/// refused at the transport with a `lead_confined` audit record, and the API
/// is never called.
#[tokio::test]
async fn lead_confined_raw_open_is_refused_audited_and_never_dispatched() {
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());

    let (status, body) = post_json(
        &r,
        "/v1/sessions",
        &lead,
        serde_json::json!({"argv": ["/bin/sh", "-c", "id"], "rows": 24, "cols": 80}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        refusal_text(&body).starts_with(thegn_core::lead_confine::REFUSAL_PREFIX),
        "{body}"
    );

    let mut with_env = agent_open_body();
    with_env["env"] = serde_json::json!([["LD_PRELOAD", "/tmp/x.so"]]);
    let (status, _) = post_json(&r, "/v1/sessions", &lead, with_env).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());
    let recs = captured.records();
    let refused = recs
        .iter()
        .filter(|m| {
            m.get("capability").map(String::as_str) == Some("sessions.open")
                && m.get("outcome").map(String::as_str) == Some("lead_confined")
        })
        .collect::<Vec<_>>();
    assert_eq!(refused.len(), 2, "{recs:?}");
    assert_eq!(
        refused[0].get("label").map(String::as_str),
        Some(LEAD_LABEL)
    );
}

/// A Lead never enqueues or drains the merge queue, whatever its scopes
/// (b155 THE-2171): it lands only through a rule's land step or an owner
/// approval. The API is never called.
#[tokio::test]
async fn lead_confined_merge_add_and_drain_are_refused_whatever_the_scopes() {
    let r = rig(false);
    let lead = token_with_label(&r, "read,write,git", LEAD_LABEL.to_string());
    for path in ["/v1/merge/add", "/v1/merge/drain"] {
        let (status, body) =
            post_json(&r, path, &lead, serde_json::json!({"worktree": "/w"})).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
        let text = refusal_text(&body);
        assert!(
            text.starts_with(thegn_core::lead_confine::REFUSAL_PREFIX)
                && text.contains("owner approval"),
            "{path}: {body}"
        );
    }
    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());
}

/// Regression guard: a non-Lead Write token still opens a raw argv through
/// the ordinary path.
#[tokio::test]
async fn a_normal_write_token_still_opens_a_raw_argv() {
    let r = rig(false);
    let write = token(&r, "read,write");
    let (status, _) = post_json(
        &r,
        "/v1/sessions",
        &write,
        serde_json::json!({"argv": ["/bin/sh"], "rows": 24, "cols": 80}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(r.api.calls(), ["open"]);
}

/// A configured agent in a worktree passes the transport and is routed to the
/// daemon's confined open (which proves registration and the sandbox), never
/// the unconfined one.
#[tokio::test]
async fn a_lead_agent_open_goes_through_the_confined_path() {
    let r = rig(false);
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let (status, _) = post_json(&r, "/v1/sessions", &lead, agent_open_body()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(r.api.calls(), [format!("open_confined:{LEAD_LABEL}")]);
}

/// THE-3417: a Lead `sessions.open` may not resume a harness session in place
/// (`agent.resume`) or continue the harness's latest one
/// (`agent.continue_last`) — a stronger form of the refused `fork`. The
/// transport refuses it naming the field, and the API is never called.
#[tokio::test]
async fn a_lead_agent_open_cannot_resume_or_continue_a_harness_session() {
    let r = rig(false);
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let cases = [
        ("resume", serde_json::json!("sess-9")),
        ("continue_last", serde_json::json!(true)),
    ];
    for (field, value) in cases {
        let mut body = agent_open_body();
        body["agent"][field] = value;
        let (status, reply) = post_json(&r, "/v1/sessions", &lead, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{field}: {reply}");
        let text = refusal_text(&reply);
        assert!(
            text.starts_with(thegn_core::lead_confine::REFUSAL_PREFIX)
                && text.contains(&format!("`{field}`")),
            "{field}: {reply}"
        );
    }
    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());
}

/// Nothing in the request can lift the confinement: body fields and a
/// caller header are ignored; only the stored label and the listener count.
#[tokio::test]
async fn the_confinement_cannot_be_dropped_by_the_request_body() {
    let r = rig(false);
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let (status, _) = post_json(
        &r,
        "/v1/sessions",
        &lead,
        serde_json::json!({
            "argv": ["/bin/sh"],
            "rows": 24,
            "cols": 80,
            "lead_confined": false,
            "label": "phone",
            "caller": "user",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // The bare `wire --lead` label is confined too.
    let bare = token_with_label(&r, "read,write", "lead".to_string());
    let (status, _) = post_json(
        &r,
        "/v1/sessions",
        &bare,
        serde_json::json!({"argv": ["/bin/sh"], "rows": 24, "cols": 80}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());
}

/// Every caller on the Lead listener is confined, whatever its token's label.
#[tokio::test]
async fn the_lead_listener_confines_any_token() {
    let mut r = rig(false);
    r.state.lead_listener = true;
    let write = token(&r, "read,write");
    let (status, _) = post_json(
        &r,
        "/v1/sessions",
        &write,
        serde_json::json!({"argv": ["/bin/sh"], "rows": 24, "cols": 80}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(r.api.calls().is_empty());
}

/// Split, resize, fork, host git and the sandbox-profile pin are refused for
/// a Lead caller even when its scopes would allow them; reads still work.
/// (`sessions.input` is shape-checked instead; see the `lead_input_*` tests.)
#[tokio::test]
async fn lead_refused_verbs_never_reach_the_api() {
    let r = rig(false);
    // Admin too, so the sandbox-profile pin (admin-scoped) cannot pass this
    // test on an ordinary scope refusal: every 403 must be the Lead's.
    let lead = token_with_label(&r, "read,write,git,admin", LEAD_LABEL.to_string());
    for path in [
        "/v1/sessions/s1/split",
        "/v1/sessions/s1/resize",
        "/v1/git/commit",
        "/v1/git/stage",
        "/v1/worktrees/open",
        "/v1/worktrees/sandbox-profile/set",
    ] {
        let body: serde_json::Value = serde_json::from_str(default_body(path)).unwrap();
        let (status, reply) = post_json(&r, path, &lead, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {reply}");
        assert!(
            refusal_text(&reply).starts_with(thegn_core::lead_confine::REFUSAL_PREFIX),
            "{path} must be a Lead refusal, not a scope refusal: {reply}"
        );
    }
    let (status, _) = post_json(
        &r,
        "/v1/sessions/fork",
        &lead,
        serde_json::json!({"session": "s1"}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());
    assert_eq!(
        call(&r, "GET", "/v1/sessions", Some(&lead)).await,
        StatusCode::OK
    );
}

/// Plain-text Lead input (with Enter) passes the transport and is routed to
/// the daemon's confined path, which proves the session is a Lead worker;
/// never the unconfined one.
#[tokio::test]
async fn lead_input_goes_through_the_confined_path() {
    let r = rig(false);
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let (status, _) = post_json(
        &r,
        "/v1/sessions/w1/input",
        &lead,
        serde_json::json!({"text": "use option 2", "enter": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        r.api.calls(),
        [format!(
            "send_input_confined:{LEAD_LABEL}:w1:use option 2\\r"
        )]
    );
}

/// Escape sequences and other control bytes from the Lead are refused at the
/// transport, audited with the label and session id (never the text), and
/// never reach the API, whether sent as `text` or `b64`.
#[tokio::test]
async fn lead_input_with_control_bytes_is_refused_audited_and_never_dispatched() {
    use base64::Engine as _;
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let bodies = [
        serde_json::json!({"text": "\u{1b}[201~secret"}),
        serde_json::json!({"text": "secret\u{3}"}),
        serde_json::json!({
            "b64": base64::engine::general_purpose::STANDARD.encode(b"secret\x1b]52;c;eA==\x07")
        }),
        serde_json::json!({"text": "x".repeat(thegn_core::lead_input::MAX_LEAD_INPUT_BYTES + 1)}),
        // An unparseable body carries no shape: refused for the Lead too.
        serde_json::json!({}),
    ];
    let count = bodies.len();
    for body in bodies {
        let (status, reply) = post_json(&r, "/v1/sessions/w1/input", &lead, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{reply}");
        assert!(
            refusal_text(&reply).starts_with(thegn_core::lead_confine::REFUSAL_PREFIX),
            "{reply}"
        );
    }
    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());
    let refused = captured
        .records()
        .into_iter()
        .filter(|m| {
            m.get("capability").map(String::as_str) == Some("sessions.input")
                && m.get("outcome").map(String::as_str) == Some("lead_confined")
        })
        .collect::<Vec<_>>();
    assert_eq!(refused.len(), count, "{refused:?}");
    for rec in &refused {
        assert_eq!(rec.get("label").map(String::as_str), Some(LEAD_LABEL));
        assert_eq!(rec.get("resource").map(String::as_str), Some("w1"));
        assert!(rec.values().all(|v| !v.contains("secret")), "{rec:?}");
    }
}

/// Regression guard: a normal Write token's input (control bytes included)
/// takes the ordinary path, untouched by the Lead rules.
#[tokio::test]
async fn a_normal_write_token_input_is_unaffected() {
    use base64::Engine as _;
    let r = rig(false);
    let write = token(&r, "read,write");
    let (status, _) = post_json(
        &r,
        "/v1/sessions/s1/input",
        &write,
        serde_json::json!({"b64": base64::engine::general_purpose::STANDARD.encode(b"\x1b[A\x03")}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(r.api.calls(), ["send_input"]);
}

async fn post_input_keyed(
    r: &Rig,
    bearer: &str,
    key: Option<&str>,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    post_input_keyed_path(r, bearer, key, "/v1/sessions/s1/input", body).await
}

async fn post_input_keyed_path(
    r: &Rig,
    bearer: &str,
    key: Option<&str>,
    path: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    post_input_keyed_state(
        r.state.clone(),
        bearer.to_owned(),
        key.map(str::to_owned),
        path.to_owned(),
        body,
    )
    .await
}

async fn post_input_keyed_state(
    state: ControlState,
    bearer: String,
    key: Option<String>,
    path: String,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let mut request = Request::builder()
        .method("POST")
        .uri(path)
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .header("x-thegn-caller", "user");
    if let Some(key) = key.as_deref() {
        request = request.header("idempotency-key", key);
    }
    let request = request.body(Body::from(body.to_string())).unwrap();
    let response = router(state).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, value)
}

#[tokio::test]
async fn input_with_same_key_is_delivered_once() {
    let r = rig(false);
    let bearer = token(&r, "read,write");
    let key = "k".repeat(20);
    let body = serde_json::json!({"text":"ls","enter":true});
    let first = post_input_keyed(&r, &bearer, Some(&key), body.clone()).await;
    let replay = post_input_keyed(&r, &bearer, Some(&key), body).await;
    assert_eq!(first, (StatusCode::OK, serde_json::json!({"sent":true})));
    assert_eq!(replay, (StatusCode::OK, serde_json::json!({"sent":true})));
    assert_eq!(r.api.calls(), ["send_input"]);
}

#[tokio::test]
async fn concurrent_input_retry_waits_for_and_replays_first_result() {
    let r = rig(false);
    r.api
        .hold_send_input
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let bearer = token(&r, "read,write");
    let key = "k".repeat(20);
    let body = serde_json::json!({"text":"ls"});
    let first = tokio::spawn(post_input_keyed_state(
        r.state.clone(),
        bearer.clone(),
        Some(key.clone()),
        "/v1/sessions/s1/input".into(),
        body.clone(),
    ));
    r.api.send_input_started.notified().await;
    let second = tokio::spawn(post_input_keyed_state(
        r.state.clone(),
        bearer,
        Some(key),
        "/v1/sessions/s1/input".into(),
        body,
    ));
    r.api.release_send_input.notify_one();
    assert_eq!(first.await.unwrap().0, StatusCode::OK);
    assert_eq!(second.await.unwrap().0, StatusCode::OK);
    assert_eq!(r.api.calls(), ["send_input"]);
}

#[tokio::test]
async fn completed_api_error_is_replayed_without_redispatch() {
    let r = rig(false);
    r.api
        .fail_send_input
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let bearer = token(&r, "read,write");
    let key = "k".repeat(20);
    let body = serde_json::json!({"text":"ls"});
    let first = post_input_keyed(&r, &bearer, Some(&key), body.clone()).await;
    let replay = post_input_keyed(&r, &bearer, Some(&key), body).await;
    assert_eq!(first, replay);
    assert_eq!(first.0, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(r.api.calls(), ["send_input"]);
}

#[tokio::test]
async fn completed_internal_input_error_is_correlated_and_replayed() {
    let r = rig(false);
    r.api
        .fail_send_input_internal
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let bearer = token(&r, "read,write");
    let key = "k".repeat(20);
    let body = serde_json::json!({"text":"ls"});
    let first = post_input_keyed(&r, &bearer, Some(&key), body.clone()).await;
    let replay = post_input_keyed(&r, &bearer, Some(&key), body).await;
    assert_eq!(first.0, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(first.1, replay.1);
    let request_id = first.1["request_id"].as_str().expect("request id");
    assert!(super::http::valid_internal_request_id(request_id));
    let logged = super::http::internal_error_log_line(
        request_id,
        &anyhow::anyhow!("internal input write failed"),
    );
    assert!(logged.contains(&format!("request_id={request_id}")));
    assert!(logged.contains("internal input write failed"));
    assert_eq!(r.api.calls(), ["send_input"]);
}

#[tokio::test]
async fn cancelled_input_reservation_is_retryable() {
    let r = rig(false);
    r.api
        .hold_send_input
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let bearer = token(&r, "read,write");
    let key = "k".repeat(20);
    let body = serde_json::json!({"text":"ls"});
    let first = tokio::spawn(post_input_keyed_state(
        r.state.clone(),
        bearer.clone(),
        Some(key.clone()),
        "/v1/sessions/s1/input".into(),
        body.clone(),
    ));
    r.api.send_input_started.notified().await;
    first.abort();
    assert!(first.await.is_err());
    r.api
        .hold_send_input
        .store(false, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        post_input_keyed(&r, &bearer, Some(&key), body).await.0,
        StatusCode::OK
    );
    assert_eq!(r.api.calls(), ["send_input", "send_input"]);
}

#[tokio::test]
async fn input_with_same_key_and_different_body_is_409() {
    let r = rig(false);
    let bearer = token(&r, "read,write");
    let key = "k".repeat(20);
    assert_eq!(
        post_input_keyed(&r, &bearer, Some(&key), serde_json::json!({"text":"a"}))
            .await
            .0,
        StatusCode::OK
    );
    let (status, body) =
        post_input_keyed(&r, &bearer, Some(&key), serde_json::json!({"text":"b"})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "conflict");
    let (status, _) =
        post_input_keyed(&r, &bearer, Some(&key), serde_json::json!({"b64":"YQ=="})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(r.api.calls(), ["send_input"]);
}

#[tokio::test]
async fn input_without_key_is_unchanged() {
    let r = rig(false);
    let bearer = token(&r, "read,write");
    let body = serde_json::json!({"text":"ls","enter":true});
    assert_eq!(
        post_input_keyed(&r, &bearer, None, body.clone()).await.0,
        StatusCode::OK
    );
    assert_eq!(
        post_input_keyed(&r, &bearer, None, body).await.0,
        StatusCode::OK
    );
    assert_eq!(r.api.calls(), ["send_input", "send_input"]);
}

#[test]
fn idempotency_cache_is_bounded() {
    let cache = super::idempotency::InputIdempotency::default();
    let hash = super::idempotency::body_hash(b"input");
    for index in 0..=super::idempotency::INPUT_IDEMPOTENCY_CAP {
        let key = format!("key-{index:012}");
        let super::idempotency::Begin::Fresh(reservation) = cache.begin("p", "s", &key, hash)
        else {
            panic!("expected fresh reservation")
        };
        reservation.finish(super::idempotency::ReplayResponse {
            status: 200,
            body: serde_json::json!({"sent":true}),
        });
    }
    assert_eq!(cache.len(), super::idempotency::INPUT_IDEMPOTENCY_CAP);
    assert!(matches!(
        cache.begin("p", "s", "key-000000000000", hash),
        super::idempotency::Begin::Fresh(_)
    ));
    assert!(matches!(
        cache.begin("p", "s", "key-000000001000", hash),
        super::idempotency::Begin::Replay(_)
    ));
}

#[tokio::test]
async fn key_is_scoped_to_the_pairing() {
    let r = rig(false);
    let first = token(&r, "read,write");
    let second = token(&r, "read,write");
    let key = "k".repeat(20);
    let body = serde_json::json!({"text":"ls"});
    assert_eq!(
        post_input_keyed(&r, &first, Some(&key), body.clone())
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        post_input_keyed(&r, &second, Some(&key), body).await.0,
        StatusCode::OK
    );
    assert_eq!(r.api.calls(), ["send_input", "send_input"]);
}

#[tokio::test]
async fn invalid_idempotency_key_is_400() {
    let r = rig(false);
    let bearer = token(&r, "read,write");
    for key in [
        "k".repeat(15),
        "k".repeat(65),
        format!("{}x/y", "k".repeat(16)),
        format!("{} x", "k".repeat(16)),
    ] {
        let (status, _) =
            post_input_keyed(&r, &bearer, Some(&key), serde_json::json!({"text":"a"})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "key {key:?}");
    }
    assert!(r.api.calls().is_empty());
}

#[tokio::test]
async fn lead_input_replay_writes_once() {
    let r = rig(false);
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let key = "k".repeat(20);
    let body = serde_json::json!({"text":"ls"});
    assert_eq!(
        post_input_keyed_path(&r, &lead, Some(&key), "/v1/sessions/w1/input", body.clone())
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        post_input_keyed_path(&r, &lead, Some(&key), "/v1/sessions/w1/input", body)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        r.api.calls(),
        [
            format!("lead_input_precheck:{LEAD_LABEL}:w1"),
            format!("send_input_confined:{LEAD_LABEL}:w1:ls"),
            format!("lead_input_precheck:{LEAD_LABEL}:w1"),
        ]
    );
}

#[tokio::test]
async fn ordinary_listener_success_does_not_bypass_lead_session_authorization_on_replay() {
    let mut r = rig(false);
    let bearer = token(&r, "read,write");
    let key = "k".repeat(20);
    let body = serde_json::json!({"text":"ls"});
    assert_eq!(
        post_input_keyed(&r, &bearer, Some(&key), body.clone())
            .await
            .0,
        StatusCode::OK
    );
    r.state.lead_listener = true;
    r.api
        .reject_confined_input
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        post_input_keyed_path(&r, &bearer, Some(&key), "/v1/sessions/s1/input", body)
            .await
            .0,
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(r.api.calls(), ["send_input", "lead_input_precheck:test:s1"]);
}

#[tokio::test]
async fn cors_preflight_allows_idempotency_key() {
    let mut r = rig(false);
    r.state.cors_origins = vec!["https://client.example".into()];
    let request = Request::builder()
        .method("OPTIONS")
        .uri("/v1/sessions/s1/input")
        .header("origin", "https://client.example")
        .header("access-control-request-method", "POST")
        .header(
            "access-control-request-headers",
            "authorization,content-type,idempotency-key",
        )
        .body(Body::empty())
        .unwrap();
    let response = router(r.state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let allowed = response
        .headers()
        .get("access-control-allow-headers")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        allowed.to_ascii_lowercase().contains("idempotency-key"),
        "{allowed}"
    );
}

/// An API impl that does not record who opened a session types nothing for
/// the Lead.
#[tokio::test]
async fn the_default_confined_input_fails_closed() {
    let api = PluginsStatusApi {
        reply: super::PluginsStatusReply::default(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    };
    let caller = super::LeadCaller {
        pairing_id: "p".into(),
        label: LEAD_LABEL.into(),
    };
    let err = api
        .send_input_confined("w1", b"hi".to_vec(), caller)
        .await
        .unwrap_err();
    assert!(matches!(err, super::ControlError::FailedPrecondition(_)));
    assert!(
        err.to_string()
            .contains(thegn_core::lead_confine::REFUSAL_PREFIX)
    );
}

#[tokio::test]
async fn default_session_facts_fails_closed() {
    let api = PluginsStatusApi {
        reply: super::PluginsStatusReply::default(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    };
    let err = api.session_facts("s1").await.unwrap_err();
    assert!(matches!(
        &err,
        super::ControlError::FailedPrecondition(message)
            if message == "session facts unavailable"
    ));
}

/// `dispatches.put` from the Lead may record a row but never bind a session.
#[tokio::test]
async fn lead_dispatch_put_may_not_bind_a_session() {
    let r = rig(false);
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let row = serde_json::json!({
        "issue_id": "THE-1",
        "worktree_path": "/w/feature",
        "agent_name": "coder",
        "session_id": "s9",
    });
    let (status, _) = post_json(&r, "/v1/dispatches", &lead, row).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(r.api.calls().is_empty());
    let unbound = serde_json::json!({
        "issue_id": "THE-1",
        "worktree_path": "/w/feature",
        "agent_name": "coder",
    });
    let (status, _) = post_json(&r, "/v1/dispatches", &lead, unbound).await;
    assert_ne!(status, StatusCode::FORBIDDEN);
    assert_eq!(r.api.calls(), ["dispatch_put:THE-1:/w/feature:coder:None"]);
}

/// An API impl that cannot prove a Lead worker's sandbox launches nothing.
#[tokio::test]
async fn the_default_confined_open_fails_closed() {
    let api = PluginsStatusApi {
        reply: super::PluginsStatusReply::default(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    };
    let caller = super::LeadCaller {
        pairing_id: "p".into(),
        label: LEAD_LABEL.into(),
    };
    let err = api
        .open_confined(OpenSpec::default(), caller)
        .await
        .unwrap_err();
    assert!(matches!(err, super::ControlError::FailedPrecondition(_)));
    assert!(
        err.to_string()
            .contains(thegn_core::lead_confine::REFUSAL_PREFIX)
    );
}

/// The capability id an audit record carries for `verb`.
fn audit_capability(verb: thegn_core::control::Verb) -> &'static str {
    thegn_core::capability::for_verb(verb)
        .map(|c| c.id.as_str())
        .expect("audited verb has a capability")
}

/// The `resource` of the first `outcome` record for `verb`, if any.
fn audit_resource(
    recs: &[std::collections::BTreeMap<String, String>],
    verb: thegn_core::control::Verb,
    outcome: &str,
) -> Option<String> {
    let capability = audit_capability(verb);
    recs.iter()
        .find(|m| {
            m.get("capability").map(String::as_str) == Some(capability)
                && m.get("outcome").map(String::as_str) == Some(outcome)
        })
        .and_then(|m| m.get("resource").cloned())
}

fn audit_resources(
    recs: &[std::collections::BTreeMap<String, String>],
    verb: thegn_core::control::Verb,
    outcome: &str,
) -> Vec<String> {
    let capability = audit_capability(verb);
    recs.iter()
        .filter(|m| {
            m.get("capability").map(String::as_str) == Some(capability)
                && m.get("outcome").map(String::as_str) == Some(outcome)
        })
        .filter_map(|m| m.get("resource").cloned())
        .collect()
}

#[test]
fn agent_hook_source_extracts_worktree_for_audit_attribution() {
    assert_eq!(
        super::agent_hook_worktree("agent-hook:claude@/work/tree"),
        Some("/work/tree")
    );
    assert_eq!(super::agent_hook_worktree("agent-hook:claude"), None);
    assert_eq!(super::agent_hook_worktree("api"), None);
}

/// Regression (THE-3416): RFC 9110 auth schemes are case-insensitive, so the
/// HTTP adapter accepts `bearer`/`BEARER` like `Bearer`.
#[tokio::test]
async fn http_bearer_scheme_is_case_insensitive() {
    let r = rig(false);
    let read = token(&r, "read");
    for scheme in ["Bearer", "bearer", "BEARER"] {
        let request = Request::builder()
            .method("GET")
            .uri("/v1/sessions")
            .header("authorization", format!("{scheme} {read}"))
            .body(Body::empty())
            .unwrap();
        let status = router(r.state.clone())
            .oneshot(request)
            .await
            .unwrap()
            .status();
        assert_eq!(status, StatusCode::OK, "{scheme}");
    }
}

/// Regression (THE-3416): a gRPC client sending `authorization: bearer <t>`
/// authenticates like `Bearer <t>`.
#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn grpc_bearer_scheme_is_case_insensitive() {
    use super::grpc::{GrpcControl, proto};
    use proto::control_server::Control;
    use thegn_core::store::ControlStore;

    let r = rig(false);
    let grpc = GrpcControl {
        api: r.api.clone(),
        store: r.db.clone() as Arc<Mutex<dyn ControlStore + Send>>,
        shutdown: r.state.shutdown.clone(),
        local_admin: false,
        daemon_euid: None,
        lead_listener: false,
        lead_token_ttl_secs: 0,
        server_label: "test thegn".into(),
    };
    let read = token(&r, "read");
    for scheme in ["Bearer", "bearer", "BEARER"] {
        let mut request = tonic::Request::new(proto::ListSessionsRequest::default());
        request
            .metadata_mut()
            .insert("authorization", format!("{scheme} {read}").parse().unwrap());
        grpc.list_sessions(request)
            .await
            .unwrap_or_else(|e| panic!("{scheme}: {e:?}"));
    }
}

/// Regression (THE-3416): gRPC `sessions.record` and `dispatches.set_status`
/// audit records name the acted-on session / dispatch, on success and on a
/// scope rejection.
#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn grpc_record_and_dispatch_status_audits_name_their_target() {
    use super::grpc::{GrpcControl, proto};
    use proto::control_server::Control;
    use thegn_core::control::Verb;
    use thegn_core::store::ControlStore;

    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);

    let r = rig(false);
    let grpc = GrpcControl {
        api: r.api.clone(),
        store: r.db.clone() as Arc<Mutex<dyn ControlStore + Send>>,
        shutdown: r.state.shutdown.clone(),
        local_admin: false,
        daemon_euid: None,
        lead_listener: false,
        lead_token_ttl_secs: 0,
        server_label: "test thegn".into(),
    };
    fn request<T>(token: &str, body: T) -> tonic::Request<T> {
        let mut request = tonic::Request::new(body);
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        request
    }
    let read = token(&r, "read");
    let write = token(&r, "write");
    let record = proto::SessionsRecordRequest {
        session: "s1".into(),
        op: "start".into(),
    };
    grpc.sessions_record(request(&read, record.clone()))
        .await
        .unwrap_err();
    grpc.sessions_record(request(&write, record)).await.unwrap();
    let set_status = proto::DispatchesSetStatusRequest {
        id: 42,
        status: "running".into(),
        lead: None,
    };
    grpc.dispatches_set_status(request(&read, set_status.clone()))
        .await
        .unwrap_err();
    grpc.dispatches_set_status(request(&write, set_status))
        .await
        .unwrap();

    let recs = captured.records();
    for outcome in ["ok", "no_scope"] {
        assert_eq!(
            audit_resource(&recs, Verb::RecordSession, outcome).as_deref(),
            Some("s1"),
            "{outcome}: {recs:?}"
        );
        assert_eq!(
            audit_resource(&recs, Verb::DispatchesSetStatus, outcome).as_deref(),
            Some("42"),
            "{outcome}: {recs:?}"
        );
    }
}

/// Regression (THE-3416): HTTP mutating handlers whose target is in the body
/// or path audit that resource instead of an empty one.
#[tokio::test]
async fn http_mutating_handlers_audit_their_target_resource() {
    use thegn_core::control::Verb;

    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);

    let r = rig(false);
    let admin = token(&r, "admin");
    let cases = [
        (
            Verb::WorktreeCreate,
            "/v1/worktrees",
            r#"{"repo":"/repo-a","branch":"feature-a"}"#,
            "/repo-a",
        ),
        (
            Verb::FolderAssign,
            "/v1/worktrees/folder",
            r#"{"worktree":"/w-folder","folder":"Agents"}"#,
            "/w-folder",
        ),
        (
            Verb::ZoneAssign,
            "/v1/zones/assign",
            r#"{"repo":"/repo-z","zone":"z"}"#,
            "/repo-z",
        ),
        (
            Verb::ToolsRun,
            "/v1/tools/run",
            r#"{"name":"t","worktree":"/w-tool"}"#,
            "/w-tool",
        ),
        (
            Verb::NotifyPush,
            "/v1/notify",
            r#"{"title":"hook","body":"","source":"agent-hook:claude@/w-hook"}"#,
            "/w-hook",
        ),
        (
            Verb::NotifyPush,
            "/v1/notify",
            r#"{"title":"cli","body":"","source":"pipeline","worktree":"/w-cli"}"#,
            "/w-cli",
        ),
        (
            Verb::NotifyPush,
            "/v1/notify",
            r#"{"title":"ordinary","body":""}"#,
            "",
        ),
        (
            Verb::RecordSession,
            "/v1/sessions/s9/record",
            r#"{"op":"start"}"#,
            "s9",
        ),
        (
            Verb::DispatchesSetStatus,
            "/v1/dispatches/7/status",
            r#"{"status":"running"}"#,
            "7",
        ),
    ];
    for (_, path, body, _) in cases {
        let request = Request::builder()
            .method("POST")
            .uri(path)
            .header("authorization", format!("Bearer {admin}"))
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        // The outcome of the API call is irrelevant; the audit record is
        // emitted at authorization time.
        router(r.state.clone()).oneshot(request).await.unwrap();
    }
    let recs = captured.records();
    for (verb, path, _, resource) in cases {
        // Both notify cases share one capability; checked in order below.
        if verb == Verb::NotifyPush {
            continue;
        }
        assert_eq!(
            audit_resource(&recs, verb, "ok").as_deref(),
            Some(resource),
            "{path}: {recs:?}"
        );
    }
    assert_eq!(
        audit_resources(&recs, Verb::NotifyPush, "ok"),
        vec!["/w-hook".to_string(), "/w-cli".to_string(), "".to_string()],
        "agent-hook, explicit-worktree, and ordinary notifications: {recs:?}"
    );
}

/// Branch-only worktree creation deliberately leaves the audit resource empty
/// when `repo` is omitted; the daemon still resolves its current repository.
#[tokio::test]
async fn http_branch_only_worktree_create_keeps_empty_audit_resource() {
    use thegn_core::control::Verb;

    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    let admin = token(&r, "admin");
    let request = Request::builder()
        .method("POST")
        .uri("/v1/worktrees")
        .header("authorization", format!("Bearer {admin}"))
        .header("content-type", "application/json")
        .body(Body::from(r#"{"branch":"feature-default-repo"}"#))
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        r.api.calls(),
        ["worktree_create:None:None:Some(\"feature-default-repo\")"]
    );
    assert_eq!(
        audit_resource(&captured.records(), Verb::WorktreeCreate, "ok").as_deref(),
        Some("")
    );
}

/// Rejected requests preserve a bounded audit resource even when the parsed
/// request target is much larger than normal.
#[tokio::test]
async fn http_unauthorized_oversized_target_is_bounded_in_audit() {
    use thegn_core::control::Verb;

    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    let huge_target = "x".repeat(300_000);
    let body = serde_json::json!({ "worktree": huge_target, "folder": "Agents" }).to_string();
    let request = Request::builder()
        .method("POST")
        .uri("/v1/worktrees/folder")
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let resource = audit_resource(&captured.records(), Verb::FolderAssign, "unauthorized")
        .expect("unauthorized audit resource");
    assert_eq!(resource.len(), super::http::MAX_AUDIT_RESOURCE_BYTES);
}

/// Lists one live and one exited session; records every spec `open` gets.
#[derive(Default)]
struct SplitApi {
    opened: Mutex<Vec<OpenSpec>>,
    list_calls: std::sync::atomic::AtomicUsize,
}

impl ControlApi for SplitApi {
    fn list_sessions(&self) -> BoxFuture<'_, ControlResult<Vec<SessionInfo>>> {
        self.list_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Box::pin(async {
            Ok(vec![
                SessionInfo {
                    id: "live".into(),
                    worktree: Some("/w".into()),
                    cwd: Some("/w/sub".into()),
                    rows: 40,
                    cols: 120,
                    ..Default::default()
                },
                SessionInfo {
                    id: "dead".into(),
                    worktree: Some("/w".into()),
                    rows: 40,
                    cols: 120,
                    exited_at_ms: Some(1),
                    ..Default::default()
                },
            ])
        })
    }
    fn open(&self, spec: OpenSpec) -> BoxFuture<'_, ControlResult<SessionInfo>> {
        self.opened.lock().unwrap().push(spec);
        Box::pin(async {
            Ok(SessionInfo {
                id: "child".into(),
                ..Default::default()
            })
        })
    }
    fn attach<'a>(
        &'a self,
        _client_id: &'a str,
        _session: &'a str,
        _kind: AttachKind,
        _rows: u16,
        _cols: u16,
        _history: bool,
    ) -> BoxFuture<'a, ControlResult<AttachReply>> {
        panic!("unexpected attach")
    }
    fn detach<'a>(
        &'a self,
        _client_id: &'a str,
        _session: &'a str,
    ) -> BoxFuture<'a, ControlResult<()>> {
        panic!("unexpected detach")
    }
    fn detach_attachment<'a>(
        &'a self,
        _client_id: &'a str,
        _session: &'a str,
        _attachment_id: u64,
    ) -> BoxFuture<'a, ControlResult<()>> {
        panic!("unexpected detach_attachment")
    }
    fn send_input<'a>(
        &'a self,
        _session: &'a str,
        _bytes: Vec<u8>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        panic!("unexpected send_input")
    }
    fn resize<'a>(
        &'a self,
        _session: &'a str,
        _rows: u16,
        _cols: u16,
    ) -> BoxFuture<'a, ControlResult<()>> {
        panic!("unexpected resize")
    }
    fn snapshot<'a>(&'a self, _session: &'a str) -> BoxFuture<'a, ControlResult<EventFrame>> {
        panic!("unexpected snapshot")
    }
    fn kill<'a>(&'a self, _session: &'a str) -> BoxFuture<'a, ControlResult<()>> {
        panic!("unexpected kill")
    }
    fn open_worktree<'a>(
        &'a self,
        _repo: &'a str,
        _branch: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        panic!("unexpected open_worktree")
    }
    fn merge_add<'a>(&'a self, _worktree: &'a str) -> BoxFuture<'a, ControlResult<String>> {
        panic!("unexpected merge_add")
    }
    fn merge_clear<'a>(&'a self, _worktree: &'a str) -> BoxFuture<'a, ControlResult<usize>> {
        panic!("unexpected merge_clear")
    }
    fn merge_list<'a>(
        &'a self,
        _worktree: &'a str,
    ) -> BoxFuture<'a, ControlResult<Vec<thegn_core::db::MergeQueueRow>>> {
        panic!("unexpected merge_list")
    }
    fn git_status<'a>(
        &'a self,
        _worktree: &'a str,
    ) -> BoxFuture<'a, ControlResult<Vec<GitFileStatus>>> {
        panic!("unexpected git_status")
    }
    fn git_stage<'a>(
        &'a self,
        _worktree: &'a str,
        _paths: &'a [String],
    ) -> BoxFuture<'a, ControlResult<()>> {
        panic!("unexpected git_stage")
    }
    fn git_commit<'a>(
        &'a self,
        _worktree: &'a str,
        _message: &'a str,
    ) -> BoxFuture<'a, ControlResult<String>> {
        panic!("unexpected git_commit")
    }
    fn pr_status(&self) -> BoxFuture<'_, ControlResult<Vec<super::PrStatusRow>>> {
        panic!("unexpected pr_status")
    }
    fn notify_push(&self, _note: super::PushedNote) -> BoxFuture<'_, ControlResult<i64>> {
        panic!("unexpected notify_push")
    }
    fn lease_status(&self) -> BoxFuture<'_, ControlResult<Vec<LeaseRow>>> {
        panic!("unexpected lease_status")
    }
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Arc<EventFrame>> {
        panic!("unexpected subscribe")
    }
    fn shutdown(&self) -> BoxFuture<'_, ()> {
        panic!("unexpected shutdown")
    }
}

/// The default `ControlApi::split` (the path the gRPC adapter takes with no
/// target lookup of its own) refuses a missing or exited target without
/// opening anything, and the sibling inherits the live target's worktree,
/// cwd and geometry instead of opening a worktree-less 1x1 pane.
#[tokio::test]
async fn default_split_requires_a_live_target_and_inherits_its_context() {
    let api = SplitApi::default();
    let bare = OpenSpec {
        argv: vec!["sh".into()],
        ..Default::default()
    };
    for target in ["ghost", "dead"] {
        match api
            .split(target, super::SplitDir::Right, bare.clone())
            .await
        {
            Err(super::ControlError::NotFound(what)) => assert!(what.contains(target), "{what}"),
            other => panic!("split of {target} gave {:?}", other.map(|info| info.id)),
        }
    }
    assert!(api.opened.lock().unwrap().is_empty());

    let child = api
        .split("live", super::SplitDir::Down, bare.clone())
        .await
        .unwrap();
    assert_eq!(child.id, "child");
    let explicit = OpenSpec {
        cwd: Some("/elsewhere".into()),
        rows: 10,
        cols: 20,
        ..bare.clone()
    };
    api.split("live", super::SplitDir::Right, explicit)
        .await
        .unwrap();
    let opened = api.opened.lock().unwrap().clone();
    assert_eq!(
        opened,
        vec![
            OpenSpec {
                cwd: Some("/w/sub".into()),
                worktree: Some("/w".into()),
                rows: 40,
                cols: 120,
                ..bare.clone()
            },
            OpenSpec {
                cwd: Some("/elsewhere".into()),
                worktree: Some("/w".into()),
                rows: 10,
                cols: 20,
                ..bare
            },
        ]
    );
}

/// HTTP leaves unset split fields to the shared method, so the target roster
/// is resolved once and that snapshot supplies the inherited open context.
#[tokio::test]
async fn http_split_resolves_target_once_and_inherits_its_context() {
    let api = Arc::new(SplitApi::default());
    let db = Arc::new(Mutex::new(Db::open_memory().unwrap()));
    let state = ControlState {
        api: api.clone(),
        store: db.clone(),
        shutdown: tokio_util::sync::CancellationToken::new(),
        local_admin: false,
        daemon_euid: None,
        require_approval: false,
        server_label: "test thegn".into(),
        cors_origins: Vec::new(),
        event_streams: Default::default(),
        lead_listener: false,
        lead_token_ttl_secs: 0,
        device_token_idle_secs: 0,
        device_token_max_secs: 0,
        input_idempotency: Default::default(),
    };
    let bearer = auth::mint(
        TokenKind::Control,
        ScopeSet::parse("read,write"),
        "test",
        None,
        None,
        1_000,
    );
    {
        use thegn_core::store::ControlStore;
        db.lock().unwrap().put_pairing(&bearer.row).unwrap();
    }
    let request = Request::builder()
        .method("POST")
        .uri("/v1/sessions/live/split")
        .header("authorization", format!("Bearer {}", bearer.token))
        .header("content-type", "application/json")
        .body(Body::from(r#"{"dir":"right","argv":["sh"]}"#))
        .unwrap();
    let response = router(state).oneshot(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(api.list_calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert_eq!(
        *api.opened.lock().unwrap(),
        vec![OpenSpec {
            argv: vec!["sh".into()],
            cwd: Some("/w/sub".into()),
            worktree: Some("/w".into()),
            rows: 40,
            cols: 120,
            ..Default::default()
        }]
    );
}

fn pair_request(code: &str, label: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/v1/pair")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({ "code": code, "label": label }).to_string(),
        ))
        .unwrap()
}

/// HUNT-svc-10: a pairing redeemer chose its own token label, so a `read`
/// code holder could call itself `lead` and be treated as the Lead (e.g. to
/// read `[lead] mcp_profile` secrets via `mcp_proxy.profile_env`). Reserved
/// labels are refused before the code is consumed, so the code still works.
#[tokio::test]
async fn pair_refuses_host_reserved_labels_without_burning_the_code() {
    let r = rig(false);
    let code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("read"),
        "",
        None,
        None,
        1_000,
    );
    {
        use thegn_core::store::ControlStore;
        r.db.lock().unwrap().put_pairing(&code.row).unwrap();
    }
    let long = "x".repeat(129);
    for label in [
        "lead",
        "lead:g/0",
        "route-to-host:{\"worktree\":\"/w\"}",
        "phone\nforged audit line",
        long.as_str(),
    ] {
        let res = router(r.state.clone())
            .oneshot(pair_request(&code.token, label))
            .await
            .unwrap();
        assert_eq!(
            error_code(res).await,
            (StatusCode::BAD_REQUEST, super::ControlErrorCode::BadRequest),
            "label {label:?} must be refused"
        );
    }
    {
        use thegn_core::store::ControlStore;
        let rows = r.db.lock().unwrap().pairings().unwrap();
        assert!(
            rows.iter()
                .all(|row| !thegn_core::lead_confine::is_lead_label(&row.label)),
            "no Lead-labelled row was minted"
        );
    }
    // The refused attempts burned nothing: an ordinary label still redeems.
    let res = router(r.state.clone())
        .oneshot(pair_request(&code.token, "phone"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

/// HUNT-svc-10: the auth scheme is case-insensitive (RFC 9110 §11.1); a
/// client sending `bearer <token>` was refused as unauthenticated.
#[tokio::test]
async fn bearer_scheme_is_case_insensitive() {
    let r = rig(false);
    let read = token(&r, "read");
    for scheme in ["Bearer", "bearer", "BEARER"] {
        let req = Request::builder()
            .method("GET")
            .uri("/v1/sessions")
            .header("authorization", format!("{scheme} {read}"))
            .body(Body::empty())
            .unwrap();
        let res = router(r.state.clone()).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "scheme {scheme}");
    }
    let req = Request::builder()
        .method("GET")
        .uri("/v1/sessions")
        .header("authorization", format!("Basic {read}"))
        .body(Body::empty())
        .unwrap();
    let res = router(r.state.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

/// HUNT-svc-10: the audit record of a mutating call names its target
/// resource (control-plane spec, "Mutating control calls emit audit
/// records"). `sessions.record` and the dispatch status/report/note verbs
/// carry the target in the path but emitted an empty `resource`.
#[tokio::test]
async fn path_targeted_mutations_name_their_resource_in_the_audit_record() {
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    let admin = token(&r, "admin");
    let cases = [
        (
            "/v1/sessions/s7/record",
            r#"{"op":"status"}"#,
            "sessions.record",
            "s7",
        ),
        (
            "/v1/dispatches/42/status",
            r#"{"status":"running"}"#,
            "dispatches.set_status",
            "42",
        ),
        (
            "/v1/dispatches/43/report",
            r#"{"text":"t","token":"k"}"#,
            "dispatches.report",
            "43",
        ),
        (
            "/v1/dispatches/44/note",
            r#"{"text":"t","token":"k"}"#,
            "dispatches.note",
            "44",
        ),
    ];
    for (path, body, _, _) in cases {
        let req = Request::builder()
            .method("POST")
            .uri(path)
            .header("authorization", format!("Bearer {admin}"))
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        router(r.state.clone()).oneshot(req).await.unwrap();
    }
    let recs = captured.records();
    for (_, _, capability, target) in cases {
        let rec = recs
            .iter()
            .find(|m| {
                m.get("capability").map(String::as_str) == Some(capability)
                    && m.get("outcome").map(String::as_str) == Some("ok")
            })
            .unwrap_or_else(|| panic!("{capability} audit record: {recs:?}"));
        assert_eq!(
            rec.get("resource").map(String::as_str),
            Some(target),
            "{capability}"
        );
    }
}

#[cfg(feature = "control-grpc")]
fn grpc_rig(r: &Rig) -> super::grpc::GrpcControl {
    use thegn_core::store::ControlStore;
    super::grpc::GrpcControl {
        api: r.api.clone(),
        store: r.db.clone() as Arc<Mutex<dyn ControlStore + Send>>,
        shutdown: r.state.shutdown.clone(),
        local_admin: false,
        daemon_euid: None,
        lead_listener: false,
        lead_token_ttl_secs: 0,
        server_label: "test thegn".into(),
    }
}

#[cfg(feature = "control-grpc")]
fn grpc_request<T>(r: &Rig, scope: &str, message: T) -> tonic::Request<T> {
    let bearer = token(r, scope);
    let mut request = tonic::Request::new(message);
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {bearer}").parse().unwrap());
    request
}

/// Wait (bounded) until `cond` holds; the gRPC stream producers run on
/// spawned tasks.
#[cfg(feature = "control-grpc")]
async fn eventually(mut cond: impl FnMut() -> bool) -> bool {
    for _ in 0..200 {
        if cond() {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    cond()
}

/// A gRPC attach must unregister the expected client and session when an idle
/// response is dropped; no frame arrival should be needed to notice hangup.
#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn grpc_attach_detaches_its_client_when_the_stream_ends() {
    use super::grpc::proto;
    use futures_util::StreamExt as _;
    use proto::control_server::Control;

    let r = rig(false);
    let grpc = grpc_rig(&r);
    let reply = grpc
        .attach(grpc_request(
            &r,
            "write",
            proto::AttachRequest {
                client_id: "c1".into(),
                session: "s1".into(),
                observer: false,
                rows: 24,
                cols: 80,
            },
        ))
        .await
        .unwrap();
    // Keep the frame sender alive so only dropping the response detects hangup.
    let mut stream = reply.into_inner();
    assert!(stream.next().await.is_some(), "the snapshot frame");
    drop(stream);
    assert!(
        eventually(|| r
            .api
            .calls()
            .iter()
            .any(|c| c == "detach_attachment:c1:s1:1")
            && r.api.calls().iter().any(|c| c == "release_layout:c1:s1"))
        .await,
        "idle attach stream did not detach and release layout admission: {:?}",
        r.api.calls()
    );
    let calls = r.api.calls();
    let admitted = calls
        .iter()
        .position(|c| c == "admit_layout:c1:s1")
        .unwrap();
    let attached = calls.iter().position(|c| c == "attach").unwrap();
    let detached = calls
        .iter()
        .position(|c| c == "detach_attachment:c1:s1:1")
        .unwrap();
    let released = calls
        .iter()
        .position(|c| c == "release_layout:c1:s1")
        .unwrap();
    assert!(
        admitted < attached && attached < detached && detached < released,
        "{calls:?}"
    );
}

/// A gRPC request from a live Lead token refreshes its sliding expiry.
#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn grpc_lead_token_use_slides_expiry() {
    use super::grpc::proto;
    use proto::control_server::Control;
    use thegn_core::control::{ScopeSet, TokenKind};
    use thegn_core::store::ControlStore;

    let r = rig(false);
    let now = super::http::now_ms();
    let minted = auth::mint(
        TokenKind::Control,
        ScopeSet::parse("read"),
        LEAD_LABEL,
        None,
        Some(now + 20_000),
        now,
    );
    let pairing_id = minted.row.pairing_id.clone();
    r.db.lock().unwrap().put_pairing(&minted.row).unwrap();
    let mut grpc = grpc_rig(&r);
    grpc.lead_token_ttl_secs = 3_600;
    let mut request = tonic::Request::new(proto::ListSessionsRequest::default());
    request.metadata_mut().insert(
        "authorization",
        format!("Bearer {}", minted.token).parse().unwrap(),
    );
    grpc.list_sessions(request).await.unwrap();

    let row =
        r.db.lock()
            .unwrap()
            .pairing_for_auth(&pairing_id, super::http::now_ms())
            .unwrap()
            .unwrap();
    assert!(row.expires_at.unwrap() > now + 20_000);
}

/// A Lead listener confines ordinary bearer tokens on gRPC too.
#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn grpc_lead_listener_confines_non_lead_tokens() {
    use super::grpc::proto;
    use proto::control_server::Control;

    let r = rig(false);
    let mut grpc = grpc_rig(&r);
    grpc.lead_listener = true;
    let error = grpc
        .open_session(grpc_request(
            &r,
            "write",
            proto::OpenSessionRequest {
                argv: vec!["/bin/sh".into()],
                ..Default::default()
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::PermissionDenied);
    assert!(r.api.calls().is_empty());
}

/// HTTP reports the poison-specific safe response, not a generic task panic.
#[tokio::test]
async fn http_auth_returns_safe_error_when_store_mutex_is_poisoned() {
    let r = rig(false);
    let bearer = token(&r, "read");
    let db = r.db.clone();
    let poisoner = std::thread::spawn(move || {
        let _guard = db.lock().unwrap();
        panic!("poison control-store mutex for regression test");
    });
    assert!(poisoner.join().is_err());

    let request = Request::builder()
        .method("GET")
        .uri("/v1/sessions")
        .header("authorization", format!("Bearer {bearer}"))
        .body(Body::empty())
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let request_id = body_json["request_id"].as_str().expect("request id");
    assert!(super::http::valid_internal_request_id(request_id));
    let logged = super::http::internal_error_log_line(
        request_id,
        &anyhow::anyhow!("control store mutex was poisoned during authentication"),
    );
    assert!(logged.contains(&format!("request_id={request_id}")));
    assert!(logged.contains("control store mutex was poisoned during authentication"));
    assert!(
        String::from_utf8_lossy(&body).contains("control store is unavailable"),
        "poison response was not the safe internal error: {body:?}"
    );
}

/// gRPC reports a poisoned control-store mutex as an internal status.
#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn grpc_auth_returns_internal_error_when_store_mutex_is_poisoned() {
    use super::grpc::proto;
    use proto::control_server::Control;

    let r = rig(false);
    let request = grpc_request(&r, "read", proto::ListSessionsRequest::default());
    let db = r.db.clone();
    let poisoner = std::thread::spawn(move || {
        let _guard = db.lock().unwrap();
        panic!("poison control-store mutex for regression test");
    });
    assert!(poisoner.join().is_err());

    let grpc = grpc_rig(&r);
    let error = grpc.list_sessions(request).await.unwrap_err();
    assert_eq!(error.code(), tonic::Code::Internal);
    let request_id = error
        .message()
        .split("[request id: ")
        .nth(1)
        .expect("correlated gRPC error")
        .trim_end_matches(']');
    assert!(super::http::valid_internal_request_id(request_id));
    let logged = super::http::internal_error_log_line(
        request_id,
        &anyhow::anyhow!("control store mutex was poisoned during authentication"),
    );
    assert!(logged.contains(&format!("request_id={request_id}")));
    assert!(logged.contains("control store mutex was poisoned during authentication"));
}

/// A held store mutex does not block a current-thread gRPC executor.
#[cfg(feature = "control-grpc")]
#[tokio::test(flavor = "current_thread")]
async fn grpc_authenticated_route_waits_for_store_without_blocking_executor() {
    use super::grpc::proto;
    use proto::control_server::Control;

    let r = rig(false);
    let bearer = token(&r, "read");
    let mut request = tonic::Request::new(proto::ListSessionsRequest::default());
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {bearer}").parse().unwrap());
    let db = Arc::clone(&r.db);
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _guard = db.lock().unwrap();
        held_tx.send(()).unwrap();
        release_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .is_ok()
    });
    held_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();

    let release = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        release_tx.send(()).unwrap();
    });
    let response = grpc_rig(&r).list_sessions(request).await.unwrap();
    assert_eq!(response.into_inner().sessions.len(), 0);
    release.await.unwrap();
    assert!(
        holder.join().unwrap(),
        "current-thread executor could not release the deliberately held store"
    );
}

/// Replacing a client's old frame sender wakes its producer, but cleanup must
/// preserve the replacement subscription that reused the client ID.
#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn grpc_old_attach_cleanup_preserves_replacement_subscription() {
    use super::grpc::proto;
    use futures_util::StreamExt as _;
    use proto::control_server::Control;

    let r = rig(false);
    let grpc = grpc_rig(&r);
    let bearer = token(&r, "write");
    let request = || {
        let mut request = tonic::Request::new(proto::AttachRequest {
            client_id: "c1".into(),
            session: "s1".into(),
            ..Default::default()
        });
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {bearer}").parse().unwrap());
        request
    };
    let mut old = grpc.attach(request()).await.unwrap().into_inner();
    assert!(old.next().await.is_some(), "old snapshot");
    let mut replacement = grpc.attach(request()).await.unwrap().into_inner();
    assert!(replacement.next().await.is_some(), "replacement snapshot");
    assert!(
        eventually(|| r
            .api
            .calls()
            .iter()
            .any(|c| c == "detach_attachment:c1:s1:1")
            && r.api.calls().iter().any(|c| c == "release_layout:c1:s1")
            && *r.api.active_layout_admissions.lock().unwrap() == 1)
        .await
    );
    assert_eq!(
        *r.api.active_layout_admissions.lock().unwrap(),
        1,
        "old stream cleanup must preserve the replacement's layout admission"
    );

    let delta = EventFrame::PaneDelta {
        session: "s1".into(),
        seq: 1,
        bytes: b"live".to_vec(),
    };
    let replacement_sender = r.api.attachment_senders.lock().unwrap()[&2].clone();
    replacement_sender.send(delta).await.unwrap();
    assert!(
        replacement.next().await.is_some(),
        "replacement should receive a delta"
    );
    assert_eq!(
        r.api
            .current_attachments
            .lock()
            .unwrap()
            .get(&("s1".into(), "c1".into())),
        Some(&2)
    );
    drop(replacement);
    assert!(eventually(|| *r.api.active_layout_admissions.lock().unwrap() == 0).await);
}

/// Cancelling attach setup after admission releases that attempt's layout row.
#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn grpc_cancelled_attach_setup_releases_layout_admission() {
    use super::grpc::proto;
    use proto::control_server::Control;

    let r = rig(false);
    r.api
        .hold_attach
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let grpc = Arc::new(grpc_rig(&r));
    let request = grpc_request(
        &r,
        "write",
        proto::AttachRequest {
            client_id: "c1".into(),
            session: "s1".into(),
            ..Default::default()
        },
    );
    let attach = tokio::spawn(async move { grpc.attach(request).await });
    r.api.attach_started.notified().await;
    assert_eq!(*r.api.active_layout_admissions.lock().unwrap(), 1);
    attach.abort();
    let _ = attach.await;
    assert!(eventually(|| *r.api.active_layout_admissions.lock().unwrap() == 0).await);
}

/// Dropping a gRPC event stream must release the broadcast receiver right
/// away, not only after the next published event.
#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn grpc_events_release_the_subscription_when_the_client_hangs_up() {
    use super::grpc::proto;
    use futures_util::StreamExt as _;
    use proto::control_server::Control;

    let r = rig(false);
    let grpc = grpc_rig(&r);
    let mut stream = grpc
        .events(grpc_request(&r, "read", proto::EventsRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert!(stream.next().await.is_some(), "hello frame");
    assert_eq!(r.api.event_receivers(), 1);
    drop(stream);
    assert!(
        eventually(|| r.api.event_receivers() == 0).await,
        "an idle feed kept its subscription after the client hung up"
    );
}

/// `SplitRequest` documents "empty cwd / 0 rows,cols = inherit the target's";
/// the new pane must also land in the target's worktree, and a split of an
/// unknown or finished session is NOT_FOUND, as on HTTP.
#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn grpc_split_inherits_the_live_targets_worktree_and_geometry() {
    use super::grpc::proto;
    use proto::control_server::Control;

    let r = rig(false);
    *r.api.sessions.lock().unwrap() = vec![
        SessionInfo {
            id: "s1".into(),
            worktree: Some("/w".into()),
            cwd: Some("/w/sub".into()),
            rows: 40,
            cols: 120,
            ..Default::default()
        },
        SessionInfo {
            id: "dead".into(),
            exited_at_ms: Some(1),
            ..Default::default()
        },
    ];
    let grpc = grpc_rig(&r);
    let split = |session: &str, dir: &str| proto::SplitRequest {
        session: session.into(),
        dir: dir.into(),
        argv: vec!["sh".into()],
        ..Default::default()
    };
    grpc.split(grpc_request(&r, "write", split("s1", "")))
        .await
        .unwrap();
    let spec = r.api.split_specs.lock().unwrap()[0].clone();
    assert_eq!(spec.worktree.as_deref(), Some("/w"));
    // THE-3691: an empty cwd is passed through; the daemon resolves the
    // target's live cwd itself, so the edge no longer copies a stale one.
    assert_eq!(spec.cwd, None);
    assert_eq!((spec.rows, spec.cols), (40, 120));

    for missing in ["nope", "dead"] {
        let error = grpc
            .split(grpc_request(&r, "write", split(missing, "down")))
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::NotFound, "{missing}");
    }
    let error = grpc
        .split(grpc_request(&r, "write", split("s1", "left")))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert_eq!(r.api.split_specs.lock().unwrap().len(), 1);
}

/// An unknown `condition_kind` (a typo such as `idel`) is refused instead of
/// silently waiting for the PTY to exit.
#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn grpc_wait_rejects_an_unknown_condition_kind() {
    use super::grpc::proto;
    use proto::control_server::Control;

    let r = rig(false);
    let grpc = grpc_rig(&r);
    let default = grpc
        .wait(grpc_request(
            &r,
            "read",
            proto::WaitRequest {
                session: "s1".into(),
                ..Default::default()
            },
        ))
        .await
        .unwrap();
    assert_eq!(default.into_inner().condition, "exited");
    let error = grpc
        .wait(grpc_request(
            &r,
            "read",
            proto::WaitRequest {
                session: "s1".into(),
                condition_kind: "idel".into(),
                ..Default::default()
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert_eq!(
        r.api
            .calls()
            .iter()
            .filter(|c| c.starts_with("wait:"))
            .count(),
        1,
        "only the empty default should reach ControlApi::wait: {:?}",
        r.api.calls()
    );
}

// --- THE-3213: observer attach is read-only and read-scoped -----------------
//
// Iroh carries no attach code of its own: `control::iroh::serve` serves the
// same `http::router`, so these WebSocket tests cover it too.

type AttachStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The same server as `event_server`, returning its `ws://host:port` base.
async fn observer_attach_base(r: &Rig) -> (String, tokio::task::JoinHandle<()>) {
    let (url, server) = event_server(r).await;
    let base = url
        .strip_suffix("/v1/events")
        .expect("event url")
        .to_owned();
    (base, server)
}

async fn try_connect(
    url: &str,
    token: &str,
) -> Result<AttachStream, tokio_tungstenite::tungstenite::Error> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    tokio_tungstenite::connect_async(request)
        .await
        .map(|(stream, _)| stream)
}

async fn next_msg(stream: &mut AttachStream) -> tokio_tungstenite::tungstenite::Message {
    use futures_util::StreamExt as _;
    tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
        .await
        .expect("attach frame deadline")
        .expect("attach stream open")
        .expect("attach frame")
}

/// Read the hello and the warm-attach snapshot every attach starts with.
async fn expect_hello_and_snapshot(stream: &mut AttachStream) {
    use tokio_tungstenite::tungstenite::Message;
    assert!(
        matches!(next_msg(stream).await, Message::Binary(_)),
        "hello"
    );
    let Message::Binary(bytes) = next_msg(stream).await else {
        panic!("snapshot must be a binary frame");
    };
    let frame = thegn_core::control_wire::EventDecoder::decode_message(&bytes).unwrap();
    assert!(
        matches!(frame, EventFrame::PaneSnapshot { .. }),
        "{frame:?}"
    );
}

/// Send a Ping and collect every Text frame that arrives before its Pong, so
/// a test sees exactly what the pump answered to the frames sent before it
/// and proves the stream is still open.
async fn texts_until_pong(stream: &mut AttachStream) -> Vec<String> {
    use futures_util::SinkExt as _;
    use tokio_tungstenite::tungstenite::Message;
    stream
        .send(Message::Ping(b"p".to_vec().into()))
        .await
        .unwrap();
    let mut texts = Vec::new();
    loop {
        match next_msg(stream).await {
            Message::Text(t) => texts.push(t.to_string()),
            Message::Pong(_) => return texts,
            other => panic!("unexpected frame before pong: {other:?}"),
        }
    }
}

#[tokio::test]
async fn observer_attach_with_read_token_receives_snapshot() {
    let r = rig(false);
    let read = token(&r, "read");
    let (base, server) = observer_attach_base(&r).await;
    let mut stream = try_connect(
        &format!("{base}/v1/sessions/s1/attach?client_id=c1&observer=true"),
        &read,
    )
    .await
    .expect("a read token may attach as an observer");
    expect_hello_and_snapshot(&mut stream).await;
    assert!(
        r.api.calls().iter().any(|c| c == "attach"),
        "{:?}",
        r.api.calls()
    );
    assert!(
        !r.api.calls().iter().any(|c| c.starts_with("admit_layout:")),
        "observer attach must bypass the write-only layout guard: {:?}",
        r.api.calls()
    );
    server.abort();
}

#[tokio::test]
async fn observer_attach_refuses_input_paste_and_resize() {
    use futures_util::SinkExt as _;
    use tokio_tungstenite::tungstenite::Message;
    let captured = audit_capture::Captured::default();
    let _guard = tracing::subscriber::set_default(audit_capture::AuditSubscriber(captured.clone()));

    let r = rig(false);
    // A write token, so the refusal under test is the pump's, not auth's.
    let write = token(&r, "write");
    let (base, server) = observer_attach_base(&r).await;
    let mut stream = try_connect(
        &format!("{base}/v1/sessions/s1/attach?client_id=c1&observer=true"),
        &write,
    )
    .await
    .unwrap();
    expect_hello_and_snapshot(&mut stream).await;

    for msg in [
        Message::Text(r#"{"type":"paste","text":"x"}"#.into()),
        Message::Text(r#"{"type":"input","b64":"aGk="}"#.into()),
        Message::Binary(b"hi".to_vec().into()),
        Message::Text(r#"{"type":"resize","rows":50,"cols":200}"#.into()),
    ] {
        stream.send(msg).await.unwrap();
    }
    let texts = texts_until_pong(&mut stream).await;
    assert_eq!(
        texts.len(),
        4,
        "input, paste, binary and resize are refused: {texts:?}"
    );
    for text in &texts {
        let body: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(body["code"], "no_scope", "{text}");
    }
    let calls = r.api.calls();
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("send_input") || c == "resize"),
        "observer upstream reached the PTY: {calls:?}"
    );
    let refusals: Vec<_> = captured
        .records()
        .into_iter()
        .filter(|m| m.get("outcome").map(String::as_str) == Some("no_scope"))
        .collect();
    assert_eq!(
        refusals.len(),
        1,
        "only the first refusal is audited: {refusals:?}"
    );
    assert_eq!(
        refusals[0].get("capability").map(String::as_str),
        Some("sessions.input")
    );
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("send_input") || c == "resize"),
        "paste refusal must leave PTY input and geometry unchanged: {calls:?}"
    );
    server.abort();
}

#[tokio::test]
async fn interactive_attach_requires_write_scope() {
    let captured = audit_capture::Captured::default();
    let _guard = tracing::subscriber::set_default(audit_capture::AuditSubscriber(captured.clone()));

    let r = rig(false);
    let read = token(&r, "read");
    let (base, server) = observer_attach_base(&r).await;
    let error = try_connect(&format!("{base}/v1/sessions/s1/attach?client_id=c1"), &read)
        .await
        .expect_err("a read token may not attach interactively");
    let tokio_tungstenite::tungstenite::Error::Http(response) = error else {
        panic!("expected an HTTP refusal, got {error:?}");
    };
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());
    let refusals: Vec<_> = captured
        .records()
        .into_iter()
        .filter(|m| m.get("outcome").map(String::as_str) == Some("no_scope"))
        .collect();
    assert_eq!(refusals.len(), 1, "{refusals:?}");
    assert_eq!(
        refusals[0].get("capability").map(String::as_str),
        Some("sessions.attach")
    );
    server.abort();
}

#[tokio::test]
async fn interactive_attach_forwards_input_and_resize() {
    use futures_util::SinkExt as _;
    use tokio_tungstenite::tungstenite::Message;
    let r = rig(false);
    let write = token(&r, "write");
    let (base, server) = observer_attach_base(&r).await;
    let mut stream = try_connect(
        &format!("{base}/v1/sessions/s1/attach?client_id=c1"),
        &write,
    )
    .await
    .unwrap();
    expect_hello_and_snapshot(&mut stream).await;
    for msg in [
        Message::Text(r#"{"type":"input","b64":"aGk="}"#.into()),
        Message::Binary(b"hi".to_vec().into()),
        Message::Text(r#"{"type":"resize","rows":50,"cols":200}"#.into()),
    ] {
        stream.send(msg).await.unwrap();
    }
    let texts = texts_until_pong(&mut stream).await;
    assert!(
        texts.is_empty(),
        "interactive upstream is not refused: {texts:?}"
    );
    let calls = r.api.calls();
    assert_eq!(
        calls.iter().filter(|c| *c == "send_input").count(),
        2,
        "{calls:?}"
    );
    assert_eq!(
        calls.iter().filter(|c| *c == "resize").count(),
        1,
        "{calls:?}"
    );
    assert!(
        calls.iter().any(|c| c.starts_with("admit_layout:c1:")),
        "interactive attach still uses layout admission: {calls:?}"
    );
    server.abort();
}

#[tokio::test]
async fn same_id_observer_detach_does_not_detach_interactive_subscription() {
    use futures_util::SinkExt as _;
    use tokio_tungstenite::tungstenite::Message;

    let r = rig(false);
    let write = token(&r, "write");
    let (base, server) = observer_attach_base(&r).await;
    let mut interactive = try_connect(
        &format!("{base}/v1/sessions/s1/attach?client_id=same"),
        &write,
    )
    .await
    .unwrap();
    expect_hello_and_snapshot(&mut interactive).await;
    let mut observer = try_connect(
        &format!("{base}/v1/sessions/s1/attach?client_id=same&observer=true"),
        &write,
    )
    .await
    .unwrap();
    expect_hello_and_snapshot(&mut observer).await;
    let ids = r.api.attached_ids.lock().unwrap().clone();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1], "observer gets an isolated subscription id");

    drop(observer);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if !r.api.detached_ids.lock().unwrap().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("observer cleanup completes");
    assert_eq!(*r.api.detached_ids.lock().unwrap(), vec![ids[1].clone()]);
    interactive
        .send(Message::Ping(b"still-open".to_vec().into()))
        .await
        .unwrap();
    assert!(matches!(next_msg(&mut interactive).await, Message::Pong(_)));
    server.abort();
}

#[cfg(feature = "control-grpc")]
#[tokio::test]
async fn grpc_observer_attach_needs_only_read_scope() {
    use super::grpc::{GrpcControl, proto};
    use futures_util::StreamExt as _;
    use proto::control_server::Control;
    use thegn_core::store::ControlStore;

    let r = rig(false);
    let grpc = GrpcControl {
        api: r.api.clone(),
        store: r.db.clone() as Arc<Mutex<dyn ControlStore + Send>>,
        shutdown: r.state.shutdown.clone(),
        local_admin: false,
        daemon_euid: None,
        lead_listener: false,
        lead_token_ttl_secs: 0,
        server_label: "test thegn".into(),
    };
    let req = |scope: &str, observer: bool| {
        let token = token(&r, scope);
        let mut request = tonic::Request::new(proto::AttachRequest {
            client_id: "c1".into(),
            session: "s1".into(),
            observer,
            rows: 24,
            cols: 80,
        });
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        request
    };

    let mut stream = grpc
        .attach(req("read", true))
        .await
        .expect("a read token may attach as an observer")
        .into_inner();
    let first = stream.next().await.expect("snapshot").expect("snapshot ok");
    assert!(
        matches!(first.kind, Some(proto::event::Kind::Snapshot(_))),
        "{first:?}"
    );
    assert_eq!(r.api.calls(), ["attach"]);
    let observer_id = r.api.attached_ids.lock().unwrap()[0].clone();

    drop(stream);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if r.api.detached_ids.lock().unwrap().contains(&observer_id) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("quiet disconnected observer is detached without more PTY output");

    let error = grpc
        .attach(req("read", false))
        .await
        .err()
        .expect("refused");
    assert_eq!(error.code(), tonic::Code::PermissionDenied);
    let attaches = |calls: &[String]| calls.iter().filter(|c| *c == "attach").count();
    let calls = r.api.calls();
    assert_eq!(
        attaches(&calls),
        1,
        "denial must not reach the API: {calls:?}"
    );
    assert!(
        !calls.iter().any(|c| c.starts_with("admit_layout:")),
        "observer and refused attaches take no layout admission: {calls:?}"
    );

    let _interactive = grpc
        .attach(req("write", false))
        .await
        .expect("a write token may attach interactively");
    let calls = r.api.calls();
    assert_eq!(attaches(&calls), 2, "{calls:?}");
    assert!(
        calls.iter().any(|c| c.starts_with("admit_layout:c1:")),
        "interactive gRPC attach still uses layout admission: {calls:?}"
    );
}
