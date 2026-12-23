//! Kaneo (self-hosted, open-source PM) REST backend.
//!
//! Auth: `Authorization: Bearer <api_key>` — Kaneo's `authenticate-api-request`
//! runs `verifyApiKey` on the bearer token before falling back to a better-auth
//! session, so a static API key (or a stored device-flow token) works as a
//! bearer. All requests target `{base_url}/api/…`.
//!
//! Kaneo's hierarchy is workspace → project → task, and a task's `status` is a
//! **project-scoped column slug** (a free-form string, not a fixed enum). The
//! tasks endpoint returns tasks grouped under their columns, each column
//! carrying an `isFinal` flag (a "done" column) — we use that plus a name
//! heuristic to map onto thegn's fixed [`IssueStatus`]. On a status update the
//! target [`IssueStatus`] is resolved back to a concrete column slug for the
//! task's project (see `resolve_status_slug`).

use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use thegn_core::issue::{
    Issue, IssueComment, IssueDetail, IssueDraft, IssueFilter, IssuePatch, IssuePriority,
    IssueStatus,
};

use super::http::{TrackerHttpBudget, TrackerHttpClient, TrackerHttpOperation};
use super::{IssueBackend, IssueError};
use futures_util::future::BoxFuture;

/// Blocking lookup of a stored device-flow token for a Kaneo origin. Run only
/// through `spawn_blocking`, never on the async event loop.
pub(crate) type StoredTokenLookup = fn(&str) -> Option<String>;

pub struct KaneoBackend {
    /// Built on the first request, so a stored-token fallback (a SQLite read)
    /// runs off the event loop instead of while a router is being built.
    http: tokio::sync::OnceCell<Result<TrackerHttpClient, &'static str>>,
    /// Configured origin, as given, for the HTTP client.
    origin: String,
    api_key: String,
    /// Consulted once, off-loop, when `api_key` is empty.
    stored_token: Option<StoredTokenLookup>,
    budget: std::sync::Arc<TrackerHttpBudget>,
    /// Origin without a trailing slash, retained for issue permalink output.
    base_url: String,
    workspace_id: Option<String>,
    project_id: Option<String>,
}

impl KaneoBackend {
    pub fn new(
        base_url: String,
        api_key: String,
        workspace_id: Option<String>,
        project_id: Option<String>,
    ) -> Self {
        Self::new_with_budget(
            base_url,
            api_key,
            workspace_id,
            project_id,
            TrackerHttpBudget::process(),
        )
    }

    pub(crate) fn new_with_budget(
        base_url: String,
        api_key: String,
        workspace_id: Option<String>,
        project_id: Option<String>,
        budget: std::sync::Arc<TrackerHttpBudget>,
    ) -> Self {
        KaneoBackend {
            http: tokio::sync::OnceCell::new(),
            base_url: base_url.trim_end_matches('/').to_string(),
            origin: base_url,
            api_key,
            stored_token: None,
            budget,
            workspace_id: workspace_id.filter(|s| !s.is_empty()),
            project_id: project_id.filter(|s| !s.is_empty()),
        }
    }

    /// Fall back to `lookup` (a blocking read of the token stored by
    /// `thegn kaneo login`) when no API key is configured. The lookup runs on
    /// the blocking pool on the first request, not here.
    pub(crate) fn with_stored_token_fallback(mut self, lookup: StoredTokenLookup) -> Self {
        self.stored_token = Some(lookup);
        self
    }

    async fn http(&self) -> Result<&TrackerHttpClient, IssueError> {
        self.http
            .get_or_init(|| async {
                let mut api_key = self.api_key.clone();
                if api_key.is_empty()
                    && let Some(lookup) = self.stored_token
                {
                    let base = self.base_url.clone();
                    api_key = tokio::task::spawn_blocking(move || lookup(&base))
                        .await
                        .ok()
                        .flatten()
                        .unwrap_or_default();
                }
                let authorization = format!("Bearer {api_key}");
                match TrackerHttpClient::new(
                    "kaneo",
                    &self.origin,
                    authorization,
                    std::sync::Arc::clone(&self.budget),
                ) {
                    Ok(http) => Ok(http),
                    Err(IssueError::Policy(message)) => Err(message),
                    Err(_) => Err("tracker HTTP client configuration failed"),
                }
            })
            .await
            .as_ref()
            .map_err(|message| IssueError::Policy(message))
    }

    async fn get<R: for<'de> Deserialize<'de>>(
        op: &mut TrackerHttpOperation<'_>,
        path: &str,
    ) -> Result<R, IssueError> {
        op.get(&api_path(path)?).await
    }

    async fn send_body<B: Serialize, R: for<'de> Deserialize<'de>>(
        op: &mut TrackerHttpOperation<'_>,
        method: reqwest::Method,
        path: &str,
        body: &B,
    ) -> Result<R, IssueError> {
        op.json(method, &api_path(path)?, body).await
    }

    async fn delete_req(op: &mut TrackerHttpOperation<'_>, path: &str) -> Result<(), IssueError> {
        op.empty(reqwest::Method::DELETE, &api_path(path)?).await
    }

    /// Resolve the authenticated user's id, so `assignee_me` can narrow via
    /// the `assigneeId` query param. Works for session / device-flow tokens
    /// (`/auth/get-session` returns a user); under API-key auth the session is
    /// null and we return `Ok(None)`, which the listing reports as an empty
    /// partial list rather than an un-narrowed one. A failed request stays an
    /// error so callers do not lose its typed failure classification.
    async fn current_user_id(
        &self,
        op: &mut TrackerHttpOperation<'_>,
    ) -> Result<Option<String>, IssueError> {
        let session: SessionResp = Self::get(op, "auth/get-session").await?;
        Ok(session.user.map(|u| u.id))
    }

    /// The project ids to scan: the single configured project, else every
    /// project in the configured workspace. Empty when neither is configured.
    async fn scope_project_ids(
        &self,
        op: &mut TrackerHttpOperation<'_>,
    ) -> Result<Vec<String>, IssueError> {
        if let Some(pid) = &self.project_id {
            checked_id(pid, "Kaneo project id")?;
            return Ok(vec![pid.clone()]);
        }
        let Some(ws) = &self.workspace_id else {
            // Nothing to scope to and no cheap way to enumerate workspaces over
            // REST — surface as unconfigured so the router logs once, not a hard
            // error (the panel then shows this account as empty).
            return Ok(Vec::new());
        };
        checked_id(ws, "Kaneo workspace id")?;
        let projects: Vec<KaneoProject> =
            Self::get(op, &format!("project?workspaceId={ws}")).await?;
        projects
            .into_iter()
            .map(|p| checked_id(&p.id, "Kaneo project id").map(str::to_owned))
            .collect()
    }

    /// Fetch the board for one project and flatten it to domain issues, tagging
    /// each with the status derived from its column (`isFinal` + name).
    async fn project_issues(
        &self,
        op: &mut TrackerHttpOperation<'_>,
        project_id: &str,
        assignee_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Issue>, IssueError> {
        checked_id(project_id, "Kaneo project id")?;
        if let Some(uid) = assignee_id {
            checked_id(uid, "Kaneo assignee id")?;
        }
        let mut path = format!("task/tasks/{project_id}?limit={}", limit.clamp(1, 100));
        if let Some(uid) = assignee_id {
            write!(path, "&assigneeId={uid}").expect("writing to String cannot fail");
        }
        let board: BoardResp = Self::get(op, &path).await?;
        let mut out = Vec::new();
        for col in board.data.columns {
            let status = map_column_status(&col.slug, &col.name, col.is_final);
            for t in col.tasks {
                out.push(task_to_domain(
                    t,
                    status,
                    &self.base_url,
                    board.data.workspace_id.as_deref(),
                )?);
            }
        }
        Ok(out)
    }
}

// ---- Kaneo JSON response shapes ---------------------------------------------

#[derive(Deserialize)]
struct SessionResp {
    #[serde(default)]
    user: Option<SessionUser>,
}
#[derive(Deserialize)]
struct SessionUser {
    id: String,
}

#[derive(Deserialize)]
struct KaneoProject {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    slug: String,
}

/// A workspace label row (`GET /label/workspace/:id` / `GET /label/task/:id`).
#[derive(Deserialize)]
struct KaneoLabelRow {
    id: String,
    #[serde(default)]
    name: String,
}

/// One project in a workspace, for `thegn kaneo projects`.
#[derive(Debug, Clone)]
pub struct KaneoProjectInfo {
    pub id: String,
    pub name: String,
    pub slug: String,
}

/// One board column with its issues, for `thegn kaneo board`.
#[derive(Debug, Clone)]
pub struct KaneoColumnInfo {
    pub name: String,
    pub slug: String,
    pub is_final: bool,
    pub issues: Vec<Issue>,
}

/// `GET /task/tasks/:projectId` → `{ data: { columns: [...] , workspaceId } }`.
#[derive(Deserialize)]
struct BoardResp {
    data: BoardData,
}
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct BoardData {
    columns: Vec<BoardColumn>,
    workspace_id: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BoardColumn {
    #[serde(default)]
    slug: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    is_final: bool,
    #[serde(default)]
    tasks: Vec<KaneoTask>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct KaneoTask {
    id: String,
    #[serde(default)]
    number: Option<i64>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    priority: String,
    #[serde(default)]
    project_id: String,
    #[serde(default)]
    assignee_name: Option<String>,
    #[serde(default)]
    labels: Vec<KaneoLabel>,
    #[serde(default)]
    created_at: Option<String>,
    /// RFC3339 timestamp (Kaneo `dueDate`); absent when unset.
    #[serde(default)]
    due_date: Option<String>,
}

#[derive(Deserialize)]
struct KaneoLabel {
    #[serde(default)]
    name: String,
}

// ---- domain conversion ------------------------------------------------------

fn map_priority(p: &str) -> IssuePriority {
    match p {
        "urgent" => IssuePriority::Urgent,
        "high" => IssuePriority::High,
        "medium" => IssuePriority::Medium,
        "low" => IssuePriority::Low,
        _ => IssuePriority::None,
    }
}

fn priority_to_kaneo(p: IssuePriority) -> &'static str {
    match p {
        IssuePriority::Urgent => "urgent",
        IssuePriority::High => "high",
        IssuePriority::Medium => "medium",
        IssuePriority::Low => "low",
        IssuePriority::None => "no-priority",
    }
}

/// Map a Kaneo column (slug + display name + `isFinal`) onto a domain status.
/// `isFinal` columns are Done; otherwise a case-insensitive heuristic over the
/// whole words of the name and slug covers the common column vocabularies,
/// defaulting to Backlog. Words match by prefix of a word (so "cancelled"
/// matches "cancel"), never inside one, so "Inactive" and "Undone" do not read
/// as active/done; a word after "not"/"never" is ignored, and "not started" /
/// "unstarted" read as Todo.
fn map_column_status(slug: &str, name: &str, is_final: bool) -> IssueStatus {
    if is_final {
        return IssueStatus::Done;
    }
    let tokenize = |field: &str| {
        field
            .to_ascii_lowercase()
            .replace(['\'', '\u{2019}'], "")
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let fields = [tokenize(slug), tokenize(name)];
    let mut words = Vec::new();
    let mut not_started = false;
    let mut to_do = false;
    for tokens in fields {
        to_do |= tokens
            .windows(2)
            .any(|pair| pair[0].as_str() == "to" && pair[1].as_str() == "do");
        let mut i = 0;
        while i < tokens.len() {
            let token = tokens[i].as_str();
            if matches!(token, "not" | "never") {
                let mut next = i + 1;
                if tokens.get(next).is_some_and(|word| word.as_str() == "in") {
                    next += 1;
                }
                if tokens
                    .get(next)
                    .is_some_and(|word| word.as_str() == "started")
                {
                    not_started = true;
                }
                i = next.saturating_add(1).min(tokens.len());
                continue;
            }
            if token == "unstarted" {
                not_started = true;
                i += 1;
                continue;
            }
            words.push(token.to_owned());
            i += 1;
        }
    }
    let has = |word: &str| words.iter().any(|token| token.as_str() == word);
    if [
        "cancel",
        "cancelled",
        "canceled",
        "wont",
        "reject",
        "rejected",
        "archived",
    ]
    .iter()
    .any(|word| has(word))
    {
        IssueStatus::Cancelled
    } else if not_started {
        IssueStatus::Todo
    } else if [
        "progress",
        "inprogress",
        "doing",
        "started",
        "review",
        "inreview",
        "active",
    ]
    .iter()
    .any(|word| has(word))
    {
        IssueStatus::InProgress
    } else if [
        "done",
        "complete",
        "completed",
        "closed",
        "shipped",
        "finished",
    ]
    .iter()
    .any(|word| has(word))
    {
        IssueStatus::Done
    } else if ["todo", "ready", "planned"].iter().any(|word| has(word)) || to_do {
        IssueStatus::Todo
    } else {
        IssueStatus::Backlog
    }
}

/// Status of the column whose slug is `slug`, falling back to the slug-only
/// heuristic when the board has no such column.
fn status_from_columns(columns: &[BoardColumn], slug: &str) -> IssueStatus {
    columns
        .iter()
        .find(|c| c.slug == slug)
        .map(|c| map_column_status(&c.slug, &c.name, c.is_final))
        .unwrap_or_else(|| map_column_status(slug, slug, false))
}

fn parse_ms(s: Option<&str>) -> i64 {
    s.and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp_millis())
        .unwrap_or(0)
}

/// Best-effort web deep link to the task. Assumes the common single-origin
/// deploy where the web client is served from `base_url` and the API from
/// `base_url/api`; when the web client lives elsewhere this link may not
/// resolve, but the id/number still identify the task.
fn task_url(base_url: &str, workspace_id: Option<&str>, project_id: &str, task_id: &str) -> String {
    let Ok(mut url) = reqwest::Url::parse(base_url) else {
        return String::new();
    };
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return String::new();
    }
    {
        let Ok(mut segments) = url.path_segments_mut() else {
            return String::new();
        };
        segments.clear();
        segments.push("dashboard");
        if let Some(ws) = workspace_id.filter(|ws| !ws.is_empty()) {
            segments.push(ws);
        }
        segments.push("project");
        segments.push(project_id);
        segments.push("board");
    }
    url.set_query(None);
    url.query_pairs_mut().append_pair("task", task_id);
    url.to_string()
}

fn task_to_domain(
    t: KaneoTask,
    status: IssueStatus,
    base_url: &str,
    workspace_id: Option<&str>,
) -> Result<Issue, IssueError> {
    checked_id(&t.id, "Kaneo task id")?;
    if !t.project_id.is_empty() {
        checked_id(&t.project_id, "Kaneo project id")?;
    }
    if let Some(ws) = workspace_id.filter(|ws| !ws.is_empty()) {
        checked_id(ws, "Kaneo workspace id")?;
    }
    let number = t
        .number
        .map(|n| n.to_string())
        .unwrap_or_else(|| t.id.clone());
    let url = task_url(base_url, workspace_id, &t.project_id, &t.id);
    Ok(Issue {
        id: format!("kaneo:{}", t.id),
        number,
        provider: "kaneo".into(),
        title: t.title,
        body: t.description.filter(|s| !s.is_empty()),
        status,
        priority: map_priority(&t.priority),
        assignees: t.assignee_name.into_iter().collect(),
        labels: t.labels.into_iter().map(|l| l.name).collect(),
        url,
        branch_hint: None,
        updated_at_ms: parse_ms(t.created_at.as_deref()),
        due_at_ms: t.due_date.as_deref().and_then(super::parse_due_date_ms),
        project_ids: if t.project_id.is_empty() {
            Vec::new()
        } else {
            vec![t.project_id]
        },
        ..Default::default()
    })
}

/// Encode the bounded provider route without selecting an account authority.
/// The shared HTTP operation joins this relative path to its admitted base URL.
fn api_path(path: &str) -> Result<String, IssueError> {
    super::http::ensure_dynamic_input(path)?;
    let (route, query) = path.split_once('?').unwrap_or((path, ""));
    let route = route.trim_start_matches('/');
    for segment in route.split('/') {
        super::identity::builtin_segment(segment, "Kaneo route segment")
            .map_err(IssueError::Parse)?;
    }
    // This URL is only an encoder; its authority is never sent to a client.
    let mut encoded = reqwest::Url::parse("http://path.invalid/").expect("static encoder URL");
    encoded.set_path(&format!("/api/{route}"));
    if !query.is_empty() {
        let mut pairs = encoded.query_pairs_mut();
        for pair in query.split('&') {
            let (key, value) = pair.split_once('=').ok_or_else(|| {
                IssueError::Parse("Kaneo query must contain key=value pairs".into())
            })?;
            super::identity::builtin_segment(key, "Kaneo query key").map_err(IssueError::Parse)?;
            super::identity::builtin_segment(value, "Kaneo query value")
                .map_err(IssueError::Parse)?;
            pairs.append_pair(key, value);
        }
    }
    let mut result = encoded.path().to_owned();
    if let Some(query) = encoded.query() {
        result.push('?');
        result.push_str(query);
    }
    Ok(result)
}

fn checked_id<'a>(raw: &'a str, label: &str) -> Result<&'a str, IssueError> {
    super::identity::kaneo_id(raw, label).map_err(IssueError::Parse)
}

fn checked_task_id(raw: &str) -> Result<&str, IssueError> {
    checked_id(raw.strip_prefix("kaneo:").unwrap_or(raw), "Kaneo task id")
}

fn partial_update(
    applied: &[&'static str],
    unapplied: &[&'static str],
    unverified: &[&'static str],
    source: IssueError,
) -> IssueError {
    IssueError::PartialUpdate {
        applied: applied.to_vec(),
        unapplied: unapplied.to_vec(),
        unverified: unverified.to_vec(),
        source: Box::new(source),
    }
}

/// Fetch a project's columns and resolve the column slug whose derived status
/// matches `target` (used to translate an [`IssueStatus`] update back into the
/// project-scoped column Kaneo expects). Returns `None` when the project has no
/// matching column; otherwise the slug and the status that column maps to.
async fn resolve_status_slug(
    op: &mut TrackerHttpOperation<'_>,
    project_id: &str,
    target: IssueStatus,
) -> Result<Option<(String, IssueStatus)>, IssueError> {
    checked_id(project_id, "Kaneo project id")?;
    let board: BoardResp =
        KaneoBackend::get(op, &format!("task/tasks/{project_id}?limit=1")).await?;
    // Prefer an exact status match; fall back to a Done→final column.
    let mut fallback_final: Option<String> = None;
    for col in &board.data.columns {
        checked_id(&col.slug, "Kaneo status slug")?;
        if map_column_status(&col.slug, &col.name, col.is_final) == target {
            return Ok(Some((col.slug.clone(), target)));
        }
        if col.is_final && fallback_final.is_none() {
            fallback_final = Some(col.slug.clone());
        }
    }
    Ok(if matches!(target, IssueStatus::Done) {
        fallback_final.map(|slug| (slug, IssueStatus::Done))
    } else {
        None
    })
}

/// Map a fetched task's column slug to a status through its project's board.
/// A bare task carries only the slug, so a final column with an unrecognised
/// slug (e.g. `deployed`) would otherwise read as Backlog. Costs one request;
/// a task without a project id falls back to the slug-only heuristic.
async fn column_status_for_slug(
    op: &mut TrackerHttpOperation<'_>,
    project_id: &str,
    slug: &str,
) -> Result<IssueStatus, IssueError> {
    if project_id.is_empty() {
        return Ok(map_column_status(slug, slug, false));
    }
    checked_id(project_id, "Kaneo project id")?;
    let board: BoardResp =
        KaneoBackend::get(op, &format!("task/tasks/{project_id}?limit=1")).await?;
    Ok(status_from_columns(&board.data.columns, slug))
}

// ---- project-management extras (Kaneo-specific board / project browsing) ----

impl KaneoBackend {
    fn require_workspace(&self) -> Result<&str, IssueError> {
        self.workspace_id.as_deref().ok_or_else(|| {
            IssueError::Api("this action requires a configured Kaneo workspace_id".into())
        })
    }

    /// Every project in the configured workspace.
    pub async fn list_projects(&self) -> Result<Vec<KaneoProjectInfo>, IssueError> {
        let http = self.http().await?;
        let mut op = http.operation();
        op.prepare().await?;
        let ws = self.require_workspace()?;
        checked_id(ws, "Kaneo workspace id")?;
        let projects: Vec<KaneoProject> =
            Self::get(&mut op, &format!("project?workspaceId={ws}")).await?;
        projects
            .into_iter()
            .map(|p| {
                checked_id(&p.id, "Kaneo project id")?;
                Ok(KaneoProjectInfo {
                    id: p.id,
                    name: p.name,
                    slug: p.slug,
                })
            })
            .collect()
    }

    /// A project's board: columns (in order) each with their issues.
    pub async fn board(&self, project_id: &str) -> Result<Vec<KaneoColumnInfo>, IssueError> {
        let http = self.http().await?;
        let mut op = http.operation();
        op.prepare().await?;
        checked_id(project_id, "Kaneo project id")?;
        let board: BoardResp =
            Self::get(&mut op, &format!("task/tasks/{project_id}?limit=100")).await?;
        let ws = board.data.workspace_id.clone();
        board
            .data
            .columns
            .into_iter()
            .map(|c| {
                let status = map_column_status(&c.slug, &c.name, c.is_final);
                let issues = c
                    .tasks
                    .into_iter()
                    .map(|t| task_to_domain(t, status, &self.base_url, ws.as_deref()))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(KaneoColumnInfo {
                    name: c.name,
                    slug: c.slug,
                    is_final: c.is_final,
                    issues,
                })
            })
            .collect()
    }

    /// Move a task to another project (and optionally a target column/status).
    pub async fn move_task(
        &self,
        id: &str,
        dest_project: &str,
        dest_status: Option<&str>,
    ) -> Result<(), IssueError> {
        let http = self.http().await?;
        let mut op = http.operation();
        op.prepare().await?;
        let task_id = checked_task_id(id)?;
        checked_id(dest_project, "Kaneo destination project id")?;
        let mut body = serde_json::json!({ "destinationProjectId": dest_project });
        if let Some(s) = dest_status {
            body["destinationStatus"] = serde_json::json!(s);
        }
        let _: serde_json::Value = Self::send_body(
            &mut op,
            reqwest::Method::PUT,
            &format!("task/move/{task_id}"),
            &body,
        )
        .await?;
        Ok(())
    }
}

impl KaneoBackend {
    async fn list_issues_with_op(
        &self,
        op: &mut TrackerHttpOperation<'_>,
        filter: &IssueFilter,
    ) -> Result<Vec<Issue>, IssueError> {
        // Resolve the user before enumerating workspace projects: under
        // API-key auth every `assignee_me` listing ends unresolved, so the
        // project listing would be a wasted request on each refresh.
        match (&self.project_id, &self.workspace_id) {
            (Some(pid), _) => {
                checked_id(pid, "Kaneo project id")?;
            }
            (None, Some(ws)) => {
                checked_id(ws, "Kaneo workspace id")?;
            }
            (None, None) => return Ok(Vec::new()),
        }
        let mut unresolved_user = false;
        let assignee = if filter.assignee_me {
            // Under API-key auth the session has no user. Listing without the
            // narrowing would pass off everyone's tasks as "mine", so report an
            // empty partial list instead.
            match self.current_user_id(op).await {
                Ok(Some(uid)) => Some(uid),
                Ok(None) => {
                    return Err(IssueError::PartialList {
                        issues: Vec::new(),
                        reason: "Kaneo could not resolve the current user",
                    });
                }
                Err(_) => {
                    // An unsuccessful session request must not hide a project
                    // discovery failure (for example a rejected token). Defer
                    // the unresolved-user result until discovery has run.
                    unresolved_user = true;
                    None
                }
            }
        } else {
            None
        };
        let projects = self.scope_project_ids(op).await?;
        if projects.is_empty() {
            return Ok(Vec::new());
        }
        if unresolved_user {
            return Err(IssueError::PartialList {
                issues: Vec::new(),
                reason: "Kaneo could not resolve the current user",
            });
        }
        let per_project = if filter.limit == 0 {
            100
        } else {
            filter.limit.min(100)
        };
        let mut all = Vec::new();
        let mut successful_projects = 0;
        let mut full_project_page = false;
        let mut first_error = None;
        for pid in projects {
            match self
                .project_issues(op, &pid, assignee.as_deref(), per_project)
                .await
            {
                Ok(issues) => {
                    successful_projects += 1;
                    full_project_page |= issues.len() >= per_project;
                    all.extend(issues);
                }
                Err(e @ IssueError::Timeout(_)) => return Err(e),
                Err(e) => {
                    tracing::warn!(project = %pid, error = %e, "kaneo project fetch failed");
                    if first_error.is_none() {
                        first_error = Some(e);
                    }
                }
            }
        }
        if successful_projects == 0
            && let Some(error) = first_error
        {
            return Err(error);
        }
        // Client-side status filter (Kaneo filters by a single column slug, not
        // our status buckets) + overall limit.
        if !filter.statuses.is_empty() {
            all.retain(|i| filter.statuses.contains(&i.status));
        }
        all.sort_by_key(|i| std::cmp::Reverse(i.updated_at_ms));
        if filter.limit > 0 {
            all.truncate(filter.limit);
        }
        if first_error.is_some() {
            return Err(IssueError::PartialList {
                issues: all,
                reason: "Kaneo project listing was incomplete",
            });
        }
        if full_project_page && (filter.limit == 0 || all.len() < filter.limit) {
            return Err(IssueError::PartialList {
                issues: all,
                reason: "Kaneo project page cap reached",
            });
        }
        Ok(all)
    }
}

impl IssueBackend for KaneoBackend {
    fn provider_id(&self) -> &str {
        "kaneo"
    }

    fn caps(&self) -> super::IssueCaps {
        super::IssueCaps {
            comments: true,
            labels: true,
            patch_status: true,
            patch_title: true,
            patch_assignee_me: false,
            patch_priority: true,
        }
    }

    /// The router downcasts through this for Kaneo-shaped board/project
    /// browsing (columns per project), which is not provider-agnostic.
    fn as_kaneo(&self) -> Option<&KaneoBackend> {
        Some(self)
    }

    fn list_issues<'a>(
        &'a self,
        filter: &'a IssueFilter,
    ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
        Box::pin(async move {
            let http = self.http().await?;
            let mut op = http.operation();
            op.prepare().await?;
            self.list_issues_with_op(&mut op, filter).await
        })
    }

    fn get_issue<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<IssueDetail, IssueError>> {
        Box::pin(async move {
            let http = self.http().await?;
            let mut op = http.operation();
            op.prepare().await?;
            let task_id = checked_task_id(id)?;
            let task: KaneoTask = Self::get(&mut op, &format!("task/{task_id}")).await?;
            // A bare task fetch has no column name or `isFinal`; read them from the board.
            let status = column_status_for_slug(&mut op, &task.project_id, &task.status).await?;
            let issue = task_to_domain(task, status, &self.base_url, self.workspace_id.as_deref())?;
            let comments: Vec<KaneoComment> =
                Self::get(&mut op, &format!("comment/{task_id}")).await?;
            let comments = comments
                .into_iter()
                .map(|c| IssueComment {
                    author: c.author_name.unwrap_or_else(|| "unknown".into()),
                    body: c.content,
                    created_at_ms: parse_ms(c.created_at.as_deref()),
                })
                .collect();
            Ok(IssueDetail {
                issue,
                comments,
                // The unpaged comment endpoint must succeed before reaching this result.
                comments_complete: true,
                // Kaneo returns the task's labels in one response.
                labels_complete: true,
            })
        })
    }

    fn create_issue<'a>(
        &'a self,
        draft: &'a IssueDraft,
    ) -> BoxFuture<'a, Result<Issue, IssueError>> {
        Box::pin(async move {
            let http = self.http().await?;
            let mut op = http.operation();
            op.prepare().await?;
            let project_id = draft
                .project_id
                .clone()
                .or_else(|| self.project_id.clone())
                .ok_or_else(|| {
                    IssueError::Api("Kaneo create requires a project id (config or draft)".into())
                })?;
            checked_id(&project_id, "Kaneo project id")?;
            // Initial column: the first column of the project's board.
            let board: BoardResp =
                Self::get(&mut op, &format!("task/tasks/{project_id}?limit=1")).await?;
            let status = board
                .data
                .columns
                .first()
                .map(|c| c.slug.clone())
                .unwrap_or_else(|| "to-do".into());

            #[derive(Serialize)]
            struct CreateBody<'a> {
                title: &'a str,
                description: &'a str,
                priority: &'static str,
                status: String,
            }
            let body = CreateBody {
                title: &draft.title,
                description: draft.body.as_deref().unwrap_or_default(),
                priority: priority_to_kaneo(draft.priority),
                status,
            };
            let created: KaneoTask = Self::send_body(
                &mut op,
                reqwest::Method::POST,
                &format!("task/{project_id}"),
                &body,
            )
            .await?;
            // Map through the board column (name + `isFinal`), as listings do.
            let status = status_from_columns(&board.data.columns, &created.status);
            task_to_domain(
                created,
                status,
                &self.base_url,
                self.workspace_id.as_deref(),
            )
        })
    }

    fn update_issue<'a>(
        &'a self,
        id: &'a str,
        patch: &'a IssuePatch,
    ) -> BoxFuture<'a, Result<Issue, IssueError>> {
        Box::pin(async move {
            let http = self.http().await?;
            let mut op = http.operation();
            op.prepare().await?;
            let task_id = checked_task_id(id)?;

            let mut requested = Vec::new();
            if patch.title.is_some() {
                requested.push("title");
            }
            if patch.priority.is_some() {
                requested.push("priority");
            }
            if patch.status.is_some() {
                requested.push("status");
            }
            let mut applied = Vec::new();

            if let Some(title) = &patch.title {
                #[derive(Serialize)]
                struct TitleBody<'a> {
                    title: &'a str,
                }
                let result: Result<serde_json::Value, IssueError> = Self::send_body(
                    &mut op,
                    reqwest::Method::PUT,
                    &format!("task/title/{task_id}"),
                    &TitleBody { title },
                )
                .await;
                if let Err(error) = result {
                    return Err(if applied.is_empty() {
                        error
                    } else {
                        partial_update(&applied, &requested[applied.len()..], &[], error)
                    });
                }
                applied.push("title");
            }

            if let Some(p) = patch.priority {
                #[derive(Serialize)]
                struct PrioBody {
                    priority: &'static str,
                }
                let result: Result<serde_json::Value, IssueError> = Self::send_body(
                    &mut op,
                    reqwest::Method::PUT,
                    &format!("task/priority/{task_id}"),
                    &PrioBody {
                        priority: priority_to_kaneo(p),
                    },
                )
                .await;
                if let Err(error) = result {
                    return Err(if applied.is_empty() {
                        error
                    } else {
                        partial_update(&applied, &requested[applied.len()..], &[], error)
                    });
                }
                applied.push("priority");
            }

            let mut status_slug = None;
            if let Some(status) = patch.status {
                // Resolve the target status to a project column slug first (needs
                // the task's project id).
                let task: KaneoTask = match Self::get(&mut op, &format!("task/{task_id}")).await {
                    Ok(task) => task,
                    Err(error) => {
                        return Err(if applied.is_empty() {
                            error
                        } else {
                            partial_update(&applied, &["status"], &[], error)
                        });
                    }
                };
                if let Err(error) = checked_id(&task.project_id, "Kaneo project id") {
                    return Err(if applied.is_empty() {
                        error
                    } else {
                        partial_update(&applied, &["status"], &[], error)
                    });
                }
                let (slug, column_status) =
                    match resolve_status_slug(&mut op, &task.project_id, status).await {
                        Ok(Some(resolved)) => resolved,
                        Ok(None) => {
                            let error = IssueError::Api("Kaneo status target unavailable".into());
                            return Err(if applied.is_empty() {
                                error
                            } else {
                                partial_update(&applied, &["status"], &[], error)
                            });
                        }
                        Err(error) => {
                            return Err(if applied.is_empty() {
                                error
                            } else {
                                partial_update(&applied, &["status"], &[], error)
                            });
                        }
                    };
                {
                    #[derive(Serialize)]
                    struct StatusBody {
                        status: String,
                    }
                    let result: Result<serde_json::Value, IssueError> = Self::send_body(
                        &mut op,
                        reqwest::Method::PUT,
                        &format!("task/status/{task_id}"),
                        &StatusBody {
                            status: slug.clone(),
                        },
                    )
                    .await;
                    if let Err(error) = result {
                        return Err(if applied.is_empty() {
                            error
                        } else {
                            partial_update(&applied, &["status"], &[], error)
                        });
                    }
                }
                status_slug = Some((task.project_id.clone(), slug, column_status));
                applied.push("status");
            }

            // Return the refreshed task.
            let task: KaneoTask = match Self::get(&mut op, &format!("task/{task_id}")).await {
                Ok(task) => task,
                Err(error) => {
                    return Err(if applied.is_empty() {
                        error
                    } else {
                        partial_update(&applied, &[], &[], error)
                    });
                }
            };
            let mut verified = Vec::new();
            let mut unverified = Vec::new();
            for field in applied {
                let matches = match field {
                    "title" => patch
                        .title
                        .as_deref()
                        .is_some_and(|title| task.title.trim() == title.trim()),
                    "priority" => patch
                        .priority
                        .is_some_and(|priority| map_priority(&task.priority) == priority),
                    "status" => status_slug.as_ref().is_some_and(|(project_id, slug, _)| {
                        task.project_id == *project_id && task.status == *slug
                    }),
                    _ => false,
                };
                if matches {
                    verified.push(field);
                } else {
                    unverified.push(field);
                }
            }
            if !unverified.is_empty() {
                return Err(partial_update(
                    &verified,
                    &[],
                    &unverified,
                    IssueError::Api("Kaneo did not apply the requested fields".into()),
                ));
            }
            // The verified status write already resolved its column; otherwise
            // read the task's column from the board (a bare slug lacks isFinal).
            let status = match status_slug {
                Some((_, _, status)) => status,
                None => match column_status_for_slug(&mut op, &task.project_id, &task.status).await
                {
                    Ok(status) => status,
                    Err(error) => {
                        return Err(if verified.is_empty() {
                            error
                        } else {
                            partial_update(&verified, &[], &[], error)
                        });
                    }
                },
            };
            task_to_domain(task, status, &self.base_url, self.workspace_id.as_deref())
        })
    }

    fn search<'a>(
        &'a self,
        query: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
        Box::pin(async move {
            let http = self.http().await?;
            let mut op = http.operation();
            op.prepare().await?;
            // Kaneo has no workspace-wide text search over REST that we rely on, so
            // list within scope and filter titles client-side.
            let filter = IssueFilter {
                limit: 0,
                ..Default::default()
            };
            let needle = query.to_ascii_lowercase();
            let filter_matches = |mut issues: Vec<Issue>| {
                issues.retain(|i| i.title.to_ascii_lowercase().contains(&needle));
                if limit > 0 {
                    issues.truncate(limit);
                }
                issues
            };
            match self.list_issues_with_op(&mut op, &filter).await {
                Ok(issues) => Ok(filter_matches(issues)),
                Err(IssueError::PartialList { issues, reason }) => Err(IssueError::PartialList {
                    issues: filter_matches(issues),
                    reason,
                }),
                Err(error) => Err(error),
            }
        })
    }

    fn add_comment<'a>(
        &'a self,
        id: &'a str,
        body: &'a str,
    ) -> BoxFuture<'a, Result<(), IssueError>> {
        Box::pin(async move {
            let http = self.http().await?;
            let mut op = http.operation();
            op.prepare().await?;
            let task_id = checked_task_id(id)?;
            #[derive(Serialize)]
            struct CommentBody<'a> {
                content: &'a str,
            }
            let _: serde_json::Value = Self::send_body(
                &mut op,
                reqwest::Method::POST,
                &format!("comment/{task_id}"),
                &CommentBody { content: body },
            )
            .await?;
            Ok(())
        })
    }

    fn attach_label<'a>(
        &'a self,
        id: &'a str,
        label: &'a str,
    ) -> BoxFuture<'a, Result<(), IssueError>> {
        Box::pin(async move {
            let http = self.http().await?;
            let mut op = http.operation();
            op.prepare().await?;
            let task_id = checked_task_id(id)?;
            let ws = self.require_workspace()?;
            checked_id(ws, "Kaneo workspace id")?;
            // Reuse an existing workspace label of the same name; otherwise create
            // it and assign in one shot (labels are workspace-scoped).
            let existing: Vec<KaneoLabelRow> =
                Self::get(&mut op, &format!("label/workspace/{ws}")).await?;
            if let Some(l) = existing.iter().find(|l| l.name.eq_ignore_ascii_case(label)) {
                checked_id(&l.id, "Kaneo label id")?;
                let _: serde_json::Value = Self::send_body(
                    &mut op,
                    reqwest::Method::PUT,
                    &format!("label/{}/task", l.id),
                    &serde_json::json!({ "taskId": task_id }),
                )
                .await?;
            } else {
                let _: serde_json::Value = Self::send_body(
                    &mut op,
                    reqwest::Method::POST,
                    "label",
                    &serde_json::json!({
                        "name": label,
                        "color": "#6b7280",
                        "workspaceId": ws,
                        "taskId": task_id,
                    }),
                )
                .await?;
            }
            Ok(())
        })
    }

    fn detach_label<'a>(
        &'a self,
        id: &'a str,
        label: &'a str,
    ) -> BoxFuture<'a, Result<(), IssueError>> {
        Box::pin(async move {
            let http = self.http().await?;
            let mut op = http.operation();
            op.prepare().await?;
            let task_id = checked_task_id(id)?;
            let on_task: Vec<KaneoLabelRow> =
                Self::get(&mut op, &format!("label/task/{task_id}")).await?;
            let Some(l) = on_task.iter().find(|l| l.name.eq_ignore_ascii_case(label)) else {
                return Err(IssueError::Api("Kaneo label target unavailable".into()));
            };
            checked_id(&l.id, "Kaneo label id")?;
            Self::delete_req(&mut op, &format!("label/{}/task", l.id)).await
        })
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct KaneoComment {
    #[serde(default)]
    content: String,
    #[serde(default)]
    author_name: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::extract::Request;
    use axum::http::{HeaderValue, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::any;
    use serde_json::json;
    use std::sync::Arc;

    async fn kaneo_fixture(
        responses: Vec<(String, StatusCode, String)>,
        project_id: Option<String>,
    ) -> (
        KaneoBackend,
        tokio::task::JoinHandle<()>,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let route_calls = Arc::clone(&calls);
        let responses = Arc::new(responses);
        let route_responses = Arc::clone(&responses);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |request: Request| {
                let route_calls = Arc::clone(&route_calls);
                let route_responses = Arc::clone(&route_responses);
                async move {
                    let path = request.uri().path().to_string();
                    let method_path = format!("{} {}", request.method(), request.uri());
                    route_calls.lock().unwrap().push(method_path.clone());
                    let (_, status, body) = route_responses
                        .iter()
                        .find(|(route, _, _)| route == &method_path)
                        .or_else(|| route_responses.iter().find(|(route, _, _)| route == &path))
                        .cloned()
                        .unwrap_or_else(|| {
                            (
                                method_path,
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "unconfigured fixture route".into(),
                            )
                        });
                    let mut response = (status, Body::from(body)).into_response();
                    response.headers_mut().insert(
                        reqwest::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    response
                }
            }));
            axum::serve(listener, app).await.unwrap();
        });
        let backend = KaneoBackend::new_with_budget(
            format!("http://{address}"),
            "kaneo-secret".into(),
            Some("ws-1".into()),
            project_id,
            Arc::new(TrackerHttpBudget::with_permits(1)),
        );
        (backend, server, calls)
    }

    static STORED_LOOKUPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static STORED_LOOKUP_THREAD: std::sync::Mutex<Option<std::thread::ThreadId>> =
        std::sync::Mutex::new(None);

    fn fixture_stored_token(base: &str) -> Option<String> {
        STORED_LOOKUPS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *STORED_LOOKUP_THREAD.lock().unwrap() = Some(std::thread::current().id());
        assert!(!base.ends_with('/'), "lookup gets the trimmed origin");
        Some("stored-fixture-token".into())
    }

    #[tokio::test]
    async fn stored_token_lookup_is_deferred_to_the_blocking_pool() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let route_seen = Arc::clone(&seen);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |request: Request| {
                let route_seen = Arc::clone(&route_seen);
                async move {
                    let auth = request
                        .headers()
                        .get(reqwest::header::AUTHORIZATION)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_string();
                    route_seen.lock().unwrap().push(auth);
                    let mut response = (StatusCode::OK, Body::from("[]")).into_response();
                    response.headers_mut().insert(
                        reqwest::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    response
                }
            }));
            axum::serve(listener, app).await.unwrap();
        });

        let backend = KaneoBackend::new_with_budget(
            format!("http://{address}/"),
            String::new(),
            Some("ws-1".into()),
            None,
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .with_stored_token_fallback(fixture_stored_token);
        assert_eq!(
            STORED_LOOKUPS.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "building the backend must not read the token store"
        );

        let filter = IssueFilter::default();
        assert!(backend.list_issues(&filter).await.unwrap().is_empty());
        assert!(backend.list_issues(&filter).await.unwrap().is_empty());

        assert_eq!(STORED_LOOKUPS.load(std::sync::atomic::Ordering::SeqCst), 1);
        let lookup_thread = STORED_LOOKUP_THREAD.lock().unwrap().expect("lookup ran");
        assert_ne!(
            lookup_thread,
            std::thread::current().id(),
            "the stored-token lookup must run off the event-loop thread"
        );
        assert_eq!(
            *seen.lock().unwrap(),
            ["Bearer stored-fixture-token", "Bearer stored-fixture-token"]
        );
        server.abort();
    }

    #[test]
    fn priority_maps_and_reverses() {
        assert_eq!(map_priority("urgent"), IssuePriority::Urgent);
        assert_eq!(map_priority("high"), IssuePriority::High);
        assert_eq!(map_priority("medium"), IssuePriority::Medium);
        assert_eq!(map_priority("low"), IssuePriority::Low);
        assert_eq!(map_priority("no-priority"), IssuePriority::None);
        assert_eq!(map_priority("weird"), IssuePriority::None);
        for p in [
            IssuePriority::Urgent,
            IssuePriority::High,
            IssuePriority::Medium,
            IssuePriority::Low,
        ] {
            assert_eq!(map_priority(priority_to_kaneo(p)), p, "round-trip {p:?}");
        }
        // None round-trips through the canonical "no-priority" slug.
        assert_eq!(priority_to_kaneo(IssuePriority::None), "no-priority");
        assert_eq!(map_priority("no-priority"), IssuePriority::None);
    }

    #[test]
    fn column_status_uses_is_final_then_name_heuristic() {
        // isFinal wins outright.
        assert_eq!(
            map_column_status("whatever", "Whatever", true),
            IssueStatus::Done
        );
        assert_eq!(
            map_column_status("in-progress", "In Progress", false),
            IssueStatus::InProgress
        );
        assert_eq!(
            map_column_status("to-do", "To Do", false),
            IssueStatus::Todo
        );
        assert_eq!(
            map_column_status("backlog", "Backlog", false),
            IssueStatus::Backlog
        );
        assert_eq!(map_column_status("done", "Done", false), IssueStatus::Done);
        assert_eq!(
            map_column_status("cancelled", "Cancelled", false),
            IssueStatus::Cancelled
        );
        assert_eq!(
            map_column_status("archived", "Archived", false),
            IssueStatus::Cancelled
        );
        assert_eq!(
            map_column_status("in-review", "In Review", false),
            IssueStatus::InProgress
        );
        // Unknown vocabulary defaults to Backlog.
        assert_eq!(
            map_column_status("frobnicate", "Frobnicate", false),
            IssueStatus::Backlog
        );
    }

    #[test]
    fn column_status_matches_whole_words_and_negations() {
        // Negated / prefixed forms must not land in the bucket of the word they
        // contain ("not started" ≠ started, "inactive" ≠ active, "undone" ≠ done).
        assert_eq!(
            map_column_status("not-started", "Not started", false),
            IssueStatus::Todo
        );
        assert_eq!(
            map_column_status("completely-blocked", "Completely blocked", false),
            IssueStatus::Backlog
        );
        assert_eq!(
            map_column_status("not-in-progress", "Not in progress", false),
            IssueStatus::Backlog
        );
        assert_eq!(
            map_column_status("unstarted", "Unstarted", false),
            IssueStatus::Todo
        );
        assert_eq!(
            map_column_status("inactive", "Inactive", false),
            IssueStatus::Backlog
        );
        assert_eq!(
            map_column_status("undone", "Undone", false),
            IssueStatus::Backlog
        );
        assert_eq!(
            map_column_status("incomplete", "Incomplete", false),
            IssueStatus::Backlog
        );
        // Whole-word stems and compact slugs still classify.
        assert_eq!(
            map_column_status("started", "Started", false),
            IssueStatus::InProgress
        );
        assert_eq!(
            map_column_status("active", "Active", false),
            IssueStatus::InProgress
        );
        assert_eq!(
            map_column_status("inprogress", "InProgress", false),
            IssueStatus::InProgress
        );
        assert_eq!(
            map_column_status("completed", "Completed", false),
            IssueStatus::Done
        );
        assert_eq!(
            map_column_status("wont-do", "Won't do", false),
            IssueStatus::Cancelled
        );
        assert_eq!(map_column_status("todo", "TODO", false), IssueStatus::Todo);
    }

    #[test]
    fn parse_ms_valid_and_invalid() {
        assert_eq!(parse_ms(Some("1970-01-01T00:00:02Z")), 2000);
        assert_eq!(parse_ms(Some("garbage")), 0);
        assert_eq!(parse_ms(None), 0);
    }

    #[test]
    fn board_response_flattens_to_issues() {
        let board: BoardResp = serde_json::from_value(json!({
            "data": {
                "workspaceId": "ws-1",
                "columns": [
                    {
                        "slug": "in-progress", "name": "In Progress", "isFinal": false,
                        "tasks": [{
                            "id": "t1", "number": 7, "title": "Ship it",
                            "description": "do the thing", "status": "in-progress",
                            "priority": "high", "projectId": "p1",
                            "assigneeName": "Fox Mulder",
                            "labels": [{ "name": "feature" }],
                            "createdAt": "1970-01-01T00:00:04Z"
                        }]
                    },
                    {
                        "slug": "done", "name": "Done", "isFinal": true,
                        "tasks": [{
                            "id": "t2", "number": 8, "title": "Old task",
                            "status": "done", "priority": "no-priority", "projectId": "p1"
                        }]
                    }
                ]
            }
        }))
        .unwrap();

        let mut issues = Vec::new();
        for col in board.data.columns {
            let status = map_column_status(&col.slug, &col.name, col.is_final);
            for t in col.tasks {
                issues.push(
                    task_to_domain(
                        t,
                        status,
                        "https://kaneo.example.com",
                        board.data.workspace_id.as_deref(),
                    )
                    .unwrap(),
                );
            }
        }
        assert_eq!(issues.len(), 2);
        let a = &issues[0];
        assert_eq!(a.id, "kaneo:t1");
        assert_eq!(a.number, "7");
        assert_eq!(a.provider, "kaneo");
        assert_eq!(a.title, "Ship it");
        assert_eq!(a.body.as_deref(), Some("do the thing"));
        assert_eq!(a.status, IssueStatus::InProgress);
        assert_eq!(a.priority, IssuePriority::High);
        assert_eq!(a.assignees, vec!["Fox Mulder".to_string()]);
        assert_eq!(a.labels, vec!["feature".to_string()]);
        assert_eq!(a.updated_at_ms, 4000);
        assert_eq!(a.project_ids, vec!["p1".to_string()]);
        assert!(
            a.url.contains("ws-1") && a.url.contains("p1") && a.url.contains("t1"),
            "url: {}",
            a.url
        );
        // Exercise the actual Kaneo producer output at the router/cache
        // identity boundary; task links legitimately carry `?task=`.
        assert!(
            crate::issue::validate_issue_identity(a).is_ok(),
            "url: {}",
            a.url
        );
        // The final column maps to Done regardless of name.
        assert_eq!(issues[1].status, IssueStatus::Done);
    }

    #[test]
    fn task_missing_optionals_tolerated() {
        let t: KaneoTask = serde_json::from_value(json!({
            "id": "bare",
            "status": "backlog",
            "priority": "low",
            "projectId": "p9"
        }))
        .unwrap();
        let issue = task_to_domain(t, IssueStatus::Backlog, "https://k", None).unwrap();
        // No `number` ⇒ number falls back to the opaque id.
        assert_eq!(issue.number, "bare");
        assert_eq!(issue.title, "");
        assert_eq!(issue.body, None);
        assert!(issue.assignees.is_empty());
        assert!(issue.labels.is_empty());
        assert_eq!(issue.updated_at_ms, 0);
    }

    #[test]
    fn url_falls_back_without_workspace() {
        let u = task_url("https://k", None, "p1", "t1");
        assert!(u.contains("/project/p1/") && u.contains("task=t1"), "{u}");
        assert!(!u.contains("//project"), "no empty workspace segment: {u}");
    }

    #[test]
    fn api_url_encodes_structured_query_and_rejects_traversal() {
        let encoded = api_path("task/tasks/p1?workspaceId=客户").unwrap();
        assert!(
            encoded.contains("workspaceId=%E5%AE%A2%E6%88%B7"),
            "{encoded}"
        );
        assert!(api_path("task/../secret").is_err());
        assert!(api_path("task/t?workspaceId=a%26evil%3Dx").is_err());
        assert!(api_path("task/t?workspaceId=a&evil=x").is_ok());
    }

    #[test]
    fn task_link_uses_url_segments_and_query_encoding() {
        let u = task_url("https://k", Some("ws/客户"), "p/1", "t#1");
        assert!(
            u.contains("/dashboard/ws%2F%E5%AE%A2%E6%88%B7/project/p%2F1/board"),
            "{u}"
        );
        assert!(u.ends_with("?task=t%231"), "{u}");
    }

    #[test]
    fn project_deserializes_name_and_slug() {
        let p: KaneoProject = serde_json::from_value(json!({
            "id": "p1", "name": "Web App", "slug": "web", "workspaceId": "ws-1"
        }))
        .unwrap();
        assert_eq!(p.id, "p1");
        assert_eq!(p.name, "Web App");
        assert_eq!(p.slug, "web");
        // Missing name/slug default to empty (tolerant).
        let bare: KaneoProject = serde_json::from_value(json!({ "id": "p2" })).unwrap();
        assert_eq!(bare.name, "");
        assert_eq!(bare.slug, "");
    }

    #[test]
    fn label_row_deserializes() {
        let l: KaneoLabelRow = serde_json::from_value(json!({
            "id": "l1", "name": "bug", "color": "#ff0000", "taskId": "t1"
        }))
        .unwrap();
        assert_eq!(l.id, "l1");
        assert_eq!(l.name, "bug");
    }
    #[tokio::test]
    async fn zero_list_limit_requests_one_hundred_tasks_per_project() {
        let (backend, server, calls) = kaneo_fixture(
            vec![(
                "/api/task/tasks/p1".into(),
                StatusCode::OK,
                json!({"data": {"columns": []}}).to_string(),
            )],
            Some("p1".into()),
        )
        .await;
        let result = backend.list_issues(&IssueFilter::default()).await;
        assert!(result.unwrap().is_empty());
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            ["GET /api/task/tasks/p1?limit=100"]
        );
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn update_success_is_verified_by_refetch() {
        // The final column's slug is not in the name heuristic, so the returned
        // status must come from the resolved column, not the bare slug.
        let task = json!({
            "id": "t1", "status": "deployed", "projectId": "p1", "title": "New title", "priority": "high"
        });
        let (backend, server, calls) = kaneo_fixture(
            vec![
                ("/api/task/title/t1".into(), StatusCode::OK, "{}".into()),
                ("/api/task/priority/t1".into(), StatusCode::OK, "{}".into()),
                ("/api/task/t1".into(), StatusCode::OK, task.to_string()),
                (
                    "/api/task/tasks/p1".into(),
                    StatusCode::OK,
                    deployed_board().to_string(),
                ),
                ("/api/task/status/t1".into(), StatusCode::OK, "{}".into()),
            ],
            Some("p1".into()),
        )
        .await;
        let result = backend
            .update_issue(
                "t1",
                &IssuePatch {
                    title: Some("New title".into()),
                    priority: Some(IssuePriority::High),
                    status: Some(IssueStatus::Done),
                    ..Default::default()
                },
            )
            .await;
        assert_eq!(
            result
                .as_ref()
                .map(|issue| issue.status)
                .expect("matching refetch should verify all writes"),
            IssueStatus::Done
        );
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            [
                "PUT /api/task/title/t1",
                "PUT /api/task/priority/t1",
                "GET /api/task/t1",
                "GET /api/task/tasks/p1?limit=1",
                "PUT /api/task/status/t1",
                "GET /api/task/t1",
            ]
        );
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn status_update_is_unverified_when_refetched_task_moved_projects() {
        let original = json!({
            "id": "t1", "status": "backlog", "projectId": "p1", "title": "Task"
        });
        let moved = json!({
            "id": "t1", "status": "deployed", "projectId": "p2", "title": "Task"
        });
        let (backend, server, calls) = kaneo_fixture(
            vec![
                ("/api/task/t1".into(), StatusCode::OK, original.to_string()),
                (
                    "/api/task/tasks/p1".into(),
                    StatusCode::OK,
                    deployed_board().to_string(),
                ),
                ("/api/task/status/t1".into(), StatusCode::OK, "{}".into()),
                ("/api/task/t1".into(), StatusCode::OK, moved.to_string()),
            ],
            Some("p1".into()),
        )
        .await;
        let result = backend
            .update_issue(
                "t1",
                &IssuePatch {
                    status: Some(IssueStatus::Done),
                    ..Default::default()
                },
            )
            .await;
        match result {
            Err(IssueError::PartialUpdate { unverified, .. }) => {
                assert_eq!(unverified, vec!["status"]);
            }
            other => panic!("expected an unverified status write, got {other:?}"),
        }
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            [
                "GET /api/task/t1",
                "GET /api/task/tasks/p1?limit=1",
                "PUT /api/task/status/t1",
                "GET /api/task/t1",
            ]
        );
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn created_task_status_uses_its_board_column_name() {
        // First column slug is opaque; its name says "To Do".
        let (backend, server, _) = kaneo_fixture(
            vec![
                (
                    "GET /api/task/tasks/p1?limit=1".into(),
                    StatusCode::OK,
                    json!({
                        "data": {"columns": [{"slug": "col-1", "name": "To Do", "isFinal": false}]}
                    })
                    .to_string(),
                ),
                (
                    "POST /api/task/p1".into(),
                    StatusCode::OK,
                    json!({ "id": "t9", "status": "col-1", "projectId": "p1", "title": "New" })
                        .to_string(),
                ),
            ],
            Some("p1".into()),
        )
        .await;
        let issue = backend
            .create_issue(&IssueDraft {
                title: "New".into(),
                body: None,
                priority: IssuePriority::None,
                project_id: None,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(issue.status, IssueStatus::Todo);
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn priority_failure_after_title_reports_partial_update() {
        let (backend, server, calls) = kaneo_fixture(
            vec![
                ("/api/task/title/t1".into(), StatusCode::OK, "{}".into()),
                (
                    "/api/task/priority/t1".into(),
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "failure".into(),
                ),
            ],
            Some("p1".into()),
        )
        .await;
        let result = backend
            .update_issue(
                "t1",
                &IssuePatch {
                    title: Some("New title".into()),
                    priority: Some(IssuePriority::High),
                    status: Some(IssueStatus::Done),
                    ..Default::default()
                },
            )
            .await;
        match result {
            Err(IssueError::PartialUpdate {
                applied,
                unapplied,
                unverified,
                ..
            }) => {
                assert_eq!(applied, vec!["title"]);
                assert_eq!(unapplied, vec!["priority", "status"]);
                assert!(unverified.is_empty());
            }
            other => panic!("expected partial update, got {other:?}"),
        }
        assert_eq!(calls.lock().unwrap().len(), 2);
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn mismatched_refetch_reports_unverified_fields() {
        let task = json!({
            "id": "t1", "status": "backlog", "projectId": "p1", "title": "Old title", "priority": "medium"
        });
        let (backend, server, _) = kaneo_fixture(
            vec![
                ("/api/task/title/t1".into(), StatusCode::OK, "{}".into()),
                ("/api/task/priority/t1".into(), StatusCode::OK, "{}".into()),
                ("/api/task/t1".into(), StatusCode::OK, task.to_string()),
            ],
            Some("p1".into()),
        )
        .await;
        let result = backend
            .update_issue(
                "t1",
                &IssuePatch {
                    title: Some("New title".into()),
                    priority: Some(IssuePriority::High),
                    ..Default::default()
                },
            )
            .await;
        match result {
            Err(IssueError::PartialUpdate {
                applied,
                unapplied,
                unverified,
                ..
            }) => {
                assert!(applied.is_empty());
                assert!(unapplied.is_empty());
                assert_eq!(unverified, vec!["title", "priority"]);
            }
            other => panic!("expected unverified fields, got {other:?}"),
        }
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn status_target_unavailable_after_title_is_partial() {
        let task =
            json!({"id": "t1", "status": "backlog", "projectId": "p1", "title": "New title"});
        let (backend, server, _) = kaneo_fixture(
            vec![
                ("/api/task/title/t1".into(), StatusCode::OK, "{}".into()),
                ("/api/task/t1".into(), StatusCode::OK, task.to_string()),
                (
                    "/api/task/tasks/p1".into(),
                    StatusCode::OK,
                    json!({"data": {"columns": []}}).to_string(),
                ),
            ],
            Some("p1".into()),
        )
        .await;
        let result = backend
            .update_issue(
                "t1",
                &IssuePatch {
                    title: Some("New title".into()),
                    status: Some(IssueStatus::InProgress),
                    ..Default::default()
                },
            )
            .await;
        match result {
            Err(IssueError::PartialUpdate {
                applied,
                unapplied,
                unverified,
                ..
            }) => {
                assert_eq!(applied, vec!["title"]);
                assert_eq!(unapplied, vec!["status"]);
                assert!(unverified.is_empty());
            }
            other => panic!("expected partial update, got {other:?}"),
        }
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    fn deployed_board() -> serde_json::Value {
        json!({
            "data": {"workspaceId": "ws-1", "columns": [
                {"slug": "to-do", "name": "To Do", "isFinal": false},
                {"slug": "deployed", "name": "Deployed", "isFinal": true}
            ]}
        })
    }

    #[tokio::test]
    async fn get_issue_maps_status_from_the_tasks_final_column() {
        let task = json!({
            "id": "t1", "status": "deployed", "projectId": "p1", "title": "Task"
        });
        let (backend, server, calls) = kaneo_fixture(
            vec![
                ("/api/task/t1".into(), StatusCode::OK, task.to_string()),
                (
                    "/api/task/tasks/p1".into(),
                    StatusCode::OK,
                    deployed_board().to_string(),
                ),
                ("/api/comment/t1".into(), StatusCode::OK, "[]".into()),
            ],
            Some("p1".into()),
        )
        .await;
        let detail = backend.get_issue("t1").await.unwrap();
        assert_eq!(detail.issue.status, IssueStatus::Done);
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            [
                "GET /api/task/t1",
                "GET /api/task/tasks/p1?limit=1",
                "GET /api/comment/t1",
            ]
        );
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn update_without_status_maps_status_from_the_tasks_final_column() {
        let task = json!({
            "id": "t1", "status": "deployed", "projectId": "p1", "title": "New title"
        });
        let (backend, server, calls) = kaneo_fixture(
            vec![
                ("/api/task/title/t1".into(), StatusCode::OK, "{}".into()),
                ("/api/task/t1".into(), StatusCode::OK, task.to_string()),
                (
                    "/api/task/tasks/p1".into(),
                    StatusCode::OK,
                    deployed_board().to_string(),
                ),
            ],
            Some("p1".into()),
        )
        .await;
        let issue = backend
            .update_issue(
                "t1",
                &IssuePatch {
                    title: Some("New title".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(issue.status, IssueStatus::Done);
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            [
                "PUT /api/task/title/t1",
                "GET /api/task/t1",
                "GET /api/task/tasks/p1?limit=1",
            ]
        );
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn assignee_me_without_a_session_user_never_lists_everyones_tasks() {
        let (backend, server, calls) = kaneo_fixture(
            vec![
                (
                    "/api/auth/get-session".into(),
                    StatusCode::OK,
                    json!({"session": null, "user": null}).to_string(),
                ),
                (
                    "/api/task/tasks/p1".into(),
                    StatusCode::OK,
                    cap_board(2, 0).to_string(),
                ),
            ],
            Some("p1".into()),
        )
        .await;
        let result = backend
            .list_issues(&IssueFilter {
                assignee_me: true,
                ..Default::default()
            })
            .await;
        match result {
            Err(IssueError::PartialList { issues, reason }) => {
                assert!(issues.is_empty(), "other people's tasks leaked: {issues:?}");
                assert_eq!(reason, "Kaneo could not resolve the current user");
            }
            other => panic!("expected an unresolved-user partial list, got {other:?}"),
        }
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            ["GET /api/auth/get-session"]
        );
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn assignee_me_without_a_session_user_skips_the_workspace_project_listing() {
        // Regression: the workspace's projects were listed before the session
        // lookup, a request thrown away on every refresh under API-key auth.
        let (backend, server, calls) = kaneo_fixture(
            vec![
                (
                    "/api/auth/get-session".into(),
                    StatusCode::OK,
                    json!({"session": null, "user": null}).to_string(),
                ),
                (
                    "/api/project".into(),
                    StatusCode::OK,
                    json!([{"id": "p1"}, {"id": "p2"}]).to_string(),
                ),
            ],
            None,
        )
        .await;
        let result = backend
            .list_issues(&IssueFilter {
                assignee_me: true,
                ..Default::default()
            })
            .await;
        assert!(
            matches!(&result, Err(IssueError::PartialList { issues, .. }) if issues.is_empty()),
            "{result:?}"
        );
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            ["GET /api/auth/get-session"]
        );
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn assignee_me_failed_session_and_workspace_listing_preserves_auth_failure() {
        // Regression: a failed session lookup used to become an empty partial
        // list before project discovery ran, hiding the server's 401.
        let (backend, server, calls) = kaneo_fixture(
            vec![
                (
                    "/api/auth/get-session".into(),
                    StatusCode::UNAUTHORIZED,
                    json!({"error": "unauthorized"}).to_string(),
                ),
                (
                    "/api/project".into(),
                    StatusCode::UNAUTHORIZED,
                    json!({"error": "unauthorized"}).to_string(),
                ),
            ],
            None,
        )
        .await;
        let result = backend
            .list_issues(&IssueFilter {
                assignee_me: true,
                ..Default::default()
            })
            .await;
        assert!(matches!(result, Err(IssueError::Auth(_))), "{result:?}");
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            [
                "GET /api/auth/get-session",
                "GET /api/project?workspaceId=ws-1",
            ]
        );
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn assignee_me_with_a_session_user_narrows_by_assignee() {
        let (backend, server, calls) = kaneo_fixture(
            vec![
                (
                    "/api/auth/get-session".into(),
                    StatusCode::OK,
                    json!({"user": {"id": "u1"}}).to_string(),
                ),
                (
                    "/api/task/tasks/p1".into(),
                    StatusCode::OK,
                    cap_board(2, 0).to_string(),
                ),
            ],
            Some("p1".into()),
        )
        .await;
        let issues = backend
            .list_issues(&IssueFilter {
                assignee_me: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(issues.len(), 2);
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            [
                "GET /api/auth/get-session",
                "GET /api/task/tasks/p1?limit=100&assigneeId=u1",
            ]
        );
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn failed_comment_read_is_returned_from_get_issue() {
        let task = json!({
            "id": "t1", "status": "backlog", "projectId": "p1", "title": "Task"
        });
        let (backend, server, calls) = kaneo_fixture(
            vec![
                ("/api/task/t1".into(), StatusCode::OK, task.to_string()),
                (
                    "/api/task/tasks/p1".into(),
                    StatusCode::OK,
                    deployed_board().to_string(),
                ),
                (
                    "/api/comment/t1".into(),
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "comment failure".into(),
                ),
            ],
            Some("p1".into()),
        )
        .await;
        let result = backend.get_issue("t1").await;
        assert!(matches!(result, Err(IssueError::Api(_))), "{result:?}");
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            [
                "GET /api/task/t1",
                "GET /api/task/tasks/p1?limit=1",
                "GET /api/comment/t1",
            ]
        );
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn failed_workspace_label_read_never_posts_a_duplicate() {
        let (backend, server, calls) = kaneo_fixture(
            vec![(
                "/api/label/workspace/ws-1".into(),
                StatusCode::INTERNAL_SERVER_ERROR,
                "label read failure".into(),
            )],
            Some("p1".into()),
        )
        .await;
        let result = backend.attach_label("t1", "bug").await;
        assert!(matches!(result, Err(IssueError::Api(_))), "{result:?}");
        let recorded = calls.lock().unwrap().clone();
        assert_eq!(recorded, ["GET /api/label/workspace/ws-1"]);
        assert!(!recorded.iter().any(|call| call.starts_with("POST ")));
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn selected_kaneo_account_reads_and_mutates_only_its_synthetic_board() {
        let response = vec![
            ("GET /api/task/tasks/p1?limit=100".into(), StatusCode::OK, json!({"data":{"workspaceId":"ws-1","columns":[{"slug":"todo","name":"To Do","tasks":[{"id":"t1","title":"Task","status":"todo","projectId":"p1"}]}]}}).to_string()),
            ("GET /api/task/tasks/p1?limit=1".into(), StatusCode::OK, json!({"data":{"workspaceId":"ws-1","columns":[{"slug":"todo","name":"To Do","tasks":[{"id":"t1","title":"Task","status":"todo","projectId":"p1"}]}]}}).to_string()),
            ("/api/task/p1".into(), StatusCode::OK, json!({"id":"created-1","title":"Created","status":"todo","projectId":"p1"}).to_string()),
            ("/api/comment/t1".into(), StatusCode::OK, "{}".into()),
            ("/api/label/workspace/ws-1".into(), StatusCode::OK, "[]".into()),
            ("/api/label".into(), StatusCode::OK, "{}".into()),
            ("/api/label/task/t1".into(), StatusCode::OK, json!([{"id":"label-1","name":"bug"}]).to_string()),
            ("/api/label/label-1/task".into(), StatusCode::OK, "{}".into()),
            ("/api/task/move/t1".into(), StatusCode::OK, "{}".into()),
        ];
        let (home, home_server, home_calls) =
            kaneo_fixture(response.clone(), Some("p1".into())).await;
        let (work, work_server, work_calls) = kaneo_fixture(response, Some("p1".into())).await;
        let mut router =
            crate::issue::IssueRouter::from_config(&thegn_core::config::IssuesConfig::default());
        router.push_backend("home".into(), Box::new(home)).unwrap();
        router.push_backend("work".into(), Box::new(work)).unwrap();
        let board = router
            .kaneo_for_account("work")
            .unwrap()
            .board("p1")
            .await
            .unwrap();
        assert_eq!(board[0].issues[0].id, "kaneo:t1");
        let issue_ref = thegn_core::issue::IssueRef::new("kaneo", "work", "kaneo:t1").unwrap();
        {
            router
                .create_issue_on(
                    &crate::issue::CreateTarget {
                        provider: "kaneo".into(),
                        account: Some("work".into()),
                    },
                    &IssueDraft {
                        title: "Created".into(),
                        project_id: Some("p1".into()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            router
                .add_comment_ref(&issue_ref, "synthetic")
                .await
                .unwrap();
            router.attach_label_ref(&issue_ref, "bug").await.unwrap();
            router.detach_label_ref(&issue_ref, "bug").await.unwrap();
            router
                .kaneo_for_account("work")
                .unwrap()
                .move_task("t1", "p2", None)
                .await
                .unwrap();
        }
        assert!(home_calls.lock().unwrap().is_empty());
        assert!(
            work_calls
                .lock()
                .unwrap()
                .iter()
                .any(|call| call == "PUT /api/task/move/t1")
        );
        for server in [home_server, work_server] {
            server.abort();
            assert!(server.await.unwrap_err().is_cancelled());
        }
    }

    /// A move checks both projects against one project listing, then reads the
    /// source board: it must not list the account's projects a second time.
    #[tokio::test]
    async fn account_move_lists_projects_once() {
        let board = json!({"data":{"workspaceId":"ws-1","columns":[{"slug":"todo","name":"To Do","tasks":[{"id":"t1","title":"Task","status":"todo","projectId":"p1"}]}]}});
        let (backend, server, calls) = kaneo_fixture(
            vec![
                (
                    "GET /api/project?workspaceId=ws-1".into(),
                    StatusCode::OK,
                    json!([{"id":"p1","name":"One"},{"id":"p2","name":"Two"}]).to_string(),
                ),
                (
                    "GET /api/task/tasks/p1?limit=100".into(),
                    StatusCode::OK,
                    board.to_string(),
                ),
                ("/api/task/move/t1".into(), StatusCode::OK, "{}".into()),
            ],
            Some("p1".into()),
        )
        .await;
        let mut router =
            crate::issue::IssueRouter::from_config(&thegn_core::config::IssuesConfig::default());
        router
            .push_backend("work".into(), Box::new(backend))
            .unwrap();
        router
            .kaneo_move_for_account("work", "p1", "t1", "p2", None)
            .await
            .unwrap();
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            [
                "GET /api/project?workspaceId=ws-1",
                "GET /api/task/tasks/p1?limit=100",
                "PUT /api/task/move/t1",
            ]
        );
        // A task that is not on the source board is still refused before the move.
        let missing = router
            .kaneo_move_for_account("work", "p1", "t9", "p2", None)
            .await;
        assert!(matches!(missing, Err(IssueError::Policy(_))), "{missing:?}");
        assert_eq!(calls.lock().unwrap().len(), 5);
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn failed_task_label_read_is_not_reported_as_a_missing_label() {
        let (backend, server, _) = kaneo_fixture(
            vec![(
                "/api/label/task/t1".into(),
                StatusCode::INTERNAL_SERVER_ERROR,
                "label read failure".into(),
            )],
            Some("p1".into()),
        )
        .await;
        let result = backend.detach_label("t1", "bug").await;
        match result {
            Err(IssueError::Api(message)) => {
                assert_eq!(message, "kaneo HTTP 500 Internal Server Error")
            }
            other => panic!("expected label read error, got {other:?}"),
        }
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn one_failed_project_returns_partial_rows_from_successful_projects() {
        let board = json!({
            "data": {"workspaceId": "ws-1", "columns": [{
                "slug": "todo", "name": "To Do", "tasks": [{
                    "id": "t1", "number": 1, "title": "Kept task",
                    "status": "todo", "projectId": "p1"
                }]
            }]}
        });
        let (backend, server, _) = kaneo_fixture(
            vec![
                (
                    "/api/project".into(),
                    StatusCode::OK,
                    json!([{"id": "p1"}, {"id": "p2"}]).to_string(),
                ),
                (
                    "/api/task/tasks/p1".into(),
                    StatusCode::OK,
                    board.to_string(),
                ),
                (
                    "/api/task/tasks/p2".into(),
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "project failure".into(),
                ),
            ],
            None,
        )
        .await;
        let result = backend.list_issues(&IssueFilter::default()).await;
        match result {
            Err(IssueError::PartialList { issues, reason }) => {
                assert_eq!(issues.len(), 1);
                assert_eq!(issues[0].id, "kaneo:t1");
                assert_eq!(reason, "Kaneo project listing was incomplete");
            }
            other => panic!("expected partial project listing, got {other:?}"),
        }
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    fn search_board() -> serde_json::Value {
        json!({
            "data": {"workspaceId": "ws-1", "columns": [{
                "slug": "todo", "name": "To Do", "tasks": [
                    {"id":"newest","number":3,"title":"unrelated","status":"todo","projectId":"p1","createdAt":"1970-01-01T00:00:09Z"},
                    {"id":"older-a","number":2,"title":"Fix needle A","status":"todo","projectId":"p1","createdAt":"1970-01-01T00:00:08Z"},
                    {"id":"older-b","number":1,"title":"needle B","status":"todo","projectId":"p1","createdAt":"1970-01-01T00:00:07Z"}
                ]
            }]}
        })
    }

    fn cap_board(todo_tasks: usize, done_tasks: usize) -> serde_json::Value {
        let tasks = |count: usize, status: &str| {
            (0..count)
                .map(|number| {
                    json!({
                        "id": format!("{status}-{number}"),
                        "number": number,
                        "title": "x",
                        "status": status,
                        "projectId": "p1"
                    })
                })
                .collect::<Vec<_>>()
        };
        json!({
            "data": {
                "workspaceId": "ws-1",
                "columns": [
                    { "slug": "todo", "name": "To Do", "tasks": tasks(todo_tasks, "todo") },
                    { "slug": "done", "name": "Done", "isFinal": true, "tasks": tasks(done_tasks, "done") }
                ]
            }
        })
    }

    #[tokio::test]
    async fn cap_full_project_page_with_no_limit_is_partial() {
        let (backend, server, _) = kaneo_fixture(
            vec![(
                "/api/task/tasks/p1".into(),
                StatusCode::OK,
                cap_board(100, 0).to_string(),
            )],
            Some("p1".into()),
        )
        .await;

        match backend.list_issues(&IssueFilter::default()).await {
            Err(IssueError::PartialList { issues, reason }) => {
                assert_eq!(issues.len(), 100);
                assert_eq!(reason, "Kaneo project page cap reached");
            }
            other => panic!("expected full-page partial list, got {other:?}"),
        }
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn cap_short_project_page_is_complete() {
        let (backend, server, _) = kaneo_fixture(
            vec![(
                "/api/task/tasks/p1".into(),
                StatusCode::OK,
                cap_board(3, 0).to_string(),
            )],
            Some("p1".into()),
        )
        .await;

        let issues = backend.list_issues(&IssueFilter::default()).await.unwrap();
        assert_eq!(issues.len(), 3);
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn cap_full_page_short_of_a_positive_limit_is_partial() {
        let board = cap_board(1, 2);
        let (backend, server, _) = kaneo_fixture(
            vec![(
                "/api/task/tasks/p1".into(),
                StatusCode::OK,
                board.to_string(),
            )],
            Some("p1".into()),
        )
        .await;

        match backend
            .list_issues(&IssueFilter {
                limit: 2,
                statuses: vec![IssueStatus::Todo],
                ..Default::default()
            })
            .await
        {
            Err(IssueError::PartialList { issues, reason }) => {
                assert_eq!(issues.len(), 1);
                assert_eq!(reason, "Kaneo project page cap reached");
            }
            other => panic!("expected filtered full-page partial list, got {other:?}"),
        }
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());

        let (backend, server, _) = kaneo_fixture(
            vec![(
                "/api/task/tasks/p1".into(),
                StatusCode::OK,
                board.to_string(),
            )],
            Some("p1".into()),
        )
        .await;
        let issues = backend
            .list_issues(&IssueFilter {
                limit: 2,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(issues.len(), 2);
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn list_exact_limit_equal_to_row_count_is_complete_not_partial() {
        for limit in [3usize, 5] {
            let (backend, server, calls) = kaneo_fixture(
                vec![(
                    "/api/task/tasks/p1".into(),
                    StatusCode::OK,
                    cap_board(3, 0).to_string(),
                )],
                Some("p1".into()),
            )
            .await;
            let issues = backend
                .list_issues(&IssueFilter {
                    limit,
                    ..Default::default()
                })
                .await
                .unwrap();
            assert_eq!(issues.len(), 3);
            assert_eq!(
                calls.lock().unwrap().as_slice(),
                [format!("GET /api/task/tasks/p1?limit={limit}")]
            );
            server.abort();
            assert!(server.await.unwrap_err().is_cancelled());
        }
    }

    #[tokio::test]
    async fn list_with_failed_comment_fetch_never_reports_empty_comments_as_complete() {
        // list_issues carries no comments at all: it must neither request the
        // comment endpoint nor be affected by its failure; the only path that
        // reports comments (get_issue) is covered by
        // failed_comment_read_is_returned_from_get_issue.
        let (backend, server, calls) = kaneo_fixture(
            vec![
                (
                    "/api/task/tasks/p1".into(),
                    StatusCode::OK,
                    cap_board(2, 0).to_string(),
                ),
                (
                    "/api/comment/todo-0".into(),
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "comment failure".into(),
                ),
            ],
            Some("p1".into()),
        )
        .await;
        let issues = backend.list_issues(&IssueFilter::default()).await.unwrap();
        assert_eq!(issues.len(), 2);
        assert!(
            calls
                .lock()
                .unwrap()
                .iter()
                .all(|call| !call.contains("/api/comment/")),
            "{:?}",
            calls.lock().unwrap()
        );
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn limit_one_requests_clamped_page_and_truncates() {
        let (backend, server, calls) = kaneo_fixture(
            vec![(
                "/api/task/tasks/p1".into(),
                StatusCode::OK,
                cap_board(2, 0).to_string(),
            )],
            Some("p1".into()),
        )
        .await;
        let issues = backend
            .list_issues(&IssueFilter {
                limit: 1,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(issues.len(), 1);
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            ["GET /api/task/tasks/p1?limit=1"]
        );
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn search_filters_titles_before_truncating_to_limit() {
        let (backend, server, calls) = kaneo_fixture(
            vec![(
                "/api/task/tasks/p1".into(),
                StatusCode::OK,
                search_board().to_string(),
            )],
            Some("p1".into()),
        )
        .await;
        let issues = backend.search("needle", 1).await.unwrap();
        assert_eq!(issues.len(), 1);
        assert!(issues[0].title.to_ascii_lowercase().contains("needle"));
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            ["GET /api/task/tasks/p1?limit=100"]
        );
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn search_limit_zero_returns_every_bounded_match() {
        let (backend, server, calls) = kaneo_fixture(
            vec![(
                "/api/task/tasks/p1".into(),
                StatusCode::OK,
                search_board().to_string(),
            )],
            Some("p1".into()),
        )
        .await;
        let issues = backend.search("needle", 0).await.unwrap();
        assert_eq!(issues.len(), 2);
        assert!(
            issues
                .iter()
                .all(|issue| issue.title.to_ascii_lowercase().contains("needle"))
        );
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            ["GET /api/task/tasks/p1?limit=100"]
        );
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn search_partial_project_listing_keeps_filtered_rows() {
        let mut board = search_board();
        board["data"]["columns"][0]["tasks"] = json!([
            {"id":"needle","number":1,"title":"needle task","status":"todo","projectId":"p1"},
            {"id":"other","number":2,"title":"other task","status":"todo","projectId":"p1"}
        ]);
        let (backend, server, _) = kaneo_fixture(
            vec![
                (
                    "/api/project".into(),
                    StatusCode::OK,
                    json!([{"id":"p1"},{"id":"p2"}]).to_string(),
                ),
                (
                    "/api/task/tasks/p1".into(),
                    StatusCode::OK,
                    board.to_string(),
                ),
                (
                    "/api/task/tasks/p2".into(),
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "project failure".into(),
                ),
            ],
            None,
        )
        .await;
        match backend.search("needle", 0).await {
            Err(IssueError::PartialList { issues, reason }) => {
                assert_eq!(issues.len(), 1);
                assert_eq!(issues[0].title, "needle task");
                assert_eq!(reason, "Kaneo project listing was incomplete");
            }
            other => panic!("expected filtered partial search, got {other:?}"),
        }
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn list_expansion_returns_budget_error_before_kaneo_project_fetch() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let route_calls = Arc::clone(&calls);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |_: Request| {
                let route_calls = Arc::clone(&route_calls);
                async move {
                    let call = route_calls.fetch_add(1, Ordering::SeqCst);
                    let body = if call == 0 {
                        json!([{"id": "project-1"}])
                    } else {
                        json!({"data": {"columns": []}})
                    };
                    let mut response =
                        (StatusCode::OK, Body::from(body.to_string())).into_response();
                    response.headers_mut().insert(
                        reqwest::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    response
                }
            }));
            axum::serve(listener, app).await.unwrap();
        });
        let budget = Arc::new(TrackerHttpBudget::with_permits(1));
        budget.expire_after_responses_for_test(1);
        let backend = KaneoBackend::new_with_budget(
            format!("http://{address}"),
            "kaneo-secret".into(),
            Some("workspace-1".into()),
            None,
            Arc::clone(&budget),
        );
        let result = backend
            .list_issues(&IssueFilter {
                limit: 1,
                ..Default::default()
            })
            .await;
        assert!(matches!(
            result,
            Err(IssueError::Timeout("operation deadline exceeded"))
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }
}
