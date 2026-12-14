//! Test-only fake `codex app-server`: it keeps threads, turns and items, and
//! answers the v2 methods the provider uses with schema-shaped JSON. It runs
//! either behind [`FakeTransport`] (every message round-trips through JSON
//! text) or on a byte stream via [`serve_lines`], which drives the real
//! [`JsonLineTransport`](super::transport::JsonLineTransport).

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{Value, json};
use thegn_core::worker::{WorkerCaps, WorkerState};

use super::super::conformance::Subject;
use super::super::{ProviderRef, WorkerProvider};
use super::transport::{
    Incoming, RFuture, RpcError, ServerLine, Transport, notification_line, parse_server_line,
    reply_line,
};
use super::{CodexAppServerProvider, THREAD_TAG_PREFIX, ThreadSettings, protocol};

#[derive(Debug, Clone)]
pub struct FakeTurn {
    pub id: String,
    pub status: String,
    pub error: Option<Value>,
}

#[derive(Debug, Clone, Default)]
pub struct FakeThread {
    pub name: Option<String>,
    pub turns: Vec<FakeTurn>,
    pub items: Vec<(String, Value)>,
    pub archived: bool,
    pub steers: Vec<String>,
}

/// What the server does with one client message.
pub enum Answer {
    Result(Value),
    Error(i64, String, Option<Value>),
    /// The response is lost (the connection drops after the server acted).
    Drop,
    /// A client reply to a server request; nothing to answer.
    None,
}

#[derive(Default)]
pub struct Server {
    pub threads: BTreeMap<String, FakeThread>,
    pub outbox: VecDeque<Value>,
    pub calls: Vec<String>,
    /// Server request id -> (thread, the client's raw reply once answered).
    pub server_requests: BTreeMap<String, (String, Option<Value>)>,
    pub initialized: bool,
    next: u64,
    lose_next: Option<bool>,
    drop_next_turn_start: bool,
    pub list_partial: bool,
    /// The next `turn/start` fails as the plan-limit 429.
    pub plan_limit_next_turn: bool,
    pub fail_thread_start_ack: bool,
    pub fail_name_set_ack: bool,
    pub fail_initialize: bool,
    pub fail_resume_threads: HashSet<String>,
    pub repeat_item_cursor: bool,
    pub deferred_steer: Option<tokio::sync::oneshot::Receiver<()>>,
    pub steer_started: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Server {
    fn fresh_id(&mut self, prefix: &str) -> String {
        self.next += 1;
        format!("{prefix}-{:04}", self.next)
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.outbox
            .push_back(json!({ "method": method, "params": params }));
    }

    fn thread_json(id: &str, thread: &FakeThread) -> Value {
        let turns: Vec<Value> = thread
            .turns
            .iter()
            .map(|t| json!({ "id": t.id, "status": t.status, "items": [], "error": t.error }))
            .collect();
        let active = thread.turns.iter().any(|t| t.status == "inProgress");
        json!({
            "id": id,
            "name": thread.name,
            "status": { "type": if active { "active" } else { "idle" } },
            "turns": turns,
            "cliVersion": "0.177.4",
            "createdAt": 0,
            "updatedAt": 0,
            "cwd": "/work",
            "ephemeral": false,
            "modelProvider": "openai_chatgpt_plan",
            "preview": "",
            "projectId": null,
            "sessionId": id,
            "source": "appServer",
        })
    }

    fn push_item(&mut self, thread: &str, turn: &str, item: Value) {
        if let Some(t) = self.threads.get_mut(thread) {
            t.items.push((turn.to_string(), item.clone()));
        }
        self.notify(
            "item/completed",
            json!({ "threadId": thread, "turnId": turn, "item": item, "completedAtMs": 1 }),
        );
    }

    fn user_item(&mut self, text: &str) -> Value {
        let id = self.fresh_id("item");
        json!({ "type": "userMessage", "id": id, "content": [{ "type": "text", "text": text }] })
    }

    fn active_turn(&self, thread: &str) -> Option<String> {
        self.threads.get(thread).and_then(|t| {
            t.turns
                .iter()
                .find(|turn| turn.status == "inProgress")
                .map(|turn| turn.id.clone())
        })
    }

    /// Finish the active turn with `status`.
    pub fn end_turn(&mut self, thread: &str, status: &str, error: Option<Value>) {
        let Some(turn_id) = self.active_turn(thread) else {
            return;
        };
        if status == "completed" {
            let id = self.fresh_id("item");
            self.push_item(
                thread,
                &turn_id,
                json!({ "type": "agentMessage", "id": id, "text": "done" }),
            );
        }
        if let Some(turn) = self
            .threads
            .get_mut(thread)
            .and_then(|t| t.turns.iter_mut().find(|t| t.id == turn_id))
        {
            turn.status = status.to_string();
            turn.error = error.clone();
        }
        self.notify(
            "turn/completed",
            json!({
                "threadId": thread,
                "turn": { "id": turn_id, "status": status, "items": [], "error": error },
            }),
        );
    }

    /// Send an arbitrary server request.
    pub fn request(&mut self, thread: &str, rpc_id: Value, method: &str) {
        self.server_requests
            .insert(protocol::id_text(&rpc_id), (thread.to_string(), None));
        self.outbox.push_back(json!({
            "id": rpc_id, "method": method, "params": { "threadId": thread },
        }));
    }

    /// Raise a command approval with JSON-RPC id `rpc_id`.
    pub fn request_approval(&mut self, thread: &str, rpc_id: Value) {
        let turn = self.active_turn(thread).unwrap_or_default();
        self.server_requests
            .insert(protocol::id_text(&rpc_id), (thread.to_string(), None));
        self.outbox.push_back(json!({
            "id": rpc_id,
            "method": "item/commandExecution/requestApproval",
            "params": {
                "threadId": thread, "turnId": turn, "itemId": "cmd-1",
                "startedAtMs": 1, "command": "cargo test", "reason": "needs network",
            },
        }));
    }

    pub fn agent_delta(&mut self, thread: &str, item_id: &str, delta: &str) {
        self.notify(
            "item/agentMessage/delta",
            json!({ "threadId": thread, "itemId": item_id, "delta": delta }),
        );
    }

    pub fn handle(&mut self, message: &Value) -> Answer {
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            // A client reply to one of our requests.
            let id = protocol::id_text(message.get("id").unwrap_or(&Value::Null));
            if let Some((thread, decision)) = self.server_requests.get_mut(&id) {
                *decision = Some(message.clone());
                let thread = thread.clone();
                self.notify(
                    "serverRequest/resolved",
                    json!({ "threadId": thread, "requestId": message["id"] }),
                );
            }
            return Answer::None;
        };
        self.calls.push(method.to_string());
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let thread_id = params
            .get("threadId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let missing = |id: &str| Answer::Error(-32600, format!("thread not found: {id}"), None);
        match method {
            "initialize" => {
                if std::mem::take(&mut self.fail_initialize) {
                    Answer::Error(-32603, "initialize failed".into(), None)
                } else {
                    Answer::Result(json!({ "userAgent": "fake/0.177.4" }))
                }
            }
            "initialized" => {
                self.initialized = true;
                Answer::None
            }
            "thread/start" => {
                match self.lose_next.take() {
                    Some(false) => return Answer::Drop,
                    Some(true) => self.drop_next_turn_start = true,
                    None => {}
                }
                let id = self.fresh_id("thr");
                self.threads.insert(id.clone(), FakeThread::default());
                let thread = Self::thread_json(&id, &self.threads[&id]);
                self.notify("thread/started", json!({ "thread": thread }));
                if std::mem::take(&mut self.fail_thread_start_ack) {
                    return Answer::Drop;
                }
                Answer::Result(json!({
                    "thread": thread, "model": "gpt-test", "modelProvider": "openai_chatgpt_plan",
                    "cwd": "/work", "approvalPolicy": "on-request", "approvalsReviewer": "user",
                    "sandbox": { "type": "workspaceWrite" },
                }))
            }
            "thread/name/set" => {
                let id = thread_id.unwrap_or_default();
                let Some(thread) = self.threads.get_mut(&id) else {
                    return missing(&id);
                };
                thread.name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if std::mem::take(&mut self.fail_name_set_ack) {
                    return Answer::Drop;
                }
                Answer::Result(json!({}))
            }
            "turn/start" => {
                let id = thread_id.unwrap_or_default();
                if !self.threads.contains_key(&id) {
                    return missing(&id);
                }
                if std::mem::take(&mut self.plan_limit_next_turn) {
                    return Answer::Error(
                        429,
                        "usage limit".into(),
                        Some(
                            json!({ "code": protocol::PLAN_LIMIT_CODE, "retryAfterSeconds": 600 }),
                        ),
                    );
                }
                let text = params
                    .pointer("/input/0/text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let turn_id = self.fresh_id("turn");
                if let Some(thread) = self.threads.get_mut(&id) {
                    thread.turns.push(FakeTurn {
                        id: turn_id.clone(),
                        status: "inProgress".into(),
                        error: None,
                    });
                }
                let turn = json!({ "id": turn_id, "status": "inProgress", "items": [] });
                self.notify("turn/started", json!({ "threadId": id, "turn": turn }));
                let item = self.user_item(&text);
                self.push_item(&id, &turn_id, item);
                if std::mem::take(&mut self.drop_next_turn_start) {
                    return Answer::Drop;
                }
                Answer::Result(json!({ "turn": turn }))
            }
            "turn/steer" => {
                let id = thread_id.unwrap_or_default();
                let expected = params.get("expectedTurnId").and_then(Value::as_str);
                let active = self.active_turn(&id);
                if active.is_none() || active.as_deref() != expected {
                    return Answer::Error(
                        -32600,
                        "expectedTurnId is not the active turn".into(),
                        None,
                    );
                }
                let turn_id = active.unwrap_or_default();
                let text = params
                    .pointer("/input/0/text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if let Some(thread) = self.threads.get_mut(&id) {
                    thread.steers.push(text.clone());
                }
                let item = self.user_item(&text);
                self.push_item(&id, &turn_id, item);
                Answer::Result(json!({ "turnId": turn_id }))
            }
            "turn/interrupt" => {
                let id = thread_id.unwrap_or_default();
                if !self.threads.contains_key(&id) {
                    return missing(&id);
                }
                self.end_turn(&id, "interrupted", None);
                Answer::Result(json!({}))
            }
            "thread/resume" => {
                let id = thread_id.unwrap_or_default();
                if self.fail_resume_threads.contains(&id) {
                    return Answer::Error(
                        -32600,
                        format!("no rollout found for thread id {id}"),
                        None,
                    );
                }
                match self.threads.get(&id) {
                    Some(thread) => Answer::Result(json!({
                        "thread": Self::thread_json(&id, thread), "model": "gpt-test",
                        "modelProvider": "openai_chatgpt_plan", "cwd": "/work",
                        "approvalPolicy": "on-request", "approvalsReviewer": "user",
                        "sandbox": { "type": "workspaceWrite" },
                    })),
                    None => {
                        Answer::Error(-32600, format!("no rollout found for thread id {id}"), None)
                    }
                }
            }
            "thread/items/list" => {
                let id = thread_id.unwrap_or_default();
                match self.threads.get(&id) {
                    Some(thread) => Answer::Result(json!({
                        "data": thread.items.iter().map(|(turn, item)| json!({
                            "turnId": turn, "item": item, "completedAtMs": 1,
                        })).collect::<Vec<_>>(),
                        "nextCursor": if self.repeat_item_cursor {
                            json!("next")
                        } else {
                            Value::Null
                        },
                    })),
                    None => missing(&id),
                }
            }
            "thread/list" => {
                let term = params
                    .get("searchTerm")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let data: Vec<Value> = self
                    .threads
                    .iter()
                    .filter(|(_, t)| {
                        !t.archived && t.name.as_deref().is_some_and(|n| n.contains(term))
                    })
                    .map(|(id, t)| Self::thread_json(id, t))
                    .collect();
                let next = if self.list_partial {
                    json!("more")
                } else {
                    Value::Null
                };
                Answer::Result(json!({ "data": data, "nextCursor": next }))
            }
            "thread/archive" => {
                let id = thread_id.unwrap_or_default();
                match self.threads.get_mut(&id) {
                    Some(thread) => {
                        thread.archived = true;
                        Answer::Result(json!({}))
                    }
                    None => missing(&id),
                }
            }
            other => Answer::Error(-32601, format!("unknown method {other}"), None),
        }
    }

    /// Remote view of a thread's worker state.
    pub fn remote_state(&self, thread: &str) -> Option<WorkerState> {
        let thread = self.threads.get(thread)?;
        Some(match thread.turns.last().map(|t| t.status.as_str()) {
            Some(status) => protocol::turn_end_state(status),
            None => WorkerState::Running,
        })
    }
}

/// Shared fake app-server.
#[derive(Clone, Default)]
pub struct FakeAppServer {
    inner: Arc<Mutex<Server>>,
}

impl FakeAppServer {
    pub fn lock(&self) -> MutexGuard<'_, Server> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Lose a launch response before thread creation (`false`) or after the
    /// thread is tagged and its first turn has started (`true`).
    pub fn lose_next_create(&self, created: bool) {
        self.lock().lose_next = Some(created);
    }

    pub fn lose_next_thread_start_ack(&self) {
        self.lock().fail_thread_start_ack = true;
    }

    pub fn lose_next_name_set_ack(&self) {
        self.lock().fail_name_set_ack = true;
    }

    pub fn fail_resume(&self, thread: &str) {
        self.lock().fail_resume_threads.insert(thread.to_string());
    }

    pub fn fail_next_initialize(&self) {
        self.lock().fail_initialize = true;
    }

    pub fn repeat_item_cursor(&self) {
        self.lock().repeat_item_cursor = true;
    }

    pub fn defer_next_steer(
        &self,
    ) -> (
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    ) {
        let (release, wait) = tokio::sync::oneshot::channel();
        let (started, started_rx) = tokio::sync::oneshot::channel();
        self.lock().deferred_steer = Some(wait);
        self.lock().steer_started = Some(started);
        (release, started_rx)
    }

    /// Drop every queued server message (the process died).
    pub fn crash(&self) {
        let mut server = self.lock();
        server.outbox.clear();
        server.server_requests.clear();
    }
}

/// [`Transport`] straight into a [`FakeAppServer`]; every message is encoded
/// to JSON text and parsed back, as on the wire.
pub struct FakeTransport {
    server: FakeAppServer,
}

impl FakeTransport {
    pub fn new(server: FakeAppServer) -> Self {
        Self { server }
    }

    fn exchange(&self, line: String) -> Answer {
        let message: Value = serde_json::from_str(&line).expect("client sent valid JSON");
        self.server.lock().handle(&message)
    }
}

impl Transport for FakeTransport {
    fn call<'a>(&'a self, method: &'a str, params: Value) -> RFuture<'a, Value> {
        Box::pin(async move {
            if method == "turn/steer" {
                let (wait, started) = {
                    let mut server = self.server.lock();
                    (server.deferred_steer.take(), server.steer_started.take())
                };
                if let Some(started) = started {
                    started
                        .send(())
                        .map_err(|()| RpcError::Transport("steer gate receiver closed".into()))?;
                }
                if let Some(wait) = wait {
                    wait.await
                        .map_err(|_| RpcError::Transport("steer gate sender closed".into()))?;
                }
            }
            let line = super::transport::request_line(&json!(1), method, &params);
            match self.exchange(line) {
                Answer::Result(value) => Ok(value),
                Answer::Error(code, message, data) => Err(RpcError::Remote {
                    code,
                    message,
                    data,
                }),
                Answer::Drop | Answer::None => Err(RpcError::Transport("connection reset".into())),
            }
        })
    }

    fn notify<'a>(&'a self, method: &'a str, params: Value) -> RFuture<'a, ()> {
        Box::pin(async move {
            self.exchange(notification_line(method, &params));
            Ok(())
        })
    }

    fn reply<'a>(&'a self, id: Value, outcome: Result<Value, (i64, String)>) -> RFuture<'a, ()> {
        Box::pin(async move {
            self.exchange(reply_line(&id, &outcome));
            Ok(())
        })
    }

    fn drain(&self) -> Vec<Incoming> {
        let messages: Vec<Value> = self.server.lock().outbox.drain(..).collect();
        messages
            .into_iter()
            .filter_map(|m| match parse_server_line(&m.to_string()) {
                Some(ServerLine::Incoming(incoming)) => Some(incoming),
                _ => None,
            })
            .collect()
    }
}

/// Serve the fake over a byte stream: read client lines, write responses and
/// queued server messages back as lines.
pub async fn serve_lines<R, W>(server: FakeAppServer, reader: R, mut writer: W)
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let (answer, queued) = {
            let mut s = server.lock();
            let answer = s.handle(&message);
            (answer, s.outbox.drain(..).collect::<Vec<_>>())
        };
        let mut out: Vec<String> = queued.iter().map(Value::to_string).collect();
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        match answer {
            Answer::Result(result) => out.push(json!({ "id": id, "result": result }).to_string()),
            Answer::Error(code, msg, data) => out.push(
                json!({ "id": id, "error": { "code": code, "message": msg, "data": data } })
                    .to_string(),
            ),
            Answer::Drop | Answer::None => {}
        }
        for line in out {
            if writer
                .write_all(format!("{line}\n").as_bytes())
                .await
                .is_err()
            {
                return;
            }
        }
        if writer.flush().await.is_err() {
            return;
        }
    }
}

/// Conformance subject: a provider over a fresh fake app-server.
pub struct AppServerSubject {
    pub server: FakeAppServer,
    pub provider: Arc<CodexAppServerProvider>,
}

impl AppServerSubject {
    pub fn new() -> Self {
        let server = FakeAppServer::default();
        let provider = Arc::new(CodexAppServerProvider::new(
            Arc::new(FakeTransport::new(server.clone())),
            ThreadSettings::default(),
        ));
        Self { server, provider }
    }
}

impl Subject for AppServerSubject {
    fn handle(&self) -> Arc<dyn WorkerProvider> {
        self.provider.clone()
    }

    fn plant_unrecorded(&self) -> ProviderRef {
        let mut server = self.server.lock();
        let id = format!("thr-planted-{}", server.threads.len());
        server.threads.insert(
            id.clone(),
            FakeThread {
                name: Some(format!("{THREAD_TAG_PREFIX}wk-someone-else")),
                ..FakeThread::default()
            },
        );
        ProviderRef(id)
    }

    fn lose_next_spawn_response(&self, created: bool) {
        self.server.lose_next_create(created);
    }

    fn set_inventory_complete(&self, complete: bool) {
        self.server.lock().list_partial = !complete;
    }

    fn script_approval(&self, worker: &ProviderRef, request_id: &str) {
        self.server
            .lock()
            .request_approval(&worker.0, json!(request_id));
    }

    fn replay_all_events(&self, replay: bool) {
        self.provider.set_replay_all(replay);
    }

    fn restrict_caps(&self, caps: WorkerCaps) -> bool {
        self.provider.set_caps(caps);
        true
    }

    fn finish(&self, worker: &ProviderRef) {
        self.server.lock().end_turn(&worker.0, "completed", None);
    }

    fn remote_state(&self, worker: &ProviderRef) -> Option<WorkerState> {
        self.server.lock().remote_state(&worker.0)
    }
}
