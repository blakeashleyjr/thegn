//! A hermetic, in-process fake of the Managed Agents API (axum on loopback).
//!
//! It keeps environments, versioned agents, sessions, event histories and
//! files in memory, and lets a test script each SSE connection (events,
//! heartbeats, pauses, drops), inject one-shot failures (429 with
//! `retry-after`, credit balance, auth, budget, any status) and inspect every
//! request it received. The listener is bound before `start` returns, so the
//! fake accepts connections immediately.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::Credential;
use super::client::ManagedClient;

/// One step of a scripted SSE connection.
#[derive(Debug, Clone)]
pub enum StreamStep {
    /// Send an event frame (`event:` from its `type`).
    Emit(Value),
    /// Send raw bytes (comments, split frames).
    Raw(String),
    Pause(Duration),
    /// Wait until the test has observed the preceding live event.
    WaitFor(Arc<tokio::sync::Notify>),
    /// Abort the connection mid-body.
    Abort,
    /// Keep the connection open without sending anything more.
    Hold,
}

/// A one-shot failure for the next matching request.
#[derive(Debug, Clone)]
pub enum Failure {
    RateLimited {
        retry_after: Option<String>,
    },
    CreditTooLow,
    Unauthorized,
    BudgetReached,
    Status {
        status: u16,
        kind: &'static str,
        message: String,
    },
    /// Hold the request handler before returning headers.
    Stall(Duration),
    /// Return a redirect to an alternate authority.
    Redirect(String),
}

#[derive(Clone)]
pub struct Recorded {
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl Recorded {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

impl std::fmt::Debug for Recorded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recorded")
            .field("method", &self.method)
            .field("path", &self.path)
            .field("query", &self.query)
            .field("headers", &"<redacted>")
            .field("body", &self.body)
            .finish()
    }
}

#[derive(Default)]
struct Inner {
    requests: Vec<Recorded>,
    failures: VecDeque<(String, String, Failure)>,
    environments: BTreeMap<String, Value>,
    /// Every version, oldest first.
    agents: BTreeMap<String, Vec<Value>>,
    sessions: BTreeMap<String, Value>,
    /// GitHub tokens by session resource id; never echoed in a response.
    resource_tokens: HashMap<String, String>,
    files: BTreeMap<String, (Value, Vec<u8>)>,
    history: HashMap<String, Vec<Value>>,
    event_pages: HashMap<String, VecDeque<Value>>,
    streams: HashMap<String, VecDeque<Vec<StreamStep>>>,
    send_signals: HashMap<String, Arc<tokio::sync::Notify>>,
    next: u64,
}

impl Inner {
    fn id(&mut self, prefix: &str) -> String {
        self.next += 1;
        format!("{prefix}_{:04}", self.next)
    }
}

type Shared = Arc<Mutex<Inner>>;

pub struct FakeApi {
    base: String,
    inner: Shared,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeApi {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FakeApi {
    pub async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake managed-agents API");
        let addr = listener.local_addr().expect("fake address");
        let inner: Shared = Arc::default();
        let app = axum::Router::new()
            .fallback(handle)
            .with_state(Arc::clone(&inner));
        let task = tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, app).await {
                tracing::debug!(error = %error, "fake managed-agents API stopped");
            }
        });
        Self {
            base: format!("http://{addr}"),
            inner,
            task,
        }
    }

    /// A client for this fake that ignores ambient proxy settings.
    pub fn client(&self, credential: Credential) -> ManagedClient {
        let http = crate::reqwest_client_builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(20))
            .build()
            .expect("test http client");
        ManagedClient::new_with_http_client(&self.base, credential, http).expect("fake client")
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Fail the next request whose method matches and whose path starts with
    /// `path_prefix`.
    pub fn fail_next(&self, method: &str, path_prefix: &str, failure: Failure) {
        self.lock()
            .failures
            .push_back((method.to_string(), path_prefix.to_string(), failure));
    }

    /// Replace a session's persisted event history.
    pub fn set_history(&self, session: &str, events: Vec<Value>) {
        self.lock().history.insert(session.to_string(), events);
    }

    /// Script exact paginated event-list responses for cursor edge cases.
    pub fn script_event_pages(&self, session: &str, pages: Vec<Value>) {
        self.lock()
            .event_pages
            .insert(session.to_string(), pages.into());
    }

    /// Return a signal that the next successful send to this session will
    /// wake, for a stream script that should emit only after the send.
    pub fn signal_next_send(&self, session: &str) -> Arc<tokio::sync::Notify> {
        let signal = Arc::new(tokio::sync::Notify::new());
        self.lock()
            .send_signals
            .insert(session.to_string(), Arc::clone(&signal));
        signal
    }

    /// Queue the script of the next SSE connection to `session`. A connection
    /// with no script left only holds.
    pub fn script_stream(&self, session: &str, steps: Vec<StreamStep>) {
        self.lock()
            .streams
            .entry(session.to_string())
            .or_default()
            .push_back(steps);
    }

    /// Add a file scoped to `scope_id` (as if the agent wrote an output).
    pub fn add_scoped_file(&self, scope_id: &str, filename: &str, bytes: &[u8]) -> String {
        let mut inner = self.lock();
        let id = inner.id("file");
        let meta = json!({
            "id": id, "type": "file", "filename": filename,
            "size_bytes": bytes.len(), "mime_type": "text/plain",
            "scope_id": scope_id, "downloadable": true
        });
        inner.files.insert(id.clone(), (meta, bytes.to_vec()));
        id
    }

    /// The GitHub token currently held for a session resource.
    pub fn resource_token(&self, resource_id: &str) -> Option<String> {
        self.lock().resource_tokens.get(resource_id).cloned()
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.lock().requests.clone()
    }

    pub fn count(&self, method: &str, path: &str) -> usize {
        self.lock()
            .requests
            .iter()
            .filter(|r| r.method == method && r.path == path)
            .count()
    }
}

fn error(status: u16, kind: &str, message: &str) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        axum::Json(json!({
            "type": "error",
            "error": {"type": kind, "message": message},
            "request_id": "req_fake"
        })),
    )
        .into_response()
}

fn failure_response(failure: Failure) -> Response {
    match failure {
        Failure::RateLimited { retry_after } => {
            let mut resp = error(429, "rate_limit_error", "Too many requests");
            if let Some(after) = retry_after
                && let Ok(v) = after.parse()
            {
                resp.headers_mut().insert("retry-after", v);
            }
            resp
        }
        Failure::CreditTooLow => error(
            400,
            "invalid_request_error",
            "Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits.",
        ),
        Failure::Unauthorized => error(401, "authentication_error", "invalid x-api-key"),
        Failure::BudgetReached => (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({
                "type": "error",
                "error": {
                    "type": "invalid_request_error",
                    "message": "The session is paused at its budget; only settle events are accepted.",
                    "details": {"error_code": "budget_reached"}
                }
            })),
        )
            .into_response(),
        Failure::Status {
            status,
            kind,
            message,
        } => error(status, kind, &message),
        Failure::Stall(_) => error(500, "api_error", "unreachable stall fallback"),
        Failure::Redirect(location) => Response::builder()
            .status(StatusCode::FOUND)
            .header("location", location)
            .body(Body::empty())
            .unwrap_or_else(|_| error(500, "api_error", "fake redirect")),
    }
}

fn not_found() -> Response {
    error(404, "not_found_error", "resource not found")
}

fn ok(v: Value) -> Response {
    axum::Json(v).into_response()
}

fn query_map(query: &str) -> HashMap<String, String> {
    url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect()
}

fn paginate(items: Vec<Value>, q: &HashMap<String, String>) -> Value {
    let limit: usize = q.get("limit").and_then(|l| l.parse().ok()).unwrap_or(20);
    let start: usize = q.get("page").and_then(|p| p.parse().ok()).unwrap_or(0);
    let end = (start + limit.max(1)).min(items.len());
    let data: Vec<Value> = items
        .get(start..end)
        .map(<[Value]>::to_vec)
        .unwrap_or_default();
    let next = (end < items.len()).then(|| end.to_string());
    json!({"data": data, "next_page": next})
}

fn merge(target: &mut Value, patch: &Value) {
    if let (Some(t), Some(p)) = (target.as_object_mut(), patch.as_object()) {
        for (k, v) in p {
            t.insert(k.clone(), v.clone());
        }
    }
}

async fn handle(
    State(inner): State<Shared>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri.path().to_string();
    let query = uri.query().unwrap_or_default().to_string();
    // Record the request and take any injected failure under a lock that is
    // released before a stall awaits: a held std MutexGuard is not Send.
    let failure = {
        let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.requests.push(Recorded {
            method: method.to_string(),
            path: path.clone(),
            query: query.clone(),
            headers: headers
                .iter()
                .filter_map(|(k, v)| v.to_str().ok().map(|v| (k.to_string(), v.to_string())))
                .collect(),
            body: body.to_vec(),
        });
        guard
            .failures
            .iter()
            .position(|(m, p, _)| *m == method.as_str() && path.starts_with(p.as_str()))
            .and_then(|pos| guard.failures.remove(pos))
            .map(|(_, _, failure)| failure)
    };
    if let Some(failure) = failure {
        return match failure {
            Failure::Stall(delay) => {
                tokio::time::sleep(delay).await;
                error(500, "api_error", "fake handshake stall elapsed")
            }
            other => failure_response(other),
        };
    }
    let mut guard = inner.lock().unwrap_or_else(|e| e.into_inner());
    let q = query_map(&query);
    let json_body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let inner = &mut *guard;
    match (method.as_str(), segments.as_slice()) {
        ("POST", ["v1", "environments"]) => {
            let id = inner.id("env");
            let mut env = json_body;
            merge(
                &mut env,
                &json!({"id": id, "type": "environment", "archived_at": null}),
            );
            inner.environments.insert(id, env.clone());
            ok(env)
        }
        ("GET", ["v1", "environments"]) => {
            ok(paginate(inner.environments.values().cloned().collect(), &q))
        }
        ("GET", ["v1", "environments", id]) => match inner.environments.get(*id) {
            Some(env) => ok(env.clone()),
            None => not_found(),
        },
        ("POST", ["v1", "environments", id]) => match inner.environments.get_mut(*id) {
            Some(env) => {
                merge(env, &json_body);
                ok(env.clone())
            }
            None => not_found(),
        },
        ("POST", ["v1", "agents"]) => {
            let id = inner.id("agent");
            let mut agent = json_body;
            merge(
                &mut agent,
                &json!({"id": id, "type": "agent", "version": 1}),
            );
            inner.agents.insert(id, vec![agent.clone()]);
            ok(agent)
        }
        ("GET", ["v1", "agents", id]) => {
            let Some(versions) = inner.agents.get(*id) else {
                return not_found();
            };
            let found = match q.get("version").and_then(|v| v.parse::<u64>().ok()) {
                Some(v) => versions.iter().find(|a| a["version"] == json!(v)),
                None => versions.last(),
            };
            found.cloned().map_or_else(not_found, ok)
        }
        ("POST", ["v1", "agents", id]) => {
            let Some(versions) = inner.agents.get_mut(*id) else {
                return not_found();
            };
            let mut next = versions.last().cloned().unwrap_or(Value::Null);
            let current = next["version"].as_u64().unwrap_or(1);
            if let Some(expected) = json_body.get("version").and_then(Value::as_u64)
                && expected != current
            {
                return error(409, "conflict_error", "agent version is stale");
            }
            merge(&mut next, &json_body);
            next["version"] = json!(current + 1);
            versions.push(next.clone());
            ok(next)
        }
        ("POST", ["v1", "sessions"]) => {
            let agent_id = match &json_body["agent"] {
                Value::String(s) => s.clone(),
                other => other["id"].as_str().unwrap_or_default().to_string(),
            };
            let Some(agent) = inner.agents.get(&agent_id).and_then(|v| v.last()).cloned() else {
                return not_found();
            };
            let env = json_body["environment_id"].as_str().unwrap_or_default();
            if !inner.environments.contains_key(env) {
                return not_found();
            }
            let version = json_body["agent"]["version"]
                .as_u64()
                .or_else(|| agent["version"].as_u64());
            let id = inner.id("sesn");
            let mut session = json_body.clone();
            merge(
                &mut session,
                &json!({
                    "id": id, "type": "session", "status": "idle",
                    "agent": {"type": "agent", "id": agent_id, "version": version},
                    "archived_at": null,
                }),
            );
            if let Some(obj) = session.as_object_mut() {
                obj.remove("initial_events");
            }
            for resource in session["resources"].as_array_mut().into_iter().flatten() {
                let resource_id = inner.id("sesrsc");
                if let Some(obj) = resource.as_object_mut() {
                    if let Some(Value::String(token)) = obj.remove("authorization_token") {
                        inner.resource_tokens.insert(resource_id.clone(), token);
                    }
                    obj.insert("id".into(), json!(resource_id));
                }
            }
            let mut history = Vec::new();
            for event in json_body["initial_events"].as_array().into_iter().flatten() {
                let mut event = event.clone();
                event["id"] = json!(inner.id("sevt"));
                history.push(event);
            }
            inner.history.insert(id.clone(), history);
            inner.sessions.insert(id, session.clone());
            ok(session)
        }
        ("GET", ["v1", "sessions"]) => {
            let items: Vec<Value> = inner
                .sessions
                .values()
                .filter(|s| {
                    q.get("agent_id")
                        .is_none_or(|a| s["agent"]["id"].as_str() == Some(a.as_str()))
                })
                .cloned()
                .collect();
            ok(paginate(items, &q))
        }
        ("GET", ["v1", "sessions", id]) => match inner.sessions.get(*id) {
            Some(s) => ok(s.clone()),
            None => not_found(),
        },
        ("POST", ["v1", "sessions", id]) => match inner.sessions.get_mut(*id) {
            Some(s) => {
                merge(s, &json_body);
                ok(s.clone())
            }
            None => not_found(),
        },
        ("DELETE", ["v1", "sessions", id]) => match inner.sessions.remove(*id) {
            Some(_) => ok(json!({"id": id, "type": "session_deleted"})),
            None => not_found(),
        },
        ("POST", ["v1", "sessions", id, "resources", resource_id]) => {
            let Some(resource) = inner.sessions.get(*id).and_then(|s| {
                s["resources"]
                    .as_array()?
                    .iter()
                    .find(|r| r["id"].as_str() == Some(resource_id))
            }) else {
                return not_found();
            };
            let Some(token) = json_body["authorization_token"].as_str() else {
                return error(
                    400,
                    "invalid_request_error",
                    "authorization_token is required",
                );
            };
            inner
                .resource_tokens
                .insert((*resource_id).to_string(), token.to_string());
            ok(resource.clone())
        }
        ("POST", ["v1", "sessions", id, "archive"]) => match inner.sessions.get_mut(*id) {
            Some(s) => {
                s["archived_at"] = json!("2026-12-13T00:00:00Z");
                ok(s.clone())
            }
            None => not_found(),
        },
        ("POST", ["v1", "sessions", id, "events"]) => {
            if !inner.sessions.contains_key(*id) {
                return not_found();
            }
            let mut echoed = Vec::new();
            for event in json_body["events"].as_array().into_iter().flatten() {
                let mut event = event.clone();
                event["id"] = json!(inner.id("sevt"));
                event["processed_at"] = Value::Null;
                echoed.push(event);
            }
            inner
                .history
                .entry((*id).to_string())
                .or_default()
                .extend(echoed.iter().cloned());
            if let Some(signal) = inner.send_signals.remove(*id) {
                signal.notify_one();
            }
            ok(json!({ "data": echoed }))
        }
        ("GET", ["v1", "sessions", id, "events"]) => {
            if let Some(page) = inner.event_pages.get_mut(*id).and_then(VecDeque::pop_front) {
                return ok(page);
            }
            let items = inner.history.get(*id).cloned().unwrap_or_default();
            ok(paginate(items, &q))
        }
        ("GET", ["v1", "sessions", id, "events", "stream"]) => {
            let steps = inner
                .streams
                .get_mut(*id)
                .and_then(VecDeque::pop_front)
                .unwrap_or_else(|| vec![StreamStep::Hold]);
            drop(guard);
            sse_response(steps)
        }
        ("POST", ["v1", "files"]) => {
            let content_type = headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            let Some((filename, mime, bytes)) = parse_multipart(content_type, &body) else {
                return error(
                    400,
                    "invalid_request_error",
                    "expected a multipart file part",
                );
            };
            let id = inner.id("file");
            let meta = json!({
                "id": id, "type": "file", "filename": filename,
                "size_bytes": bytes.len(), "mime_type": mime, "downloadable": false
            });
            inner.files.insert(id, (meta.clone(), bytes));
            ok(meta)
        }
        ("GET", ["v1", "files"]) => {
            let data: Vec<Value> = inner
                .files
                .values()
                .map(|(m, _)| m)
                .filter(|m| {
                    q.get("scope_id")
                        .is_none_or(|s| m["scope_id"].as_str() == Some(s.as_str()))
                })
                .cloned()
                .collect();
            let mut file_query = q.clone();
            file_query
                .entry("limit".to_string())
                .or_insert_with(|| "1".to_string());
            ok(paginate(data, &file_query))
        }
        ("GET", ["v1", "files", id, "content"]) => match inner.files.get(*id) {
            Some((meta, _)) if meta["downloadable"] == false => {
                error(400, "invalid_request_error", "file is not downloadable")
            }
            Some((_, bytes)) => Response::new(Body::from(bytes.clone())),
            None => not_found(),
        },
        _ => not_found(),
    }
}

fn sse_response(steps: Vec<StreamStep>) -> Response {
    let stream = futures_util::stream::unfold(steps.into_iter(), |mut it| async move {
        loop {
            match it.next()? {
                StreamStep::Emit(v) => {
                    let kind = v["type"].as_str().unwrap_or("message").to_string();
                    let frame = format!("event: {kind}\ndata: {v}\n\n");
                    return Some((Ok::<Bytes, std::io::Error>(Bytes::from(frame)), it));
                }
                StreamStep::Raw(s) => return Some((Ok(Bytes::from(s)), it)),
                StreamStep::Pause(d) => tokio::time::sleep(d).await,
                StreamStep::WaitFor(signal) => signal.notified().await,
                StreamStep::Abort => {
                    return Some((Err(std::io::Error::other("fake stream drop")), it));
                }
                StreamStep::Hold => std::future::pending::<()>().await,
            }
        }
    });
    Response::builder()
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| error(500, "api_error", "fake stream"))
}

/// Pull the first file part out of a `multipart/form-data` body.
fn parse_multipart(content_type: &str, body: &[u8]) -> Option<(String, String, Vec<u8>)> {
    let boundary = content_type.split("boundary=").nth(1)?.trim_matches('"');
    let delimiter = format!("--{boundary}");
    let text_start = find(body, delimiter.as_bytes())? + delimiter.len();
    let rest = &body[text_start..];
    let header_end = find(rest, b"\r\n\r\n")?;
    let head = std::str::from_utf8(&rest[..header_end]).ok()?;
    let filename = head
        .split("filename=\"")
        .nth(1)?
        .split('"')
        .next()?
        .to_string();
    let mime = head
        .lines()
        .find_map(|l| {
            l.strip_prefix("content-type: ")
                .or_else(|| l.strip_prefix("Content-Type: "))
        })
        .unwrap_or("application/octet-stream")
        .to_string();
    let content = &rest[header_end + 4..];
    let end = find(content, format!("\r\n{delimiter}").as_bytes())?;
    Some((filename, mime, content[..end].to_vec()))
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}
