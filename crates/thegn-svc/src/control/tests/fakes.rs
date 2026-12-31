//! The fake `ControlApi` implementations behind these tests.

use super::*;

/// Records every trait call; returns minimal canned data.
#[derive(Default)]
pub(in crate::control) struct FakeApi {
    pub(super) calls: Mutex<Vec<String>>,
    /// Every spec `open` received, after the transport's own checks.
    pub(super) opened: Mutex<Vec<OpenSpec>>,
    /// Every request `invoke_action` received.
    pub(super) invoked: Mutex<Vec<crate::control::ActionInvokeReq>>,
    pub(super) facts: Mutex<HashMap<String, crate::control::SessionFacts>>,
    pub(super) wait_timeouts: Mutex<Vec<Option<i64>>>,
    pub(super) active_attachments: Mutex<usize>,
    pub(super) active_layout_admissions: Mutex<usize>,
    pub(super) layout_admission_ids: Mutex<std::collections::HashMap<(String, String), u64>>,
    pub(super) next_layout_admission: std::sync::atomic::AtomicU64,
    pub(super) issue_filters: Mutex<Vec<thegn_core::issue::IssueFilter>>,
    pub(super) issue_patches: Mutex<Vec<thegn_core::issue::IssuePatch>>,
    pub(super) fail_issues_list_with_resource_exhausted: std::sync::atomic::AtomicBool,
    pub(super) fail_send_input: std::sync::atomic::AtomicBool,
    pub(super) fail_send_input_internal: std::sync::atomic::AtomicBool,
    pub(super) hold_send_input: std::sync::atomic::AtomicBool,
    pub(super) send_input_started: tokio::sync::Notify,
    pub(super) release_send_input: tokio::sync::Notify,
    pub(super) reject_confined_input: std::sync::atomic::AtomicBool,
    pub(in crate::control) keep_attach_open: std::sync::atomic::AtomicBool,
    pub(super) hold_attach: std::sync::atomic::AtomicBool,
    pub(super) attach_started: tokio::sync::Notify,
    pub(super) release_attach: tokio::sync::Notify,
    pub(super) suppress_pairing_frames: std::sync::atomic::AtomicBool,
    pub(super) attach_sender: Mutex<Option<tokio::sync::mpsc::Sender<crate::control::EventFrame>>>,
    pub(super) events: std::sync::OnceLock<tokio::sync::broadcast::Sender<Arc<EventFrame>>>,
    /// The `skipped` count `pr_status` answers (none by default).
    pub(super) pr_skipped: Mutex<Option<u32>>,
    /// What `list_sessions` answers (empty by default).
    pub(super) sessions: Mutex<Vec<SessionInfo>>,
    /// Canned `overview.get` reply; absent keeps the trait's 501 behavior.
    pub(super) overview: Mutex<Option<serde_json::Value>>,
    /// Every overview request body, in call order.
    pub(super) overview_bodies: Mutex<Vec<serde_json::Value>>,
    pub(super) approvals_pending: Mutex<serde_json::Value>,
    pub(super) semantic_model: Mutex<Option<crate::control::SessionModel>>,
    /// Every `split` spec, in call order.
    pub(super) split_specs: Mutex<Vec<OpenSpec>>,
    pub(super) next_attachment: std::sync::atomic::AtomicU64,
    pub(super) current_attachments: Mutex<std::collections::HashMap<(String, String), u64>>,
    /// The principal each attachment id was attached as. A same-client
    /// attach replaces only that principal's attachment, as the daemon's
    /// `(principal, client_id)` subscriptions do.
    pub(super) attachment_principals: Mutex<std::collections::HashMap<u64, String>>,
    pub(super) attachment_senders:
        Mutex<std::collections::HashMap<u64, tokio::sync::mpsc::Sender<EventFrame>>>,
    /// Every daemon subscription id `attach` / `detach` saw (THE-3213).
    pub(super) attached_ids: Mutex<Vec<String>>,
    pub(super) detached_ids: Mutex<Vec<String>>,
    pub(super) tickets: crate::control::ws_ticket::WsTicketStore,
    /// Frame senders of live attaches, held so an attach stream stays open
    /// until the test (or the connection) ends it.
    pub(super) attach_frames: Mutex<Vec<tokio::sync::mpsc::Sender<EventFrame>>>,
    /// Principals the transports named on attach / detach calls, in order.
    pub(super) principals: Mutex<Vec<String>>,
    pub(super) admission: crate::control::stream_guard::AttachAdmission,
    /// The independent feed pool (events, views, SSE); `None` = unbounded.
    pub(super) feeds: Option<crate::control::stream_guard::FeedAdmission>,
    /// Make every attach fail with a `Conflict`.
    pub(super) refuse_attach: std::sync::atomic::AtomicBool,
    /// Frame senders of live view subscriptions.
    pub(super) view_frames: Mutex<Vec<tokio::sync::mpsc::Sender<EventFrame>>>,
    /// Answer `workers_call` with an empty reply instead of the trait's 501.
    pub(super) workers_ok: std::sync::atomic::AtomicBool,
    /// How long `worktree_create` takes (ms): lets a test drop the caller
    /// while the handler is still running.
    pub(super) create_delay_ms: std::sync::atomic::AtomicU64,
}

struct NoopViews;

impl crate::control::ViewControl for NoopViews {
    fn subscribe(&self, _topics: &[thegn_core::view::TopicId]) {}
    fn unsubscribe(&self, _topics: &[thegn_core::view::TopicId]) {}
    fn refresh(&self, _topics: &[thegn_core::view::TopicId]) {}
}

impl FakeApi {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn attach_for<'a>(
        &'a self,
        principal: &'a str,
        client_id: &'a str,
        session: &'a str,
        kind: AttachKind,
        _rows: u16,
        _cols: u16,
        _history: bool,
    ) -> BoxFuture<'a, ControlResult<AttachReply>> {
        self.record(&format!("attach:{kind:?}"));
        if self.refuse_attach.load(std::sync::atomic::Ordering::SeqCst) {
            return Box::pin(async {
                Err(crate::control::ControlError::Conflict(
                    "held elsewhere".into(),
                ))
            });
        }
        Box::pin(async move {
            if self.hold_attach.load(std::sync::atomic::Ordering::Relaxed) {
                self.attach_started.notify_one();
                self.release_attach.notified().await;
            }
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
            let replaced = previous.filter(|previous| {
                self.attachment_principals
                    .lock()
                    .unwrap()
                    .get(previous)
                    .is_some_and(|owner| owner == principal)
            });
            self.attachment_principals
                .lock()
                .unwrap()
                .insert(attachment_id, principal.to_owned());
            // Replacing this principal's own attachment closes the old
            // stream; another principal's attachment under the same client
            // id is left alone.
            if let Some(previous) = replaced
                && let Some(old) = self.attachment_senders.lock().unwrap().remove(&previous)
            {
                self.attach_frames
                    .lock()
                    .unwrap()
                    .retain(|tx| !tx.same_channel(&old));
            }
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            if self
                .keep_attach_open
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                *self.attach_sender.lock().unwrap() = Some(tx.clone());
            }
            // Held so an attach stream stays open until the test ends it.
            self.attach_frames.lock().unwrap().push(tx.clone());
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
                subscription: Some(7),
            })
        })
    }
    pub(super) fn record(&self, call: &str) {
        self.calls.lock().unwrap().push(call.to_string());
    }
    pub(super) fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    pub(super) fn publish(&self, frame: EventFrame) {
        if let Some(events) = self.events.get() {
            let _ = events.send(Arc::new(frame));
        }
    }
    pub(super) fn event_receivers(&self) -> usize {
        self.events
            .get()
            .map_or(0, |events| events.receiver_count())
    }
}

impl ControlApi for FakeApi {
    fn workers_call(
        &self,
        _verb: thegn_core::control::Verb,
        _req: serde_json::Value,
        _caller: Option<crate::control::LeadCaller>,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        let ok = self.workers_ok.load(std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move {
            if ok {
                Ok(serde_json::json!({}))
            } else {
                Err(crate::control::ControlError::Unimplemented("workers"))
            }
        })
    }

    fn approvals_list(
        &self,
        _req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        self.record("approvals_list");
        let pending = self.approvals_pending.lock().unwrap().clone();
        Box::pin(async move {
            Ok(serde_json::json!({
                "approvals": [{
                    "issue_id": "history",
                    "stage": "code",
                    "commit_sha": "0123456789abcdef",
                    "approver": "reviewer",
                    "granted_at_ms": 1,
                    "state": "live",
                }],
                "pending": pending,
            }))
        })
    }

    fn approvals_answer(
        &self,
        req: serde_json::Value,
        approver: String,
        _allowed_worktrees: Vec<String>,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        self.record(&format!(
            "approvals_answer:{approver}:{}",
            req["notification_id"]
        ));
        Box::pin(async { Ok(serde_json::json!({ "resolved": true })) })
    }

    fn session_facts<'a>(
        &'a self,
        session: &'a str,
    ) -> BoxFuture<'a, ControlResult<crate::control::SessionFacts>> {
        self.record(&format!("session_facts:{session}"));
        let facts = self.facts.lock().unwrap().get(session).cloned();
        Box::pin(async move {
            facts.ok_or_else(|| crate::control::ControlError::NotFound(session.into()))
        })
    }

    fn session_model<'a>(
        &'a self,
        _ctx: &'a crate::control::auth::AuthCtx,
        session: &'a str,
    ) -> BoxFuture<'a, ControlResult<crate::control::SessionModel>> {
        self.record(&format!("session_model:{session}"));
        let model = self.semantic_model.lock().unwrap().clone();
        Box::pin(async move {
            model.ok_or(crate::control::ControlError::Unimplemented(
                "test session model",
            ))
        })
    }

    fn apply_layout<'a>(
        &'a self,
        _ctx: &'a crate::control::auth::AuthCtx,
        request: thegn_core::control_wire::ApplyLayoutRequest,
    ) -> BoxFuture<'a, ControlResult<crate::control::LayoutApplyReply>> {
        self.record(&format!("apply_layout:{}", request.session_id));
        Box::pin(async {
            Err(crate::control::ControlError::Unimplemented(
                "test layout apply",
            ))
        })
    }

    fn launch_catalog(&self) -> BoxFuture<'_, ControlResult<crate::control::LaunchCatalogReply>> {
        self.record("launch_catalog");
        Box::pin(async {
            Ok(crate::control::LaunchCatalogReply {
                entries: Vec::new(),
            })
        })
    }

    fn launch_open(
        &self,
        req: crate::control::LaunchOpenReq,
    ) -> BoxFuture<'_, ControlResult<crate::control::LaunchOpenReply>> {
        self.record(&format!("launch_open:{}:{}", req.id, req.worktree));
        Box::pin(async { Ok(crate::control::LaunchOpenReply::default()) })
    }

    fn invoke_action(
        &self,
        req: crate::control::ActionInvokeReq,
    ) -> BoxFuture<'_, ControlResult<crate::control::ActionInvokeReply>> {
        self.record(&format!("invoke_action:{}", req.id));
        self.invoked.lock().unwrap().push(req.clone());
        Box::pin(async move {
            Ok(crate::control::ActionInvokeReply {
                id: req.id,
                result: serde_json::Value::Null,
            })
        })
    }

    fn issues_list<'a>(
        &'a self,
        filter: &'a thegn_core::issue::IssueFilter,
        repo: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<crate::control::IssueListing>> {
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
                Err(crate::control::ControlError::ResourceExhausted(
                    "recording issue fixture queue is full".into(),
                ))
            } else {
                Err(crate::control::ControlError::Unimplemented(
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
            Err(crate::control::ControlError::Unimplemented(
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
            Err(crate::control::ControlError::Unimplemented(
                "recording issue fixture",
            ))
        })
    }

    fn issues_create_confined<'a>(
        &'a self,
        draft: &'a thegn_core::issue::IssueDraft,
        _repo: Option<&'a str>,
        _account: Option<&'a str>,
        caller: crate::control::LeadCaller,
    ) -> BoxFuture<'a, ControlResult<thegn_core::issue::Issue>> {
        self.record(&format!(
            "issues_create_confined:{}:{}",
            draft.title, caller.label
        ));
        Box::pin(async {
            Err(crate::control::ControlError::Unimplemented(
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
            Err(crate::control::ControlError::Unimplemented(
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
            Err(crate::control::ControlError::Unimplemented(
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
        caller: crate::control::LeadCaller,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.record(&format!("issues_comment_confined:{id}:{}", caller.label));
        Box::pin(async { Ok(()) })
    }

    fn list_sessions(&self) -> BoxFuture<'_, ControlResult<Vec<SessionInfo>>> {
        self.record("list_sessions");
        let sessions = self.sessions.lock().unwrap().clone();
        Box::pin(async move { Ok(sessions) })
    }
    /// One history hit whose line shows a pairing-code-shaped string, as a
    /// pane that printed one would.
    fn search_sessions<'a>(
        &'a self,
        _query: &'a str,
        _worktree: Option<&'a str>,
        _regex: bool,
    ) -> BoxFuture<'a, ControlResult<crate::control::SessionSearchReply>> {
        self.record("search_sessions");
        Box::pin(async {
            Ok(crate::control::SessionSearchReply {
                hits: vec![crate::control::SessionSearchHit {
                    session_id: "s1".into(),
                    worktree: None,
                    pane: "s1".into(),
                    line: format!("code {SNAPSHOT_SECRET}."),
                    captured_at_ms: None,
                    closed_at_ms: None,
                }],
                truncated: false,
            })
        })
    }
    fn overview_get(
        &self,
        request: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        self.overview_bodies.lock().unwrap().push(request);
        let overview = self.overview.lock().unwrap().clone();
        Box::pin(async move {
            overview.ok_or(crate::control::ControlError::Unimplemented("overview.get"))
        })
    }
    fn split<'a>(
        &'a self,
        session: &'a str,
        _dir: crate::control::SplitDir,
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
        cond: crate::control::WaitCondition,
        timeout_ms: Option<i64>,
    ) -> BoxFuture<'a, ControlResult<crate::control::WaitOutcome>> {
        self.record(&format!("wait:{cond:?}"));
        self.wait_timeouts.lock().unwrap().push(timeout_ms);
        Box::pin(async {
            Ok(crate::control::WaitOutcome {
                matched: true,
                condition: "exited".into(),
                exit_code: None,
            })
        })
    }
    fn shared_layout<'a>(
        &'a self,
        _ctx: &'a crate::control::auth::AuthCtx,
        session: &'a str,
    ) -> BoxFuture<'a, ControlResult<crate::control::LayoutSnapshot>> {
        self.record(&format!("shared_layout:{session}"));
        Box::pin(async move {
            Ok(crate::control::LayoutSnapshot {
                binding: crate::control::LayoutBinding {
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
        _ctx: &'a crate::control::auth::AuthCtx,
        update: crate::control::LayoutUpdate,
    ) -> BoxFuture<'a, ControlResult<crate::control::LayoutSnapshot>> {
        self.record(&format!("apply_shared_layout:{}", update.session_id));
        Box::pin(async move {
            Ok(crate::control::LayoutSnapshot {
                binding: crate::control::LayoutBinding {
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
        spec: crate::control::RecordSpec,
    ) -> BoxFuture<'a, ControlResult<crate::control::RecordStatus>> {
        self.record(&format!("record_session:{session}:{spec:?}"));
        let result = if session == "missing" {
            Err(crate::control::ControlError::NotFound(session.to_string()))
        } else {
            Ok(crate::control::RecordStatus {
                recording: matches!(spec, crate::control::RecordSpec::Start),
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
            Err(crate::control::ControlError::NotFound("harness".into()))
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
        req: crate::control::WorktreeCreateReq,
    ) -> BoxFuture<'_, ControlResult<crate::control::WorktreeInfo>> {
        self.record(&format!(
            "worktree_create:{:?}:{:?}:{:?}",
            req.repo, req.issue, req.branch
        ));
        let delay = self
            .create_delay_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        let result = if req.branch.as_deref() == Some("missing") {
            Err(crate::control::ControlError::NotFound("branch".into()))
        } else if req.branch.as_deref() == Some("busy") {
            // A 429 `rate_limited` (the busy message on `Unavailable` is what
            // `IntoResponse` maps to 429; `ResourceExhausted` is a 413): refused
            // before doing anything.
            Err(crate::control::ControlError::Unavailable(
                crate::control::SEARCH_BUSY_MESSAGE.into(),
            ))
        } else if req.branch.as_deref() == Some("flaky") {
            // A 503 that does not say `retryable`: the effect is uncertain.
            Err(crate::control::ControlError::Unavailable(
                "backend vanished".into(),
            ))
        } else {
            Ok(crate::control::WorktreeInfo {
                id: String::new(),
                path: "/w/new".into(),
                branch: req.branch.unwrap_or_else(|| "feature-x".into()),
                repo_root: "/r".into(),
                location: String::new(),
                created_at: 9,
            })
        };
        Box::pin(async move {
            if delay > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            }
            result
        })
    }
    fn list_worktrees(&self) -> BoxFuture<'_, ControlResult<Vec<crate::control::WorktreeInfo>>> {
        self.record("list_worktrees");
        Box::pin(async {
            Ok(vec![crate::control::WorktreeInfo {
                id: String::new(),
                path: "/w".into(),
                branch: "main".into(),
                repo_root: "/r".into(),
                location: String::new(),
                created_at: 0,
            }])
        })
    }
    fn folder_assign(
        &self,
        req: crate::control::FolderAssignReq,
    ) -> BoxFuture<'_, ControlResult<()>> {
        self.record(&format!("folder_assign:{}:{:?}", req.worktree, req.folder));
        Box::pin(async { Ok(()) })
    }
    fn git_sync(
        &self,
        req: crate::control::GitSyncReq,
    ) -> BoxFuture<'_, ControlResult<crate::control::GitSyncReply>> {
        self.record(&format!("git_sync:{}:{:?}", req.worktree, req.op));
        Box::pin(async move {
            Ok(crate::control::GitSyncReply {
                op: req.op,
                note: None,
            })
        })
    }
    fn git_diff(
        &self,
        query: crate::control::GitDiffQuery,
    ) -> BoxFuture<'_, ControlResult<crate::control::GitDiffReply>> {
        self.record(&format!("git_diff:{}:{:?}", query.worktree, query.path));
        Box::pin(async move {
            Ok(crate::control::GitDiffReply {
                worktree: query.worktree,
                diff_id: "0".repeat(64),
                base: "main".into(),
                target: "HEAD".into(),
                total_files: 0,
                files: Vec::new(),
                next_offset: None,
                file: None,
            })
        })
    }
    fn bindings_list(
        &self,
        query: crate::control::BindingsQuery,
    ) -> BoxFuture<'_, ControlResult<crate::control::BindingsReply>> {
        self.record(&format!("bindings_list:{}", query.worktree));
        Box::pin(async move { Ok(empty_bindings(query.worktree)) })
    }
    fn bindings_set(
        &self,
        req: crate::control::BindingSetReq,
    ) -> BoxFuture<'_, ControlResult<crate::control::BindingsReply>> {
        self.record(&format!(
            "bindings_set:{}:{:?}:{:?}",
            req.worktree, req.kind, req.name
        ));
        Box::pin(async move { Ok(empty_bindings(req.worktree)) })
    }
    fn connections_act(
        &self,
        req: crate::control::ConnectionActionReq,
    ) -> BoxFuture<'_, ControlResult<crate::control::BindingsReply>> {
        self.record(&format!(
            "connections_act:{}:{}:{}:{:?}",
            req.worktree, req.provider, req.account, req.action
        ));
        Box::pin(async move { Ok(empty_bindings(req.worktree)) })
    }
    fn workspaces_list(&self) -> BoxFuture<'_, ControlResult<Vec<crate::control::WorkspaceInfo>>> {
        self.record("workspaces_list");
        Box::pin(async { Ok(vec![workspace_fixture("/r")]) })
    }
    fn workspace_add(
        &self,
        req: crate::control::WorkspaceAddReq,
    ) -> BoxFuture<'_, ControlResult<crate::control::WorkspaceInfo>> {
        self.record(&format!("workspace_add:{}", req.path));
        Box::pin(async move { Ok(workspace_fixture(&req.path)) })
    }
    fn workspace_remove(
        &self,
        req: crate::control::WorkspaceRemoveReq,
    ) -> BoxFuture<'_, ControlResult<crate::control::WorkspaceRemoveReply>> {
        self.record(&format!("workspace_remove:{}", req.repo));
        Box::pin(async move {
            Ok(crate::control::WorkspaceRemoveReply {
                repo: req.repo,
                sessions_killed: 0,
            })
        })
    }
    fn worktree_remove(
        &self,
        req: crate::control::WorktreeRemoveReq,
    ) -> BoxFuture<'_, ControlResult<crate::control::WorktreeRemoveReply>> {
        self.record(&format!(
            "worktree_remove:{}:files={}:force={}",
            req.worktree, req.delete_files, req.force
        ));
        Box::pin(async move {
            Ok(crate::control::WorktreeRemoveReply {
                worktree: req.worktree,
                deleted_files: req.delete_files,
            })
        })
    }
    fn worktree_rename(
        &self,
        req: crate::control::WorktreeRenameReq,
    ) -> BoxFuture<'_, ControlResult<crate::control::WorktreeInfo>> {
        self.record(&format!("worktree_rename:{}:{}", req.worktree, req.to));
        Box::pin(async move {
            Ok(crate::control::WorktreeInfo {
                id: String::new(),
                path: req.worktree,
                branch: req.to,
                repo_root: "/r".into(),
                location: String::new(),
                created_at: 0,
            })
        })
    }
    fn sidebar_reorder(
        &self,
        req: crate::control::SidebarReorderReq,
    ) -> BoxFuture<'_, ControlResult<()>> {
        self.record(&format!("sidebar_reorder:{req:?}"));
        Box::pin(async { Ok(()) })
    }
    fn pool_target_adjust(
        &self,
        req: crate::control::PoolTargetReq,
    ) -> BoxFuture<'_, ControlResult<crate::control::PoolTargetReply>> {
        self.record(&format!(
            "pool_target_adjust:{}:{}",
            req.worktree, req.delta
        ));
        Box::pin(async { Ok(crate::control::PoolTargetReply { target: 2 }) })
    }
    fn notify_mark_read(
        &self,
        req: crate::control::NotifyMarkReadReq,
    ) -> BoxFuture<'_, ControlResult<()>> {
        self.record(&format!("notify_mark_read:{}", req.id));
        Box::pin(async { Ok(()) })
    }
    fn notify_mark_all_read(
        &self,
        req: crate::control::NotifyMarkAllReadReq,
    ) -> BoxFuture<'_, ControlResult<()>> {
        self.record(&format!("notify_mark_all_read:{:?}", req.worktree));
        Box::pin(async { Ok(()) })
    }
    fn pr_queue_add(
        &self,
        req: crate::control::PrQueueAddReq,
    ) -> BoxFuture<'_, ControlResult<crate::control::PrQueueAddReply>> {
        self.record(&format!("pr_queue_add:{}:{:?}", req.worktree, req.pr));
        Box::pin(async move {
            Ok(crate::control::PrQueueAddReply {
                repo_root: "/r".into(),
                number: req.pr.unwrap_or(1),
                branch: "feat".into(),
                base_branch: "main".into(),
            })
        })
    }
    fn pr_queue_refresh(
        &self,
        req: crate::control::PrQueueRefreshReq,
    ) -> BoxFuture<'_, ControlResult<crate::control::PrQueueRefreshReply>> {
        self.record(&format!("pr_queue_refresh:{}", req.repo));
        Box::pin(async {
            Ok(crate::control::PrQueueRefreshReply {
                configured: true,
                started: true,
                already_running: false,
                driven_by_ui: false,
                retry_after_ms: None,
            })
        })
    }
    fn shares_start(
        &self,
        req: crate::control::ShareStartReq,
    ) -> BoxFuture<'_, ControlResult<crate::control::ShareStartReply>> {
        self.record(&format!(
            "shares_start:{}:{}:{:?}",
            req.worktree, req.port, req.reach
        ));
        Box::pin(async move {
            Ok(crate::control::ShareStartReply {
                worktree: req.worktree,
                port: req.port,
                provider: "bore".into(),
                public: true,
            })
        })
    }
    fn shares_stop(
        &self,
        req: crate::control::ShareStopReq,
    ) -> BoxFuture<'_, ControlResult<crate::control::ShareStopReply>> {
        self.record(&format!("shares_stop:{}:{:?}", req.worktree, req.port));
        Box::pin(async { Ok(crate::control::ShareStopReply::default()) })
    }
    fn forwards_add(
        &self,
        req: crate::control::ForwardAddReq,
    ) -> BoxFuture<'_, ControlResult<crate::control::ForwardAddReply>> {
        self.record(&format!(
            "forwards_add:{}:{}",
            req.worktree, req.container_port
        ));
        Box::pin(async move {
            Ok(crate::control::ForwardAddReply {
                worktree: req.worktree,
                container_port: req.container_port,
                host_port: req.container_port,
                url: "http://127.0.0.1:8080".into(),
                remapped: false,
            })
        })
    }
    fn forwards_remove(
        &self,
        req: crate::control::ForwardRemoveReq,
    ) -> BoxFuture<'_, ControlResult<crate::control::ForwardRemoveReply>> {
        self.record(&format!(
            "forwards_remove:{}:{}",
            req.worktree, req.container_port
        ));
        Box::pin(async { Ok(crate::control::ForwardRemoveReply { removed: true }) })
    }
    fn info_get(
        &self,
        query: crate::control::InfoQuery,
        full: bool,
    ) -> BoxFuture<'_, ControlResult<crate::control::InfoReply>> {
        self.record(&format!(
            "info_get:{:?}:{:?}:full={full}",
            query.worktree, query.workspace
        ));
        if query.worktree.as_deref() == Some("busy") {
            return Box::pin(async {
                Err(crate::control::ControlError::Unavailable(
                    crate::control::INFO_BUSY_MESSAGE.into(),
                ))
            });
        }
        Box::pin(async move {
            Ok(crate::control::InfoReply {
                schema: 1,
                report: serde_json::json!({"schema": 1}),
                redacted: if full {
                    Vec::new()
                } else {
                    vec!["settings".into()]
                },
            })
        })
    }
    fn worktree_sandbox_profile(
        &self,
        query: crate::control::SandboxProfileQuery,
    ) -> BoxFuture<'_, ControlResult<crate::control::SandboxProfileReply>> {
        self.record(&format!("sandbox_profile:{}", query.worktree));
        Box::pin(async move {
            Ok(crate::control::SandboxProfileReply {
                worktree: query.worktree,
                profile: None,
            })
        })
    }
    fn set_worktree_sandbox_profile(
        &self,
        req: crate::control::SandboxProfileSetReq,
    ) -> BoxFuture<'_, ControlResult<crate::control::SandboxProfileReply>> {
        self.record(&format!(
            "sandbox_profile_set:{}:{:?}",
            req.worktree, req.profile
        ));
        Box::pin(async move {
            Ok(crate::control::SandboxProfileReply {
                worktree: req.worktree,
                profile: req.profile,
            })
        })
    }
    fn zone_list(
        &self,
        req: crate::control::ZoneListReq,
    ) -> BoxFuture<'_, ControlResult<crate::control::ZoneListReply>> {
        self.record(&format!("zone_list:{:?}", req.repo));
        Box::pin(async {
            Ok(crate::control::ZoneListReply {
                zones: vec!["dev".into()],
                current: Some("dev".into()),
            })
        })
    }
    fn zone_assign(
        &self,
        req: crate::control::ZoneAssignReq,
    ) -> BoxFuture<'_, ControlResult<crate::control::ZoneAssignReply>> {
        self.record(&format!("zone_assign:{}:{:?}", req.repo, req.zone));
        Box::pin(async move {
            Ok(crate::control::ZoneAssignReply {
                repo: req.repo,
                zone: req.zone,
            })
        })
    }
    fn list_skills(&self) -> BoxFuture<'_, ControlResult<crate::control::SkillsList>> {
        self.record("list_skills");
        Box::pin(async {
            Ok(crate::control::SkillsList {
                skills: vec![crate::control::SkillInfo {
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
        caller: crate::control::LeadCaller,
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
    fn open(&self, spec: OpenSpec) -> BoxFuture<'_, ControlResult<SessionInfo>> {
        self.record("open");
        self.opened.lock().unwrap().push(spec);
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
        kind: AttachKind,
        rows: u16,
        cols: u16,
        history: bool,
    ) -> BoxFuture<'a, ControlResult<AttachReply>> {
        self.attach_for(
            crate::control::LOCAL_PRINCIPAL,
            client_id,
            session,
            kind,
            rows,
            cols,
            history,
        )
    }
    fn attach_as<'a>(
        &'a self,
        principal: &'a str,
        client_id: &'a str,
        session: &'a str,
        kind: AttachKind,
        rows: u16,
        cols: u16,
        history: bool,
    ) -> BoxFuture<'a, ControlResult<AttachReply>> {
        self.principals
            .lock()
            .unwrap()
            .push(format!("attach:{principal}"));
        self.attach_for(principal, client_id, session, kind, rows, cols, history)
    }
    fn detach_as<'a>(
        &'a self,
        principal: &'a str,
        client_id: &'a str,
        session: &'a str,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.principals
            .lock()
            .unwrap()
            .push(format!("detach:{principal}"));
        self.detach(client_id, session)
    }
    fn detach_subscription_as<'a>(
        &'a self,
        principal: &'a str,
        client_id: &'a str,
        session: &'a str,
        subscription: Option<u64>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.principals
            .lock()
            .unwrap()
            .push(format!("detach_subscription:{principal}"));
        self.detach_subscription(client_id, session, subscription)
    }
    fn detach_attachment_as<'a>(
        &'a self,
        principal: &'a str,
        client_id: &'a str,
        session: &'a str,
        attachment_id: u64,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.principals
            .lock()
            .unwrap()
            .push(format!("detach_attachment:{principal}:{client_id}"));
        self.detach_attachment(client_id, session, attachment_id)
    }
    fn attach_admission(&self) -> Option<&crate::control::stream_guard::AttachAdmission> {
        Some(&self.admission)
    }
    fn feed_admission(&self) -> Option<&crate::control::stream_guard::FeedAdmission> {
        self.feeds.as_ref()
    }
    fn paste<'a>(&'a self, _session: &'a str, text: String) -> BoxFuture<'a, ControlResult<()>> {
        self.record(&format!("paste:{text}"));
        Box::pin(async { Ok(()) })
    }
    fn subscribe_views(&self) -> BoxFuture<'_, ControlResult<crate::control::ViewSubscription>> {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        self.view_frames.lock().unwrap().push(tx);
        Box::pin(async move {
            Ok(crate::control::ViewSubscription {
                frames: rx,
                control: Box::new(NoopViews),
            })
        })
    }
    fn admit_layout<'a>(
        &'a self,
        _ctx: &'a crate::control::auth::AuthCtx,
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
        _ctx: &'a crate::control::auth::AuthCtx,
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
        let mut attachments = self.active_attachments.lock().unwrap();
        *attachments = attachments.saturating_sub(1);
        drop(attachments);
        let mut current = self.current_attachments.lock().unwrap();
        if current.get(&(session.to_string(), client_id.to_string())) == Some(&attachment_id) {
            current.remove(&(session.to_string(), client_id.to_string()));
        }
        Box::pin(async { Ok(()) })
    }
    fn detach_subscription<'a>(
        &'a self,
        _client_id: &'a str,
        _session: &'a str,
        subscription: Option<u64>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.record(&format!("detach_subscription:{subscription:?}"));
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
                Err(crate::control::ControlError::Internal(anyhow::anyhow!(
                    "internal input write failed"
                )))
            } else if self
                .fail_send_input
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                Err(crate::control::ControlError::ResourceExhausted(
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
        caller: crate::control::LeadCaller,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.record(&format!("lead_input_precheck:{}:{session}", caller.label));
        let reject = self
            .reject_confined_input
            .load(std::sync::atomic::Ordering::Relaxed);
        Box::pin(async move {
            if reject {
                Err(crate::control::ControlError::FailedPrecondition(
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
        caller: crate::control::LeadCaller,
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
                Err(crate::control::ControlError::FailedPrecondition(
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
    fn pr_status(&self) -> BoxFuture<'_, ControlResult<crate::control::PrStatusReply>> {
        self.record("pr_status");
        let skipped = *self.pr_skipped.lock().unwrap();
        Box::pin(async move {
            Ok(crate::control::PrStatusReply {
                prs: vec![crate::control::PrStatusRow {
                    worktree: "/w".into(),
                    branch: "feature-x".into(),
                    number: 42,
                    title: "a change".into(),
                    state: "OPEN".into(),
                    url: "https://forge/pr/42".into(),
                    is_draft: false,
                    fetched_at: 1,
                }],
                skipped,
            })
        })
    }
    fn mcp_proxy_status(&self) -> BoxFuture<'_, ControlResult<crate::control::McpProxyStatus>> {
        self.record("mcp_proxy_status");
        Box::pin(async {
            Ok(crate::control::McpProxyStatus {
                enabled: true,
                daemon_owned: true,
                upstreams: Vec::new(),
            })
        })
    }
    fn mcp_proxy_reload(
        &self,
    ) -> BoxFuture<'_, ControlResult<crate::control::McpProxyReloadReport>> {
        self.record("mcp_proxy_reload");
        Box::pin(async {
            Ok(crate::control::McpProxyReloadReport {
                actions: Vec::new(),
                tools_changed: false,
            })
        })
    }
    fn notify_push(&self, _note: crate::control::PushedNote) -> BoxFuture<'_, ControlResult<i64>> {
        self.record("notify_push");
        Box::pin(async { Ok(7) })
    }
    fn automations_list(
        &self,
    ) -> BoxFuture<'_, ControlResult<Vec<crate::control::AutomationRuleInfo>>> {
        self.record("automations_list");
        Box::pin(async {
            Ok(vec![crate::control::AutomationRuleInfo {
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
        request: crate::control::AutomationTestRequest,
    ) -> BoxFuture<'_, ControlResult<crate::control::AutomationTestReply>> {
        self.record("automations_test");
        Box::pin(async move {
            Ok(crate::control::AutomationTestReply {
                rule: request.rule,
                decisions: serde_json::json!([{"outcome": "matched"}]),
                executed: false,
            })
        })
    }
    fn tools_run(
        &self,
        _request: crate::control::ToolRunRequest,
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
        // Like the daemon, put the lifecycle frame on the broadcast feed.
        self.publish(EventFrame::Pairing {
            pairing_id: pairing_id.into(),
            label: label.into(),
            scope: scope.into(),
            state,
        });
    }
    fn ws_tickets(&self) -> Option<&crate::control::ws_ticket::WsTicketStore> {
        Some(&self.tickets)
    }
    /// Only the personal inbox is user-level in the fake; every other topic is
    /// open to any reader (the locality tests need one of each).
    fn view_topic_user_level(&self, topic: &thegn_core::view::TopicId) -> bool {
        topic.wire() == "notifications"
    }
    /// Reaches the "API" only for the locality probe nonce; every other call
    /// keeps the trait's `Unimplemented` default the older tests rely on.
    fn approvals_redeem(
        &self,
        req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        if req["nonce"] == "phone-nonce" {
            self.record("approvals_redeem");
            return Box::pin(async { Ok(serde_json::json!({ "redeemed": true })) });
        }
        Box::pin(async {
            Err(crate::control::ControlError::Unimplemented(
                "approvals.redeem",
            ))
        })
    }
    /// Records whether the transport called as an admin, for the probe profile.
    fn mcp_proxy_profile_env(
        &self,
        req: serde_json::Value,
        caller: crate::control::ProfileEnvCaller,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        if req["profile"] == "probe" {
            self.record(&format!("profile_env:admin={}", caller.admin));
            return Box::pin(async { Ok(serde_json::json!({})) });
        }
        Box::pin(async {
            Err(crate::control::ControlError::Unimplemented(
                "mcp_proxy.profile_env",
            ))
        })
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
    ) -> BoxFuture<'_, ControlResult<crate::control::DispatchPage>> {
        self.record(&format!("dispatches_list:before={before:?}:limit={limit}"));
        Box::pin(async { Ok(crate::control::DispatchPage::default()) })
    }

    fn dispatch_put(
        &self,
        req: crate::control::DispatchPutReq,
    ) -> BoxFuture<'_, ControlResult<thegn_core::issue::AgentDispatch>> {
        self.record(&format!(
            "dispatch_put:{}:{}:{}:{:?}",
            req.issue_id, req.worktree_path, req.agent_name, req.lead
        ));
        Box::pin(async {
            Err(crate::control::ControlError::Unimplemented(
                "recording dispatch fixture",
            ))
        })
    }

    fn dispatch_put_confined(
        &self,
        req: crate::control::DispatchPutReq,
        _caller: crate::control::LeadCaller,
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
        lead: crate::control::DispatchLeadReq,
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

pub(super) struct FixtureLinearApi {
    pub(super) backend: crate::issue::linear::LinearBackend,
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
    fn pr_status(&self) -> BoxFuture<'_, ControlResult<crate::control::PrStatusReply>> {
        panic!("unexpected pr_status")
    }
    fn notify_push(&self, _note: crate::control::PushedNote) -> BoxFuture<'_, ControlResult<i64>> {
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
                        crate::control::ControlError::FailedPrecondition(message)
                    }
                    other => {
                        crate::control::ControlError::Internal(anyhow::anyhow!(other.to_string()))
                    }
                })
        })
    }
}

pub(super) struct PluginsStatusApi {
    pub(super) reply: crate::control::PluginsStatusReply,
    pub(super) calls: std::sync::atomic::AtomicUsize,
}

impl ControlApi for PluginsStatusApi {
    fn launch_catalog(&self) -> BoxFuture<'_, ControlResult<crate::control::LaunchCatalogReply>> {
        panic!("unexpected launch_catalog")
    }
    fn launch_open(
        &self,
        _req: crate::control::LaunchOpenReq,
    ) -> BoxFuture<'_, ControlResult<crate::control::LaunchOpenReply>> {
        panic!("unexpected launch_open")
    }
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
    fn pr_status(&self) -> BoxFuture<'_, ControlResult<crate::control::PrStatusReply>> {
        panic!("unexpected pr_status")
    }
    fn notify_push(&self, _note: crate::control::PushedNote) -> BoxFuture<'_, ControlResult<i64>> {
        panic!("unexpected notify_push")
    }
    fn lease_status(&self) -> BoxFuture<'_, ControlResult<Vec<LeaseRow>>> {
        panic!("unexpected lease_status")
    }
    fn plugins_status(&self) -> BoxFuture<'_, ControlResult<crate::control::PluginsStatusReply>> {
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

/// Lists one live and one exited session; records every spec `open` gets.
#[derive(Default)]
pub(super) struct SplitApi {
    pub(super) opened: Mutex<Vec<OpenSpec>>,
    pub(super) list_calls: std::sync::atomic::AtomicUsize,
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
    fn pr_status(&self) -> BoxFuture<'_, ControlResult<crate::control::PrStatusReply>> {
        panic!("unexpected pr_status")
    }
    fn notify_push(&self, _note: crate::control::PushedNote) -> BoxFuture<'_, ControlResult<i64>> {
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
