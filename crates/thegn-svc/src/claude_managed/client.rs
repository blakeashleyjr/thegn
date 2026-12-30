//! Managed Agents endpoints: pure request shaping and response parsing, and
//! the thin async [`ManagedClient`] that sends them under the shared provider
//! HTTP policy.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::time::Duration;

use anyhow::{Result, anyhow};
use serde::Serialize;
use serde_json::{Value, json};

use super::events::{
    EventDeduper, Queued, SessionEvent, SseFrame, SseParser, consolidate_history, parse_event,
    parse_event_value,
};
use super::github::{GithubToken, TOKEN_FIELD, body_tokens, redact_strings, redacted_body};
use super::{
    ANTHROPIC_VERSION, Credential, Field, MANAGED_AGENTS_BETA, ManagedError, OAUTH_BETA, PROVIDER,
    classify_error, require,
};
use crate::provider::{
    CONTROL_GATE, authority_key, provider_http_client, redacted_transport_error, response_json,
    validate_api_base,
};

/// Attempts for an idempotent request (GET/DELETE) on a transient failure,
/// and for any request refused with 429.
const ATTEMPTS: u32 = 3;
const BACKOFF: Duration = Duration::from_millis(500);
/// A `retry-after` longer than this is returned to the caller as
/// [`ManagedError::RateLimited`] instead of slept through.
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);
/// Total deadline of one SSE connection; the follower reconnects after it.
const STREAM_TIMEOUT: Duration = Duration::from_secs(60 * 60);
#[cfg(not(test))]
const STREAM_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(test)]
const STREAM_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(1);
/// No bytes (events or heartbeats) for this long means the stream is dead.
const STREAM_IDLE: Duration = Duration::from_secs(90);
/// Page cap when walking an event history.
const HISTORY_PAGE_CAP: usize = 100;
const HISTORY_PAGE_SIZE: &str = "1000";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Delete,
}

impl Method {
    fn idempotent(self) -> bool {
        matches!(self, Self::Get | Self::Delete)
    }
}

/// Which `anthropic-beta` values a request needs beyond the OAuth one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Beta {
    ManagedAgents,
    /// Files upload/download are out of beta.
    None,
}

/// A fully shaped request: everything but the authority and credential.
/// `Debug` redacts any GitHub token in the body.
#[derive(Clone, PartialEq)]
pub struct ApiRequest {
    pub operation: &'static str,
    pub method: Method,
    pub path: Vec<String>,
    pub query: Vec<(String, String)>,
    pub body: Option<Value>,
    pub beta: Beta,
}

impl fmt::Debug for ApiRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiRequest")
            .field("operation", &self.operation)
            .field("method", &self.method)
            .field("path", &self.path)
            .field("query", &self.query)
            .field("body", &self.body.as_ref().map(redacted_body))
            .field("beta", &self.beta)
            .finish()
    }
}

impl ApiRequest {
    fn new(operation: &'static str, method: Method, path: Vec<String>) -> Self {
        Self {
            operation,
            method,
            path,
            query: Vec::new(),
            body: None,
            beta: Beta::ManagedAgents,
        }
    }

    fn body(mut self, body: Value) -> Self {
        self.body = Some(body);
        self
    }

    fn query(mut self, key: &str, value: impl Into<String>) -> Self {
        self.query.push((key.to_string(), value.into()));
        self
    }

    fn page(mut self, q: &ListQuery) -> Self {
        if let Some(limit) = q.limit {
            self = self.query("limit", limit.to_string());
        }
        if let Some(page) = &q.page {
            self = self.query("page", page.clone());
        }
        self
    }

    /// `/v1/...` path for display and tests.
    pub fn path_string(&self) -> String {
        format!("/{}", self.path.join("/"))
    }
}

/// Admit a resource id as one path segment (no separators, no traversal).
pub(crate) fn checked_id(operation: &str, id: &str) -> Result<String, ManagedError> {
    let ok = !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if ok {
        Ok(id.to_string())
    } else {
        Err(ManagedError::Api {
            operation: operation.to_string(),
            status: 0,
            kind: "invalid_id".to_string(),
            message: "resource id has unsupported characters".to_string(),
        })
    }
}

fn path(parts: &[&str]) -> Vec<String> {
    let mut v = vec!["v1".to_string()];
    v.extend(parts.iter().map(|p| (*p).to_string()));
    v
}

fn to_body<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

/// The headers of a request, values included (the credential too: callers
/// must not log this list).
pub(crate) fn request_headers(
    credential: &Credential,
    beta: Beta,
) -> Result<reqwest::header::HeaderMap> {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "anthropic-version",
        reqwest::header::HeaderValue::from_static(ANTHROPIC_VERSION),
    );
    match credential {
        Credential::ApiKey(key) => {
            let mut value = reqwest::header::HeaderValue::from_str(key)
                .map_err(|_| anyhow!("{PROVIDER}: credential is not a valid header value"))?;
            value.set_sensitive(true);
            headers.insert("x-api-key", value);
        }
        Credential::OAuth(token) => {
            let mut value =
                reqwest::header::HeaderValue::from_str(&format!("Bearer {}", token.as_str()))
                    .map_err(|_| anyhow!("{PROVIDER}: credential is not a valid header value"))?;
            value.set_sensitive(true);
            headers.insert("authorization", value);
        }
    }
    let mut betas = Vec::new();
    if beta == Beta::ManagedAgents {
        betas.push(MANAGED_AGENTS_BETA);
    }
    if credential.is_oauth() {
        betas.push(OAUTH_BETA);
    }
    if !betas.is_empty() {
        headers.insert(
            "anthropic-beta",
            reqwest::header::HeaderValue::from_str(&betas.join(","))?,
        );
    }
    Ok(headers)
}

// ---------------------------------------------------------------- bodies

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct ListQuery {
    pub limit: Option<u32>,
    pub page: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct EnvironmentCreate {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `{"type": "cloud", "networking": {...}, "packages": {...}}`.
    pub config: Value,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct EnvironmentUpdate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct AgentCreate {
    pub name: String,
    /// A model id string or `{id, speed?, effort?, inference_geo?}`.
    pub model: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<Value>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

/// An agent update. `version` is the optimistic-concurrency guard (a stale
/// one is a 409, [`ManagedError::Conflict`]); `None` is last-write-wins.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct AgentUpdate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<BTreeMap<String, String>>,
}

/// Which agent (and version) a session runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentRef {
    /// The latest version (wire: a bare id string).
    Latest(String),
    Pinned {
        id: String,
        version: u64,
    },
}

impl AgentRef {
    fn to_value(&self) -> Value {
        match self {
            Self::Latest(id) => json!(id),
            Self::Pinned { id, version } => json!({"type": "agent", "id": id, "version": version}),
        }
    }
}

/// A session dollar cap in USD cents (wire: `max_list_cost.amount` as an
/// integer string in minor units).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    pub max_list_cost_cents: u64,
}

impl Budget {
    fn to_value(self) -> Value {
        json!({
            "type": "limit",
            "max_list_cost": {"amount": self.max_list_cost_cents.to_string(), "currency": "USD"}
        })
    }
}

/// `Debug` redacts any GitHub token in `resources`.
#[derive(Clone, PartialEq)]
pub struct SessionCreate {
    pub agent: AgentRef,
    pub environment_id: String,
    pub title: Option<String>,
    pub metadata: BTreeMap<String, String>,
    pub budget: Option<Budget>,
    pub resources: Vec<Value>,
    pub initial_events: Vec<Value>,
    pub vault_ids: Vec<String>,
}

impl fmt::Debug for SessionCreate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let resources: Vec<Value> = self.resources.iter().map(redacted_body).collect();
        f.debug_struct("SessionCreate")
            .field("agent", &self.agent)
            .field("environment_id", &self.environment_id)
            .field("title", &self.title)
            .field("metadata", &self.metadata)
            .field("budget", &self.budget)
            .field("resources", &resources)
            .field("initial_events", &self.initial_events)
            .field("vault_ids", &self.vault_ids)
            .finish()
    }
}

impl SessionCreate {
    pub fn new(agent: AgentRef, environment_id: impl Into<String>) -> Self {
        Self {
            agent,
            environment_id: environment_id.into(),
            title: None,
            metadata: BTreeMap::new(),
            budget: None,
            resources: Vec::new(),
            initial_events: Vec::new(),
            vault_ids: Vec::new(),
        }
    }

    pub fn to_value(&self) -> Value {
        let mut body = json!({
            "agent": self.agent.to_value(),
            "environment_id": self.environment_id,
        });
        let obj = body.as_object_mut().expect("object literal");
        if let Some(title) = &self.title {
            obj.insert("title".into(), json!(title));
        }
        if !self.metadata.is_empty() {
            obj.insert("metadata".into(), json!(self.metadata));
        }
        if let Some(budget) = self.budget {
            obj.insert("budget".into(), budget.to_value());
        }
        if !self.resources.is_empty() {
            obj.insert("resources".into(), json!(self.resources));
        }
        if !self.initial_events.is_empty() {
            obj.insert("initial_events".into(), json!(self.initial_events));
        }
        if !self.vault_ids.is_empty() {
            obj.insert("vault_ids".into(), json!(self.vault_ids));
        }
        body
    }
}

/// A session budget change: a new cap, or removal (one-way; a budget can
/// never be added after create).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetUpdate {
    Set(Budget),
    Remove,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionUpdate {
    pub title: Option<String>,
    pub metadata: Option<BTreeMap<String, String>>,
    pub budget: Option<BudgetUpdate>,
}

impl SessionUpdate {
    pub fn to_value(&self) -> Value {
        let mut obj = serde_json::Map::new();
        if let Some(title) = &self.title {
            obj.insert("title".into(), json!(title));
        }
        if let Some(metadata) = &self.metadata {
            obj.insert("metadata".into(), json!(metadata));
        }
        match self.budget {
            Some(BudgetUpdate::Set(b)) => {
                obj.insert("budget".into(), b.to_value());
            }
            Some(BudgetUpdate::Remove) => {
                obj.insert("budget".into(), Value::Null);
            }
            None => {}
        }
        Value::Object(obj)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionListQuery {
    pub agent_id: Option<String>,
    pub page: ListQuery,
}

// ---------------------------------------------------------------- requests

pub fn environment_create(spec: &EnvironmentCreate) -> ApiRequest {
    ApiRequest::new("create environment", Method::Post, path(&["environments"])).body(to_body(spec))
}

pub fn environment_get(id: &str) -> Result<ApiRequest, ManagedError> {
    let op = "get environment";
    Ok(ApiRequest::new(
        op,
        Method::Get,
        path(&["environments", &checked_id(op, id)?]),
    ))
}

pub fn environment_update(
    id: &str,
    update: &EnvironmentUpdate,
) -> Result<ApiRequest, ManagedError> {
    let op = "update environment";
    Ok(ApiRequest::new(
        op,
        Method::Post,
        path(&["environments", &checked_id(op, id)?]),
    )
    .body(to_body(update)))
}

pub fn environment_list(q: &ListQuery) -> ApiRequest {
    ApiRequest::new("list environments", Method::Get, path(&["environments"])).page(q)
}

pub fn agent_create(spec: &AgentCreate) -> ApiRequest {
    ApiRequest::new("create agent", Method::Post, path(&["agents"])).body(to_body(spec))
}

/// `version` reads a specific agent version; `None` reads the latest.
pub fn agent_get(id: &str, version: Option<u64>) -> Result<ApiRequest, ManagedError> {
    let op = "get agent";
    let mut req = ApiRequest::new(op, Method::Get, path(&["agents", &checked_id(op, id)?]));
    if let Some(v) = version {
        req = req.query("version", v.to_string());
    }
    Ok(req)
}

pub fn agent_update(id: &str, update: &AgentUpdate) -> Result<ApiRequest, ManagedError> {
    let op = "update agent";
    Ok(
        ApiRequest::new(op, Method::Post, path(&["agents", &checked_id(op, id)?]))
            .body(to_body(update)),
    )
}

pub fn session_create(spec: &SessionCreate) -> ApiRequest {
    ApiRequest::new("create session", Method::Post, path(&["sessions"])).body(spec.to_value())
}

pub fn session_get(id: &str) -> Result<ApiRequest, ManagedError> {
    let op = "get session";
    Ok(ApiRequest::new(
        op,
        Method::Get,
        path(&["sessions", &checked_id(op, id)?]),
    ))
}

pub fn session_list(q: &SessionListQuery) -> ApiRequest {
    let mut req = ApiRequest::new("list sessions", Method::Get, path(&["sessions"])).page(&q.page);
    if let Some(agent) = &q.agent_id {
        req = req.query("agent_id", agent.clone());
    }
    req
}

pub fn session_update(id: &str, update: &SessionUpdate) -> Result<ApiRequest, ManagedError> {
    let op = "update session";
    Ok(
        ApiRequest::new(op, Method::Post, path(&["sessions", &checked_id(op, id)?]))
            .body(update.to_value()),
    )
}

/// Replace the token of a mounted GitHub repository. `resource_id` is the
/// resource's `id` in the create-session response.
pub fn session_resources_update(
    session: &str,
    resource_id: &str,
    token: &GithubToken,
) -> Result<ApiRequest, ManagedError> {
    let op = "update session resource";
    Ok(ApiRequest::new(
        op,
        Method::Post,
        path(&[
            "sessions",
            &checked_id(op, session)?,
            "resources",
            &checked_id(op, resource_id)?,
        ]),
    )
    .body(json!({ TOKEN_FIELD: token.secret() })))
}

pub fn session_archive(id: &str) -> Result<ApiRequest, ManagedError> {
    let op = "archive session";
    Ok(ApiRequest::new(
        op,
        Method::Post,
        path(&["sessions", &checked_id(op, id)?, "archive"]),
    ))
}

pub fn session_delete(id: &str) -> Result<ApiRequest, ManagedError> {
    let op = "delete session";
    Ok(ApiRequest::new(
        op,
        Method::Delete,
        path(&["sessions", &checked_id(op, id)?]),
    ))
}

pub fn events_send(session: &str, events: &[Value]) -> Result<ApiRequest, ManagedError> {
    let op = "send events";
    Ok(ApiRequest::new(
        op,
        Method::Post,
        path(&["sessions", &checked_id(op, session)?, "events"]),
    )
    .body(json!({ "events": events })))
}

pub fn events_list(session: &str, q: &ListQuery) -> Result<ApiRequest, ManagedError> {
    let op = "list events";
    Ok(ApiRequest::new(
        op,
        Method::Get,
        path(&["sessions", &checked_id(op, session)?, "events"]),
    )
    .page(q))
}

pub fn events_stream(session: &str) -> Result<ApiRequest, ManagedError> {
    let op = "stream events";
    Ok(ApiRequest::new(
        op,
        Method::Get,
        path(&["sessions", &checked_id(op, session)?, "events", "stream"]),
    ))
}

// ---------------------------------------------------------------- parsing

#[derive(Debug, Clone, PartialEq)]
pub struct Environment {
    pub id: String,
    pub name: String,
    pub config: Value,
    pub archived_at: Option<String>,
    pub raw: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Agent {
    pub id: String,
    pub version: u64,
    pub name: String,
    pub model: Value,
    pub raw: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    pub id: String,
    /// `idle`, `running`, `rescheduling`, `terminated`, … (kept as text: the
    /// set can grow).
    pub status: String,
    pub agent_id: Option<String>,
    pub environment_id: Option<String>,
    pub metadata: BTreeMap<String, String>,
    pub budget: Option<Value>,
    pub archived_at: Option<String>,
    pub raw: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Page<T> {
    pub data: Vec<T>,
    pub next_page: Option<String>,
}

fn opt_str(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_string)
}

fn string_map(v: &Value) -> BTreeMap<String, String> {
    v.as_object()
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

pub fn parse_environment(op: &str, raw: Value) -> Result<Environment, ManagedError> {
    require(op, &raw, &[("id", Field::Str), ("name", Field::Str)])?;
    Ok(Environment {
        id: opt_str(&raw, "id").unwrap_or_default(),
        name: opt_str(&raw, "name").unwrap_or_default(),
        config: raw.get("config").cloned().unwrap_or(Value::Null),
        archived_at: opt_str(&raw, "archived_at"),
        raw,
    })
}

pub fn parse_agent(op: &str, raw: Value) -> Result<Agent, ManagedError> {
    require(
        op,
        &raw,
        &[
            ("id", Field::Str),
            ("version", Field::U64),
            ("name", Field::Str),
        ],
    )?;
    let model = raw.get("model").cloned().ok_or(ManagedError::BetaShape {
        operation: op.to_string(),
        field: "model".to_string(),
    })?;
    Ok(Agent {
        id: opt_str(&raw, "id").unwrap_or_default(),
        version: raw["version"].as_u64().unwrap_or_default(),
        name: opt_str(&raw, "name").unwrap_or_default(),
        model,
        raw,
    })
}

pub fn parse_session(op: &str, raw: Value) -> Result<Session, ManagedError> {
    require(op, &raw, &[("id", Field::Str), ("status", Field::Str)])?;
    let agent_id = match raw.get("agent") {
        Some(Value::String(id)) => Some(id.clone()),
        Some(agent) => opt_str(agent, "id"),
        None => None,
    };
    Ok(Session {
        id: opt_str(&raw, "id").unwrap_or_default(),
        status: opt_str(&raw, "status").unwrap_or_default(),
        agent_id,
        environment_id: opt_str(&raw, "environment_id"),
        metadata: string_map(raw.get("metadata").unwrap_or(&Value::Null)),
        budget: raw.get("budget").filter(|b| !b.is_null()).cloned(),
        archived_at: opt_str(&raw, "archived_at"),
        raw,
    })
}

/// Parse a `{data: [...], next_page}` list page with `item` per entry.
pub fn parse_page<T>(
    op: &str,
    raw: Value,
    item: impl Fn(&str, Value) -> Result<T, ManagedError>,
) -> Result<Page<T>, ManagedError> {
    require(op, &raw, &[("data", Field::Array)])?;
    let next_page = match raw.get("next_page") {
        None | Some(Value::Null) => None,
        Some(Value::String(page)) => Some(page.clone()),
        _ => {
            return Err(ManagedError::BetaShape {
                operation: op.to_string(),
                field: "next_page".to_string(),
            });
        }
    };
    let data = match raw {
        Value::Object(mut m) => match m.remove("data") {
            Some(Value::Array(items)) => items,
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    Ok(Page {
        data: data
            .into_iter()
            .map(|v| item(op, v))
            .collect::<Result<_, _>>()?,
        next_page,
    })
}

// ---------------------------------------------------------------- client

pub struct ManagedClient {
    pub(super) base: url::Url,
    pub(super) authority: String,
    pub(super) credential: Credential,
    pub(super) http: reqwest::Client,
}

impl fmt::Debug for ManagedClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ManagedClient")
            .field("authority", &self.authority)
            .field("credential", &self.credential)
            .finish()
    }
}

impl ManagedClient {
    /// `base` is admitted by `validate_api_base` (https, or http on loopback;
    /// no userinfo, query or fragment).
    pub fn new(base: &str, credential: Credential) -> Result<Self> {
        Self::new_with_http_client(base, credential, provider_http_client())
    }

    /// Construct with an explicit HTTP client (tests isolate loopback
    /// requests from ambient proxy configuration with it).
    #[doc(hidden)]
    pub(super) fn new_with_http_client(
        base: &str,
        credential: Credential,
        http: reqwest::Client,
    ) -> Result<Self> {
        let validated = validate_api_base(base)?;
        let authority = authority_key(&validated)?;
        let base = url::Url::parse(&validated).map_err(|_| anyhow!("invalid provider api_base"))?;
        anyhow::ensure!(
            !base.cannot_be_a_base(),
            "provider api_base cannot carry a path"
        );
        Ok(Self {
            base,
            authority,
            credential,
            http,
        })
    }

    pub(super) fn url(&self, req: &ApiRequest) -> Result<url::Url> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|_| anyhow!("provider api_base cannot carry a path"))?
            .pop_if_empty()
            .extend(&req.path);
        if !req.query.is_empty() {
            url.query_pairs_mut().extend_pairs(&req.query);
        }
        Ok(url)
    }

    pub(super) fn headers(&self, beta: Beta) -> Result<reqwest::header::HeaderMap> {
        request_headers(&self.credential, beta)
    }

    fn builder(&self, req: &ApiRequest) -> Result<reqwest::RequestBuilder> {
        let url = self.url(req)?;
        let method = match req.method {
            Method::Get => reqwest::Method::GET,
            Method::Post => reqwest::Method::POST,
            Method::Delete => reqwest::Method::DELETE,
        };
        let mut b = self
            .http
            .request(method, url)
            .headers(self.headers(req.beta)?);
        if let Some(body) = &req.body {
            b = b.json(body);
        }
        Ok(b)
    }

    /// Turn a non-success response into a typed error (body bounded).
    pub(super) async fn status_error(
        &self,
        operation: &str,
        resp: reqwest::Response,
    ) -> ManagedError {
        self.status_error_redacting(operation, resp, &[]).await
    }

    /// [`Self::status_error`], also redacting `secrets` the request carried.
    /// They are removed before the message is capped, so a cut cannot leave
    /// part of one behind.
    async fn status_error_redacting(
        &self,
        operation: &str,
        resp: reqwest::Response,
        secrets: &[&str],
    ) -> ManagedError {
        let status = resp.status().as_u16();
        let retry_after = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let mut body = response_json(resp, PROVIDER, operation)
            .await
            .unwrap_or(Value::Null);
        redact_strings(&mut body, secrets);
        classify_error(
            operation,
            status,
            retry_after.as_deref(),
            &body,
            self.credential.secret(),
        )
    }

    /// How long to wait before retrying `err` on attempt `attempt` (1-based),
    /// or `None` when it is not retried.
    pub(super) fn retry_delay(
        method: Method,
        err: &ManagedError,
        attempt: u32,
    ) -> Option<Duration> {
        if attempt >= ATTEMPTS {
            return None;
        }
        match err {
            ManagedError::RateLimited {
                retry_after: Some(after),
                ..
            } => (*after <= MAX_RETRY_AFTER).then_some(*after),
            ManagedError::RateLimited {
                retry_after: None, ..
            } => Some(BACKOFF * attempt),
            ManagedError::Api { status, .. }
                if method.idempotent() && (*status >= 500 || *status == 408) =>
            {
                Some(BACKOFF * attempt)
            }
            _ => None,
        }
    }

    /// Send `req` under the control gate and return its bounded JSON body
    /// (`Null` for an empty body). Idempotent requests retry transport
    /// failures and 5xx; every request retries a 429 whose `retry-after` is
    /// within [`MAX_RETRY_AFTER`].
    pub async fn execute(&self, req: &ApiRequest) -> Result<Value> {
        let op = req.operation;
        let mut attempt = 0;
        loop {
            attempt += 1;
            let permit = CONTROL_GATE.acquire(&self.authority).await?;
            let resp = match self.builder(req)?.send().await {
                Ok(resp) => resp,
                Err(error) => {
                    drop(permit);
                    if req.method.idempotent() && attempt < ATTEMPTS {
                        tokio::time::sleep(BACKOFF * attempt).await;
                        continue;
                    }
                    return Err(redacted_transport_error(PROVIDER, op, &error));
                }
            };
            if resp.status().is_success() {
                return response_json(resp, PROVIDER, op).await;
            }
            let secrets = req.body.as_ref().map(body_tokens).unwrap_or_default();
            let err = self.status_error_redacting(op, resp, &secrets).await;
            drop(permit);
            match Self::retry_delay(req.method, &err, attempt) {
                Some(delay) => {
                    tracing::debug!(target: "thegn::provider", operation = op, ?delay, "claude-managed retry");
                    tokio::time::sleep(delay).await;
                }
                None => return Err(err.into()),
            }
        }
    }

    // ---- environments

    pub async fn create_environment(&self, spec: &EnvironmentCreate) -> Result<Environment> {
        let req = environment_create(spec);
        Ok(parse_environment(req.operation, self.execute(&req).await?)?)
    }

    pub async fn get_environment(&self, id: &str) -> Result<Environment> {
        let req = environment_get(id)?;
        Ok(parse_environment(req.operation, self.execute(&req).await?)?)
    }

    pub async fn update_environment(
        &self,
        id: &str,
        update: &EnvironmentUpdate,
    ) -> Result<Environment> {
        let req = environment_update(id, update)?;
        Ok(parse_environment(req.operation, self.execute(&req).await?)?)
    }

    pub async fn list_environments(&self, q: &ListQuery) -> Result<Page<Environment>> {
        let req = environment_list(q);
        Ok(parse_page(
            req.operation,
            self.execute(&req).await?,
            parse_environment,
        )?)
    }

    // ---- agents

    pub async fn create_agent(&self, spec: &AgentCreate) -> Result<Agent> {
        let req = agent_create(spec);
        Ok(parse_agent(req.operation, self.execute(&req).await?)?)
    }

    pub async fn get_agent(&self, id: &str, version: Option<u64>) -> Result<Agent> {
        let req = agent_get(id, version)?;
        Ok(parse_agent(req.operation, self.execute(&req).await?)?)
    }

    pub async fn update_agent(&self, id: &str, update: &AgentUpdate) -> Result<Agent> {
        let req = agent_update(id, update)?;
        Ok(parse_agent(req.operation, self.execute(&req).await?)?)
    }

    // ---- sessions

    pub async fn create_session(&self, spec: &SessionCreate) -> Result<Session> {
        let req = session_create(spec);
        Ok(parse_session(req.operation, self.execute(&req).await?)?)
    }

    pub async fn get_session(&self, id: &str) -> Result<Session> {
        let req = session_get(id)?;
        Ok(parse_session(req.operation, self.execute(&req).await?)?)
    }

    pub async fn list_sessions(&self, q: &SessionListQuery) -> Result<Page<Session>> {
        let req = session_list(q);
        Ok(parse_page(
            req.operation,
            self.execute(&req).await?,
            parse_session,
        )?)
    }

    pub async fn update_session(&self, id: &str, update: &SessionUpdate) -> Result<Session> {
        let req = session_update(id, update)?;
        Ok(parse_session(req.operation, self.execute(&req).await?)?)
    }

    /// Rotate the token of a mounted GitHub repository.
    pub async fn update_session_resource(
        &self,
        session: &str,
        resource_id: &str,
        token: &GithubToken,
    ) -> Result<()> {
        let req = session_resources_update(session, resource_id, token)?;
        self.execute(&req).await.map(|_| ())
    }

    pub async fn archive_session(&self, id: &str) -> Result<Session> {
        let req = session_archive(id)?;
        Ok(parse_session(req.operation, self.execute(&req).await?)?)
    }

    pub async fn delete_session(&self, id: &str) -> Result<()> {
        self.execute(&session_delete(id)?).await.map(|_| ())
    }

    // ---- events

    /// Send events; returns the echoed events.
    pub async fn send_events(&self, session: &str, events: &[Value]) -> Result<Vec<SessionEvent>> {
        let req = events_send(session, events)?;
        let v = self.execute(&req).await?;
        if v.is_null() {
            return Ok(Vec::new());
        }
        Ok(parse_page(req.operation, v, parse_event_value)?.data)
    }

    pub async fn list_events(&self, session: &str, q: &ListQuery) -> Result<Page<SessionEvent>> {
        let req = events_list(session, q)?;
        Ok(parse_page(
            req.operation,
            self.execute(&req).await?,
            parse_event_value,
        )?)
    }

    /// Every event of the session, walking `next_page` up to the configured
    /// page cap. Incomplete history is an error rather than a partial result.
    pub async fn list_all_events(&self, session: &str) -> Result<Vec<SessionEvent>> {
        let mut out = Vec::new();
        let mut q = ListQuery {
            limit: HISTORY_PAGE_SIZE.parse().ok(),
            page: None,
        };
        let mut cursors = std::collections::HashSet::new();
        for _ in 0..HISTORY_PAGE_CAP {
            let page = self.list_events(session, &q).await?;
            out.extend(page.data);
            match page.next_page {
                Some(next) if cursors.insert(next.clone()) => q.page = Some(next),
                Some(_) => {
                    return Err(ManagedError::BetaShape {
                        operation: "list events".to_string(),
                        field: "next_page (repeated cursor)".to_string(),
                    }
                    .into());
                }
                None => return Ok(out),
            }
        }
        Err(ManagedError::BetaShape {
            operation: "list events".to_string(),
            field: "next_page (history page cap reached)".to_string(),
        }
        .into())
    }

    /// Open the session's SSE stream. The control permit covers only the
    /// handshake; the long-lived body does not hold it.
    pub async fn open_stream(&self, session: &str) -> Result<EventStream> {
        let req = events_stream(session)?;
        let op = req.operation;
        let permit = CONTROL_GATE.acquire(&self.authority).await?;
        let response = tokio::time::timeout(STREAM_HANDSHAKE_TIMEOUT, async {
            let resp = self
                .builder(&req)?
                .header(reqwest::header::ACCEPT, "text/event-stream")
                .timeout(STREAM_TIMEOUT)
                .send()
                .await
                .map_err(|e| redacted_transport_error(PROVIDER, op, &e))?;
            if !resp.status().is_success() {
                return Err(self.status_error(op, resp).await.into());
            }
            Ok::<_, anyhow::Error>(resp)
        })
        .await
        .map_err(|_| anyhow!("{PROVIDER}: {op}: stream handshake timed out"))?;
        let resp = response?;
        drop(permit);
        Ok(EventStream {
            response: resp,
            parser: SseParser::new(),
            ready: VecDeque::new(),
            idle: STREAM_IDLE,
        })
    }

    /// Follow a session from now on. Call [`EventFollower::connect`] and await
    /// it before sending work when the first event must be observed.
    pub fn follow(&self, session: impl Into<String>) -> EventFollower<'_> {
        EventFollower::new(self, session.into(), false)
    }

    /// Re-attach to a session (for example after a restart): the first
    /// connection also delivers the history, and the follow ends at once if
    /// the session's newest status already ends the turn.
    pub fn resume(&self, session: impl Into<String>) -> EventFollower<'_> {
        EventFollower::new(self, session.into(), true)
    }
}

/// One open SSE connection.
pub struct EventStream {
    response: reqwest::Response,
    parser: SseParser,
    ready: VecDeque<SseFrame>,
    idle: Duration,
}

impl EventStream {
    /// The next event; `Ok(None)` at end of stream. A malformed event is an
    /// `Err` carrying [`ManagedError::BetaShape`] and leaves the stream usable;
    /// any other `Err` means the connection is lost.
    pub async fn next_event(&mut self) -> Result<Option<SessionEvent>> {
        loop {
            if let Some(frame) = self.ready.pop_front() {
                if frame.data.is_empty() {
                    continue;
                }
                return parse_event("stream events", &frame.data)
                    .map(Some)
                    .map_err(Into::into);
            }
            let chunk = tokio::time::timeout(self.idle, self.response.chunk())
                .await
                .map_err(|_| anyhow!("{PROVIDER}: event stream went silent"))?
                .map_err(|e| redacted_transport_error(PROVIDER, "stream events", &e))?;
            let Some(chunk) = chunk else {
                return Ok(None);
            };
            self.ready.extend(self.parser.push(&chunk)?);
        }
    }
}

/// A lossless follow of one session's events across stream drops.
///
/// Each reconnect opens the new stream first, then lists the history and
/// admits only unseen events, then tails the stream through the same
/// dedupe, so an event emitted while disconnected (for example a pending
/// `requires_action` idle) is delivered exactly once.
pub struct EventFollower<'c> {
    client: &'c ManagedClient,
    session: String,
    dedupe: EventDeduper,
    queue: VecDeque<Queued>,
    stream: Option<EventStream>,
    list_on_open: bool,
    failures: u32,
    max_failures: u32,
    backoff: Duration,
    skip_backoff_once: bool,
    done: bool,
}

impl<'c> EventFollower<'c> {
    fn new(client: &'c ManagedClient, session: String, list_on_open: bool) -> Self {
        Self {
            client,
            session,
            dedupe: EventDeduper::default(),
            queue: VecDeque::new(),
            stream: None,
            list_on_open,
            failures: 0,
            max_failures: 5,
            backoff: Duration::from_millis(250),
            skip_backoff_once: false,
            done: false,
        }
    }

    /// Base delay between reconnects (multiplied by the consecutive-failure
    /// count).
    #[must_use]
    pub fn with_backoff(mut self, backoff: Duration) -> Self {
        self.backoff = backoff;
        self
    }

    /// Consecutive failed connections tolerated before giving up.
    #[must_use]
    pub fn with_max_failures(mut self, n: u32) -> Self {
        self.max_failures = n;
        self
    }

    fn permanent(error: &anyhow::Error) -> bool {
        matches!(
            error.downcast_ref::<ManagedError>(),
            Some(
                ManagedError::Auth { .. }
                    | ManagedError::CreditBalanceTooLow { .. }
                    | ManagedError::NotFound { .. }
                    | ManagedError::BetaShape { .. }
            )
        )
    }

    fn rate_limit(error: &anyhow::Error) -> Option<(ManagedError, Option<Duration>)> {
        match error.downcast_ref::<ManagedError>()? {
            limited @ ManagedError::RateLimited { retry_after, .. } => {
                Some((limited.clone(), *retry_after))
            }
            _ => None,
        }
    }

    fn give_up(&mut self, error: anyhow::Error) -> Option<Result<SessionEvent>> {
        self.done = true;
        self.stream = None;
        Some(Err(error))
    }

    /// The next unseen event; `None` once the turn has ended.
    pub async fn next(&mut self) -> Option<Result<SessionEvent>> {
        loop {
            if let Some(q) = self.queue.pop_front() {
                if q.ends {
                    self.done = true;
                    self.stream = None;
                }
                return Some(Ok(q.event));
            }
            if self.done {
                return None;
            }
            let Some(stream) = self.stream.as_mut() else {
                if self.failures > self.max_failures {
                    let n = self.max_failures;
                    return self.give_up(anyhow!(
                        "{PROVIDER}: event stream lost after {n} reconnects"
                    ));
                }
                if self.failures > 0 && !self.skip_backoff_once {
                    tokio::time::sleep(self.backoff * self.failures).await;
                }
                self.skip_backoff_once = false;
                if let Err(error) = self.connect().await {
                    if let Some((typed, retry_after)) = Self::rate_limit(&error) {
                        if retry_after.is_some_and(|delay| delay > MAX_RETRY_AFTER)
                            || self.failures >= self.max_failures
                        {
                            return self.give_up(typed.into());
                        }
                        let delay = retry_after.unwrap_or(self.backoff * (self.failures + 1));
                        if delay > MAX_RETRY_AFTER {
                            return self.give_up(typed.into());
                        }
                        self.failures += 1;
                        tokio::time::sleep(delay).await;
                        self.skip_backoff_once = true;
                        continue;
                    }
                    if Self::permanent(&error) {
                        return self.give_up(error);
                    }
                    tracing::debug!(target: "thegn::provider", error = %error, "claude-managed stream connect failed");
                    self.stream = None;
                    self.failures += 1;
                }
                continue;
            };
            match stream.next_event().await {
                Ok(Some(event)) => {
                    let ends = event.is_terminal();
                    if self.dedupe.admit(&event) {
                        self.failures = 0;
                        if ends {
                            self.done = true;
                            self.stream = None;
                        }
                        return Some(Ok(event));
                    }
                    // A buffered overlap duplicate has no authority to end a
                    // later turn; only the newest history status can do so.
                }
                Ok(None) => {
                    self.stream = None;
                    self.failures += 1;
                }
                Err(error) if error.downcast_ref::<ManagedError>().is_some() => {
                    return Some(Err(error));
                }
                Err(error) => {
                    tracing::debug!(target: "thegn::provider", error = %error, "claude-managed stream dropped");
                    self.stream = None;
                    self.failures += 1;
                }
            }
        }
    }

    /// Open the stream, then (on a reconnect or resume) consolidate history.
    /// The stream is opened first so nothing emitted between the listing and
    /// the stream's start is lost.
    /// Establish the current stream before sending work. Calling this is
    /// idempotent while a stream remains open.
    pub async fn connect(&mut self) -> Result<()> {
        if self.stream.is_some() {
            return Ok(());
        }
        let stream = self.client.open_stream(&self.session).await?;
        if self.list_on_open {
            let history = self.client.list_all_events(&self.session).await?;
            self.queue
                .extend(consolidate_history(&mut self.dedupe, history));
        }
        // Every later connection is a reconnect.
        self.list_on_open = true;
        self.stream = Some(stream);
        Ok(())
    }
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod tests;
