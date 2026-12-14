//! `codex-app-server` worker provider (THE-2899): an interactive Codex worker
//! driven over the app-server JSON-RPC on a thegn provider box, with the model
//! paid by the user's ChatGPT plan (Sign in with ChatGPT plan usage).
//!
//! One worker is one app-server thread. `spawn` is `thread/start`, then
//! `thread/name/set` (the ledger id is the idempotency tag `inventory` matches)
//! and `turn/start` with the prompt. `send` steers the active turn
//! (`turn/steer` with the `expectedTurnId` precondition) or starts the next
//! turn when the previous one was interrupted. `interrupt` is
//! `turn/interrupt`; approvals are the app-server's own approval requests,
//! answered with `accept` or `decline`. The transcript comes from
//! `item/completed` notifications and, after a reconnect, from
//! `thread/items/list`.
//!
//! State mapping: a turn that completes makes the worker `Completed`; a failed
//! turn makes it `Failed`; an interrupted turn leaves it `Running` and waiting
//! for the next message. A finished worker refuses `send` (the ledger state is
//! terminal); follow-up work is a new worker.
//!
//! Event ids are derived from app-server ids (`item:<id>`, `turn:<id>:<phase>`,
//! `approval:<connection generation>:<request id>`). Replay dedupes stable
//! history ids while a renewed process cannot reuse an old approval identity.
//!
//! The billing class is `Included`: the model is paid by the plan. The box
//! itself is metered compute and is accounted by its substrate.

pub mod launch;
pub mod protocol;
pub mod transport;

#[cfg(test)]
mod fake;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use thegn_core::worker::{BillingClass, ResultArtifact, WorkerCaps, WorkerSpec, WorkerState};

use self::protocol::{classify, id_text, method, str_at};
use self::transport::{Incoming, Transport};
use super::{
    CollectResult, EventKind, Inventory, InventoryEntry, PFuture, ProviderError, ProviderEvent,
    ProviderRef, SpawnRequest, WorkerProvider, WorkerStatus,
};

/// Provider id written to the ledger.
pub const PROVIDER: &str = "codex-app-server";

/// Thread-name prefix that tags a thread with its ledger id.
pub const THREAD_TAG_PREFIX: &str = "thegn-worker:";

/// Pages of `thread/list` read before an inventory is declared partial.
const MAX_LIST_PAGES: usize = 20;
const LIST_PAGE: u64 = 100;
/// Pages of `thread/items/list` read when rebuilding a transcript.
const MAX_ITEM_PAGES: usize = 50;
static CONNECTION_SEQUENCE: AtomicU64 = AtomicU64::new(1);

fn new_connection_generation() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{}:{now}:{}",
        std::process::id(),
        CONNECTION_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )
}

fn uri_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[(byte >> 4) as usize]));
            encoded.push(char::from(HEX[(byte & 0x0f) as usize]));
        }
    }
    encoded
}

/// Every capability this provider implements. Not claimed: bundle input,
/// branch output and egress control, which belong to the box substrate.
pub fn caps() -> WorkerCaps {
    WorkerCaps::SPAWN
        .union(WorkerCaps::STATUS)
        .union(WorkerCaps::CANCEL)
        .union(WorkerCaps::RESULTS)
        .union(WorkerCaps::SEND_MESSAGE)
        .union(WorkerCaps::EVENTS)
        .union(WorkerCaps::INTERRUPT)
        .union(WorkerCaps::APPROVE)
        .union(WorkerCaps::INVENTORY)
        .union(WorkerCaps::ARCHIVE)
}

/// Thread settings applied at `thread/start`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadSettings {
    /// Working directory on the box.
    pub cwd: Option<String>,
    /// Model provider id from the box config.
    pub model_provider: String,
    /// `AskForApproval` value; `on-request` routes approvals to thegn.
    pub approval_policy: String,
    /// `SandboxMode` value.
    pub sandbox: String,
}

impl Default for ThreadSettings {
    fn default() -> Self {
        Self {
            cwd: None,
            model_provider: launch::PLAN_PROVIDER_ID.into(),
            approval_policy: "on-request".into(),
            sandbox: "workspace-write".into(),
        }
    }
}

#[derive(Debug)]
struct Track {
    state: WorkerState,
    active_turn: Option<String>,
    log: Vec<ProviderEvent>,
    seen: HashSet<String>,
    delta_counts: HashMap<String, usize>,
}

impl Track {
    fn new(state: WorkerState) -> Self {
        Self {
            state,
            active_turn: None,
            log: Vec::new(),
            seen: HashSet::new(),
            delta_counts: HashMap::new(),
        }
    }

    fn push(&mut self, id: String, at_ms: i64, kind: EventKind) {
        if self.seen.insert(id.clone()) {
            self.log.push(ProviderEvent { id, at_ms, kind });
        }
    }

    /// Move to `next` when that is a legal transition, logging it once.
    fn transition(&mut self, id: String, at_ms: i64, next: WorkerState) {
        if self.state == next {
            return;
        }
        // A turn can finish before its `turn/started` was seen.
        if self.state == WorkerState::Starting && next == WorkerState::Completed {
            self.push(
                format!("{id}:running"),
                at_ms,
                EventKind::State(WorkerState::Running),
            );
            self.state = WorkerState::Running;
        }
        if self.state.can_transition_to(next) {
            self.state = next;
            self.push(id, at_ms, EventKind::State(next));
        }
    }
}

struct Approval {
    thread: String,
    rpc_id: Value,
    generation: String,
}

#[derive(Default)]
struct State {
    threads: HashMap<String, Track>,
    approvals: HashMap<String, Approval>,
    unavailable: HashMap<String, ProviderError>,
    #[cfg(test)]
    replay_all: bool,
}

/// The provider over one app-server connection.
pub struct CodexAppServerProvider {
    transport: RwLock<Connection>,
    settings: ThreadSettings,
    caps: Mutex<WorkerCaps>,
    state: Mutex<State>,
}

struct Connection {
    transport: Arc<dyn Transport>,
    generation: String,
}

struct ThreadHistory {
    items: Vec<(String, Option<i64>, EventKind)>,
    truncated: bool,
}

impl CodexAppServerProvider {
    /// Wrap an app-server connection. Call [`connect`](Self::connect) once
    /// before use.
    pub fn new(transport: Arc<dyn Transport>, settings: ThreadSettings) -> Self {
        Self {
            transport: RwLock::new(Connection {
                transport,
                generation: new_connection_generation(),
            }),
            settings,
            caps: Mutex::new(caps()),
            state: Mutex::new(State::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn transport(&self) -> Arc<dyn Transport> {
        self.transport
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .transport
            .clone()
    }

    fn connection(&self) -> (Arc<dyn Transport>, String) {
        let connection = self.transport.read().unwrap_or_else(|e| e.into_inner());
        (connection.transport.clone(), connection.generation.clone())
    }

    async fn call(&self, name: &str, params: Value) -> Result<Value, ProviderError> {
        self.transport().call(name, params).await.map_err(classify)
    }

    /// The `initialize` handshake.
    pub async fn connect(&self) -> Result<(), ProviderError> {
        self.call(
            method::INITIALIZE,
            protocol::initialize_params(env!("CARGO_PKG_VERSION")),
        )
        .await?;
        self.transport()
            .notify(method::INITIALIZED, json!({}))
            .await
            .map_err(classify)
    }

    /// Token renewal: switch to a freshly started app-server (new token in
    /// its environment), handshake, and `thread/resume` every live thread.
    /// Open approval requests died with the old process and are resolved in
    /// the log; the turn state is re-read from the resumed thread.
    pub async fn reconnect(&self, transport: Arc<dyn Transport>) -> Result<(), ProviderError> {
        transport
            .call(
                method::INITIALIZE,
                protocol::initialize_params(env!("CARGO_PKG_VERSION")),
            )
            .await
            .map_err(classify)?;
        transport
            .notify(method::INITIALIZED, json!({}))
            .await
            .map_err(classify)?;
        let generation = new_connection_generation();
        {
            let mut connection = self.transport.write().unwrap_or_else(|e| e.into_inner());
            *connection = Connection {
                transport,
                generation: generation.clone(),
            };
        }
        let live: Vec<String> = {
            let mut state = self.lock();
            let stale: Vec<(String, String)> = state
                .approvals
                .iter()
                .filter(|(_, approval)| approval.generation.as_str() != generation.as_str())
                .map(|(id, approval)| (id.clone(), approval.thread.clone()))
                .collect();
            let now = thegn_core::util::now_ms();
            for (request_id, thread) in stale {
                state.approvals.remove(&request_id);
                if let Some(track) = state.threads.get_mut(&thread) {
                    track.push(
                        format!("approval:{request_id}:resolved"),
                        now,
                        EventKind::ApprovalResolved { request_id },
                    );
                }
            }
            state
                .threads
                .iter()
                .filter(|(_, track)| !track.state.is_terminal())
                .map(|(id, _)| id.clone())
                .collect()
        };
        let mut first_error = None;
        for thread in live {
            match self.resume(&thread).await {
                Ok(()) => {
                    self.lock().unavailable.remove(&thread);
                }
                Err(error) => {
                    let unavailable = match &error {
                        ProviderError::NotFound => ProviderError::NotFound,
                        other => ProviderError::Transient(format!(
                            "resume after reconnect failed: {other}"
                        )),
                    };
                    self.lock().unavailable.insert(thread, unavailable);
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Fold everything the server sent since the last pump into the tracks,
    /// and refuse server requests the worker does not handle.
    async fn pump(&self) {
        let (transport, generation) = self.connection();
        let mut refusals = Vec::new();
        {
            let mut state = self.lock();
            for message in transport.drain() {
                if let Some(id) = fold(&mut state, message, &generation) {
                    refusals.push(id);
                }
            }
        }
        for id in refusals {
            let refused = transport
                .reply(
                    id,
                    Err((-32601, "not supported by the thegn worker".into())),
                )
                .await;
            if refused.is_err() {
                tracing::debug!("could not refuse an app-server request");
            }
        }
    }

    /// Load a thread this process has not tracked yet (thegn restarted, or
    /// the app-server was restarted): `thread/resume` re-subscribes and
    /// returns its turns; `thread/items/list` rebuilds the transcript.
    async fn ensure(&self, thread: &str) -> Result<(), ProviderError> {
        {
            let state = self.lock();
            if let Some(error) = state.unavailable.get(thread) {
                return Err(error.clone());
            }
            if let Some(track) = state.threads.get(thread) {
                if !track.state.is_terminal() && !self.transport().is_healthy() {
                    return Err(ProviderError::Transient(
                        "app-server connection is closed".into(),
                    ));
                }
                return Ok(());
            }
        }
        self.resume(thread).await
    }

    async fn resume(&self, thread: &str) -> Result<(), ProviderError> {
        let resumed = self
            .call(method::THREAD_RESUME, json!({ "threadId": thread }))
            .await?;
        let listed = resumed.get("thread").cloned().unwrap_or(Value::Null);
        let turns = listed
            .get("turns")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let history = self.thread_items(thread).await?;
        let now = thegn_core::util::now_ms();
        let mut state = self.lock();
        let track = state
            .threads
            .entry(thread.to_string())
            .or_insert_with(|| Track::new(WorkerState::Starting));
        track.active_turn = None;
        for turn in &turns {
            let Some(turn_id) = str_at(turn, "/id") else {
                continue;
            };
            track.transition(format!("turn:{turn_id}:started"), now, WorkerState::Running);
            match str_at(turn, "/status") {
                Some("inProgress") => track.active_turn = Some(turn_id.to_string()),
                Some(status) => {
                    track.transition(
                        format!("turn:{turn_id}:{status}"),
                        now,
                        protocol::turn_end_state(status),
                    );
                }
                None => {}
            }
        }
        if str_at(&listed, "/status/type") == Some("systemError") {
            track.transition(format!("thread:{thread}:error"), now, WorkerState::Failed);
        }
        for (item_id, at_ms, kind) in history.items {
            track.push(format!("item:{item_id}"), at_ms.unwrap_or(now), kind);
        }
        if history.truncated {
            track.push(
                format!("thread:{thread}:history-truncated"),
                now,
                EventKind::Output("transcript history truncated after 50 pages".into()),
            );
        }
        Ok(())
    }

    async fn thread_items(&self, thread: &str) -> Result<ThreadHistory, ProviderError> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        let mut truncated = false;
        for page_index in 0..MAX_ITEM_PAGES {
            let page = self
                .call(
                    method::THREAD_ITEMS_LIST,
                    json!({ "threadId": thread, "cursor": cursor, "limit": LIST_PAGE }),
                )
                .await?;
            for entry in page
                .get("data")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let item = entry.get("item").unwrap_or(&Value::Null);
                if let (Some(id), Some(kind)) = (str_at(item, "/id"), protocol::item_event(item)) {
                    let at = entry.get("completedAtMs").and_then(Value::as_i64);
                    out.push((id.to_string(), at, kind));
                }
            }
            cursor = str_at(&page, "/nextCursor").map(str::to_string);
            if cursor.is_none() {
                break;
            }
            if page_index + 1 == MAX_ITEM_PAGES {
                truncated = true;
            }
        }
        Ok(ThreadHistory {
            items: out,
            truncated,
        })
    }

    async fn start_turn(
        &self,
        thread: &str,
        text: &str,
        spec: Option<&WorkerSpec>,
    ) -> Result<(), ProviderError> {
        let mut params = json!({ "threadId": thread, "input": protocol::text_input(text) });
        if let Some(effort) = spec.and_then(|s| s.effort.as_deref()) {
            params["effort"] = json!(effort);
        }
        let started = self.call(method::TURN_START, params).await?;
        if let Some(turn) = str_at(&started, "/turn/id") {
            let now = thegn_core::util::now_ms();
            let mut state = self.lock();
            if let Some(track) = state.threads.get_mut(thread) {
                track.transition(format!("turn:{turn}:started"), now, WorkerState::Running);
                if !matches!(
                    str_at(&started, "/turn/status"),
                    Some("completed" | "failed" | "interrupted")
                ) {
                    track.active_turn = Some(turn.to_string());
                }
            }
        }
        Ok(())
    }

    fn snapshot(&self, thread: &str) -> Option<(WorkerState, Option<String>)> {
        self.lock()
            .threads
            .get(thread)
            .map(|t| (t.state, t.active_turn.clone()))
    }

    #[cfg(test)]
    fn set_replay_all(&self, replay: bool) {
        self.lock().replay_all = replay;
    }

    #[cfg(test)]
    fn set_caps(&self, caps: WorkerCaps) {
        *self.caps.lock().unwrap_or_else(|e| e.into_inner()) = caps;
    }
}

/// Fold one server message into the tracks. Returns the id of a server
/// request that must be refused.
fn fold(state: &mut State, message: Incoming, generation: &str) -> Option<Value> {
    let now = thegn_core::util::now_ms();
    match message {
        Incoming::Notification { method, params } => {
            let thread = str_at(&params, "/threadId")?.to_string();
            match method.as_str() {
                "item/agentMessage/delta" => {
                    let track = state.threads.get_mut(&thread)?;
                    let item_id = str_at(&params, "/itemId")?;
                    let delta = str_at(&params, "/delta")?;
                    let sequence = {
                        let sequence = track.delta_counts.entry(item_id.to_string()).or_default();
                        *sequence += 1;
                        *sequence
                    };
                    track.push(
                        format!("item:{item_id}:delta:{sequence}"),
                        now,
                        EventKind::Output(delta.to_string()),
                    );
                }
                method::TURN_STARTED => {
                    let track = state.threads.get_mut(&thread)?;
                    let turn = str_at(&params, "/turn/id")?;
                    track.active_turn = Some(turn.to_string());
                    track.transition(format!("turn:{turn}:started"), now, WorkerState::Running);
                }
                method::ITEM_COMPLETED => {
                    let track = state.threads.get_mut(&thread)?;
                    let item = params.get("item")?;
                    let id = str_at(item, "/id")?;
                    let kind = protocol::item_event(item)?;
                    let at = params
                        .get("completedAtMs")
                        .and_then(Value::as_i64)
                        .unwrap_or(now);
                    track.push(format!("item:{id}"), at, kind);
                }
                method::TURN_COMPLETED => {
                    let track = state.threads.get_mut(&thread)?;
                    let turn = str_at(&params, "/turn/id")?;
                    let status = str_at(&params, "/turn/status").unwrap_or("completed");
                    if track.active_turn.as_deref() == Some(turn) {
                        track.active_turn = None;
                    }
                    if let Some(error) = params.pointer("/turn/error").filter(|e| !e.is_null()) {
                        let note = if protocol::is_plan_limit(error) {
                            format!(
                                "plan usage limit reached ({}); the per-app weekly cap is set by the user",
                                protocol::PLAN_LIMIT_CODE
                            )
                        } else {
                            str_at(error, "/message")
                                .unwrap_or("turn failed")
                                .to_string()
                        };
                        track.push(format!("turn:{turn}:error"), now, EventKind::Output(note));
                    }
                    if status == "interrupted" {
                        track.push(
                            format!("turn:{turn}:interrupted"),
                            now,
                            EventKind::Output("turn interrupted".into()),
                        );
                    }
                    track.transition(
                        format!("turn:{turn}:{status}"),
                        now,
                        protocol::turn_end_state(status),
                    );
                }
                method::SERVER_REQUEST_RESOLVED => {
                    let request_id = format!("{generation}:{}", id_text(params.get("requestId")?));
                    state.approvals.remove(&request_id);
                    let track = state.threads.get_mut(&thread)?;
                    track.push(
                        format!("approval:{request_id}:resolved"),
                        now,
                        EventKind::ApprovalResolved { request_id },
                    );
                }
                method::THREAD_STATUS_CHANGED
                    if str_at(&params, "/status/type") == Some("systemError") =>
                {
                    let track = state.threads.get_mut(&thread)?;
                    track.transition(format!("thread:{thread}:error"), now, WorkerState::Failed);
                }
                _ => {}
            }
            None
        }
        Incoming::Request { id, method, params } => {
            let thread = str_at(&params, "/threadId").map(str::to_string);
            let tracked = thread
                .as_ref()
                .is_some_and(|t| state.threads.contains_key(t));
            if !protocol::is_approval(&method) || !tracked {
                return Some(id);
            }
            let thread = thread?;
            let request_id = format!("{generation}:{}", id_text(&id));
            let summary = protocol::approval_summary(&method, &params);
            state.approvals.insert(
                request_id.clone(),
                Approval {
                    thread: thread.clone(),
                    rpc_id: id,
                    generation: generation.to_string(),
                },
            );
            let track = state.threads.get_mut(&thread)?;
            track.push(
                format!("approval:{request_id}"),
                now,
                EventKind::ApprovalRequested {
                    request_id,
                    command: summary,
                },
            );
            None
        }
    }
}

impl WorkerProvider for CodexAppServerProvider {
    fn provider(&self) -> &str {
        PROVIDER
    }

    fn caps(&self) -> WorkerCaps {
        *self.caps.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn billing_class(&self) -> BillingClass {
        BillingClass::Included
    }

    fn preflight<'a>(&'a self, spec: &'a WorkerSpec) -> PFuture<'a, ()> {
        Box::pin(async move {
            if spec.prompt.trim().is_empty() {
                return Err(ProviderError::Refused("empty prompt".into()));
            }
            if spec.billing != BillingClass::Included {
                return Err(ProviderError::Refused(
                    "codex-app-server workers bill the ChatGPT plan (included)".into(),
                ));
            }
            Ok(())
        })
    }

    fn spawn<'a>(&'a self, request: &'a SpawnRequest) -> PFuture<'a, ProviderRef> {
        Box::pin(async move {
            let mut params = json!({
                "modelProvider": self.settings.model_provider,
                "approvalPolicy": self.settings.approval_policy,
                "sandbox": self.settings.sandbox,
                "ephemeral": false,
            });
            if let Some(cwd) = &self.settings.cwd {
                params["cwd"] = json!(cwd);
            }
            if let Some(model) = &request.spec.model {
                params["model"] = json!(model);
            }
            let started = self.call(method::THREAD_START, params).await?;
            let thread = str_at(&started, "/thread/id")
                .ok_or_else(|| ProviderError::Failed("thread/start returned no thread id".into()))?
                .to_string();
            self.lock()
                .threads
                .entry(thread.clone())
                .or_insert_with(|| Track::new(WorkerState::Starting));
            // Tag before any work starts. Inventory adopts the thread only
            // after a turn exists, so an empty partial launch is never adopted.
            let tag = format!("{THREAD_TAG_PREFIX}{}", request.worker_id);
            match self
                .call(
                    method::THREAD_NAME_SET,
                    json!({ "threadId": thread, "name": tag }),
                )
                .await
            {
                Ok(_) => {}
                Err(error @ ProviderError::Transient(_)) => {
                    let resumed = self
                        .call(method::THREAD_RESUME, json!({ "threadId": thread }))
                        .await?;
                    if str_at(&resumed, "/thread/name") != Some(tag.as_str()) {
                        return Err(error);
                    }
                }
                Err(error) => return Err(error),
            }
            self.start_turn(&thread, &request.spec.prompt, Some(&request.spec))
                .await?;
            self.pump().await;
            Ok(ProviderRef(thread))
        })
    }

    fn status<'a>(&'a self, worker: &'a ProviderRef) -> PFuture<'a, WorkerStatus> {
        Box::pin(async move {
            self.pump().await;
            self.ensure(&worker.0).await?;
            let (state, active) = self.snapshot(&worker.0).ok_or(ProviderError::NotFound)?;
            Ok(WorkerStatus {
                state,
                cost_usd: None,
                message: active.map(|turn| format!("turn {turn} in progress")),
            })
        })
    }

    fn events<'a>(
        &'a self,
        worker: &'a ProviderRef,
        since: Option<&'a str>,
    ) -> PFuture<'a, Vec<ProviderEvent>> {
        Box::pin(async move {
            self.pump().await;
            self.ensure(&worker.0).await?;
            let state = self.lock();
            #[cfg(test)]
            let replay = state.replay_all;
            #[cfg(not(test))]
            let replay = false;
            let track = state
                .threads
                .get(&worker.0)
                .ok_or(ProviderError::NotFound)?;
            let start = match since {
                Some(id) if !replay => track
                    .log
                    .iter()
                    .position(|e| e.id == id)
                    .map_or(0, |i| i + 1),
                _ => 0,
            };
            Ok(track.log[start..].to_vec())
        })
    }

    fn send<'a>(&'a self, worker: &'a ProviderRef, message: &'a str) -> PFuture<'a, ()> {
        Box::pin(async move {
            self.pump().await;
            self.ensure(&worker.0).await?;
            let (state, active) = self.snapshot(&worker.0).ok_or(ProviderError::NotFound)?;
            if state.is_terminal() {
                return Err(ProviderError::Refused(
                    "the worker has finished; start a new worker for follow-up work".into(),
                ));
            }
            if let Some(turn) = active {
                let steered = self
                    .call(
                        method::TURN_STEER,
                        json!({
                            "threadId": worker.0,
                            "expectedTurnId": turn,
                            "input": protocol::text_input(message),
                        }),
                    )
                    .await;
                match steered {
                    Ok(_) => {}
                    // The turn ended between our view and the steer: start
                    // the next turn instead.
                    Err(ProviderError::Refused(_)) => {
                        self.pump().await;
                        let Some((state, active)) = self.snapshot(&worker.0) else {
                            return Err(ProviderError::NotFound);
                        };
                        if state.is_terminal() {
                            return Err(ProviderError::Refused(
                                "the worker finished while steering was in flight".into(),
                            ));
                        }
                        if active.is_some() {
                            return Err(ProviderError::Refused(
                                "the active turn does not accept steering".into(),
                            ));
                        }
                        self.start_turn(&worker.0, message, None).await?;
                    }
                    Err(error) => return Err(error),
                }
            } else {
                self.start_turn(&worker.0, message, None).await?;
            }
            self.pump().await;
            Ok(())
        })
    }

    fn interrupt<'a>(&'a self, worker: &'a ProviderRef) -> PFuture<'a, ()> {
        Box::pin(async move {
            self.pump().await;
            self.ensure(&worker.0).await?;
            let (_, active) = self.snapshot(&worker.0).ok_or(ProviderError::NotFound)?;
            if let Some(turn) = active {
                self.call(
                    method::TURN_INTERRUPT,
                    json!({ "threadId": worker.0, "turnId": turn }),
                )
                .await?;
            }
            self.pump().await;
            Ok(())
        })
    }

    fn approve<'a>(
        &'a self,
        worker: &'a ProviderRef,
        request_id: &'a str,
        allow: bool,
    ) -> PFuture<'a, ()> {
        Box::pin(async move {
            self.pump().await;
            let (rpc_id, approval_generation) = {
                let state = self.lock();
                match state.approvals.get(request_id) {
                    Some(approval) if approval.thread == worker.0 => {
                        (approval.rpc_id.clone(), approval.generation.clone())
                    }
                    _ => return Err(ProviderError::NotFound),
                }
            };
            let (transport, generation) = self.connection();
            if generation != approval_generation {
                return Err(ProviderError::NotFound);
            }
            transport
                .reply(rpc_id, Ok(protocol::approval_reply(allow)))
                .await
                .map_err(classify)?;
            {
                let mut state = self.lock();
                state.approvals.remove(request_id);
                if let Some(track) = state.threads.get_mut(&worker.0) {
                    track.push(
                        format!("approval:{request_id}:resolved"),
                        thegn_core::util::now_ms(),
                        EventKind::ApprovalResolved {
                            request_id: request_id.to_string(),
                        },
                    );
                }
            }
            self.pump().await;
            Ok(())
        })
    }

    fn cancel<'a>(&'a self, worker: &'a ProviderRef) -> PFuture<'a, ()> {
        Box::pin(async move {
            self.pump().await;
            self.ensure(&worker.0).await?;
            let (state, active) = self.snapshot(&worker.0).ok_or(ProviderError::NotFound)?;
            if state.is_terminal() {
                return Ok(());
            }
            let open: Vec<(String, Value)> = self
                .lock()
                .approvals
                .iter()
                .filter(|(_, a)| a.thread == worker.0)
                .map(|(id, a)| (id.clone(), a.rpc_id.clone()))
                .collect();
            for (_, rpc_id) in &open {
                self.transport()
                    .reply(rpc_id.clone(), Ok(protocol::approval_reply(false)))
                    .await
                    .map_err(classify)?;
            }
            if let Some(turn) = active {
                match self
                    .call(
                        method::TURN_INTERRUPT,
                        json!({ "threadId": worker.0, "turnId": turn }),
                    )
                    .await
                {
                    Ok(_) | Err(ProviderError::NotFound) => {}
                    Err(error) => return Err(error),
                }
            }
            let now = thegn_core::util::now_ms();
            let mut guard = self.lock();
            for (request_id, _) in open {
                guard.approvals.remove(&request_id);
                if let Some(track) = guard.threads.get_mut(&worker.0) {
                    track.push(
                        format!("approval:{request_id}:resolved"),
                        now,
                        EventKind::ApprovalResolved { request_id },
                    );
                }
            }
            if let Some(track) = guard.threads.get_mut(&worker.0) {
                track.active_turn = None;
                track.transition(
                    format!("thread:{}:cancelled", worker.0),
                    now,
                    WorkerState::Cancelled,
                );
            }
            Ok(())
        })
    }

    fn collect<'a>(&'a self, worker: &'a ProviderRef) -> PFuture<'a, CollectResult> {
        Box::pin(async move {
            self.pump().await;
            self.ensure(&worker.0).await?;
            let (state, _) = self.snapshot(&worker.0).ok_or(ProviderError::NotFound)?;
            if state != WorkerState::Completed {
                return Err(ProviderError::Refused("worker has no result".into()));
            }
            let history = self.thread_items(&worker.0).await?;
            let messages: Vec<String> = history
                .items
                .into_iter()
                .filter_map(|(_, _, kind)| match kind {
                    EventKind::Output(text) => Some(text),
                    _ => None,
                })
                .collect();
            let document = json!({
                "thread_id": worker.0,
                "messages": messages,
                "truncated": history.truncated,
            })
            .to_string();
            Ok(CollectResult {
                artifacts: vec![ResultArtifact {
                    name: "transcript".into(),
                    media_type: "application/json".into(),
                    uri: format!("data:application/json,{}", uri_component(&document)),
                }],
                bundle: None,
            })
        })
    }

    fn inventory(&self) -> PFuture<'_, Inventory> {
        Box::pin(async move {
            self.pump().await;
            let mut entries = Vec::new();
            let mut cursor: Option<String> = None;
            let mut complete = false;
            for _ in 0..MAX_LIST_PAGES {
                let page = self
                    .call(
                        method::THREAD_LIST,
                        json!({
                            "searchTerm": THREAD_TAG_PREFIX,
                            "cursor": cursor,
                            "limit": LIST_PAGE,
                        }),
                    )
                    .await?;
                for thread in page
                    .get("data")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let (Some(id), Some(name)) = (str_at(thread, "/id"), str_at(thread, "/name"))
                    else {
                        continue;
                    };
                    let Some(token) = name.strip_prefix(THREAD_TAG_PREFIX) else {
                        continue;
                    };
                    let has_turns = thread
                        .get("turns")
                        .and_then(Value::as_array)
                        .is_some_and(|turns| !turns.is_empty());
                    if !has_turns {
                        continue;
                    }
                    let state = self
                        .snapshot(id)
                        .map_or_else(|| protocol::listed_thread_state(thread), |(s, _)| s);
                    entries.push(InventoryEntry {
                        provider_ref: ProviderRef(id.to_string()),
                        token: Some(token.to_string()),
                        state,
                    });
                }
                cursor = str_at(&page, "/nextCursor").map(str::to_string);
                if cursor.is_none() {
                    complete = true;
                    break;
                }
            }
            Ok(Inventory { entries, complete })
        })
    }

    fn archive<'a>(&'a self, worker: &'a ProviderRef) -> PFuture<'a, ()> {
        Box::pin(async move {
            self.call(method::THREAD_ARCHIVE, json!({ "threadId": worker.0 }))
                .await?;
            Ok(())
        })
    }
}
