//! Jira Cloud/Server REST backend.
//!
//! Auth: Jira Cloud uses Basic auth; Server/Data Center uses Basic auth or a
//! Bearer personal access token when the configured email/username is empty.
//! Jira Cloud uses `/rest/api/3/…`; Server/Data Center can use `/rest/api/2/…`.

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use thegn_core::issue::{
    Issue, IssueComment, IssueDetail, IssueDraft, IssueFilter, IssuePatch, IssuePriority,
    IssueStatus,
};

use super::http::{
    TrackerHttpBudget, TrackerHttpClient, TrackerHttpOperation, ensure_dynamic_input,
};
use super::{IssueBackend, IssueError};
use futures_util::future::BoxFuture;

pub struct JiraBackend {
    http: Option<TrackerHttpClient>,
    http_error: Option<&'static str>,
    /// Configured instance URL, retained for provider-independent browse links.
    base_url: String,
    project_key: Option<String>,
    api_version: String,
    issue_type: String,
}

impl JiraBackend {
    pub fn new(
        base_url: String,
        email: String,
        api_token: String,
        project_key: Option<String>,
    ) -> Self {
        Self::new_with_budget(
            base_url,
            email,
            api_token,
            project_key,
            TrackerHttpBudget::process(),
        )
    }

    pub(crate) fn new_with_budget(
        base_url: String,
        email: String,
        api_token: String,
        project_key: Option<String>,
        budget: std::sync::Arc<TrackerHttpBudget>,
    ) -> Self {
        Self::new_with_options_and_budget(
            base_url,
            email,
            api_token,
            project_key,
            "3".into(),
            "Task".into(),
            budget,
        )
    }

    pub(crate) fn new_with_options_and_budget(
        base_url: String,
        email: String,
        api_token: String,
        project_key: Option<String>,
        api_version: String,
        issue_type: String,
        budget: std::sync::Arc<TrackerHttpBudget>,
    ) -> Self {
        let auth = if api_version == "2" && email.is_empty() {
            format!("Bearer {api_token}")
        } else {
            let creds = format!("{email}:{api_token}");
            format!("Basic {}", B64.encode(creds.as_bytes()))
        };
        let (http, http_error) = match TrackerHttpClient::new("jira", &base_url, auth, budget) {
            Ok(http) => (Some(http), None),
            Err(IssueError::Policy(message)) => (None, Some(message)),
            Err(_) => (None, Some("tracker HTTP client configuration failed")),
        };
        JiraBackend {
            http,
            http_error,
            base_url,
            project_key,
            api_version,
            issue_type,
        }
    }

    fn api_path(&self, path: &str) -> String {
        format!(
            "/rest/api/{}/{}",
            self.api_version,
            path.trim_start_matches('/')
        )
    }

    fn http(&self) -> Result<&TrackerHttpClient, IssueError> {
        self.http.as_ref().ok_or_else(|| {
            IssueError::Policy(self.http_error.unwrap_or("tracker HTTP origin refused"))
        })
    }

    async fn get<R: for<'de> Deserialize<'de>>(
        &self,
        op: &mut TrackerHttpOperation<'_>,
        path: &str,
    ) -> Result<R, IssueError> {
        op.get(&self.api_path(path)).await
    }

    async fn post<B: Serialize, R: for<'de> Deserialize<'de>>(
        &self,
        op: &mut TrackerHttpOperation<'_>,
        path: &str,
        body: &B,
    ) -> Result<R, IssueError> {
        op.json(reqwest::Method::POST, &self.api_path(path), body)
            .await
    }

    async fn put<B: Serialize>(
        &self,
        op: &mut TrackerHttpOperation<'_>,
        path: &str,
        body: &B,
    ) -> Result<(), IssueError> {
        op.json_empty(reqwest::Method::PUT, &self.api_path(path), body)
            .await
            .map(|_| ())
    }

    async fn post_empty<B: Serialize>(
        &self,
        op: &mut TrackerHttpOperation<'_>,
        path: &str,
        body: &B,
    ) -> Result<(), IssueError> {
        op.json_empty(reqwest::Method::POST, &self.api_path(path), body)
            .await
    }
}

// ---- Jira JSON response shapes ----------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchResult {
    #[serde(default)]
    issues: Vec<JiraIssue>,
    #[serde(default)]
    total: Option<usize>,
    #[serde(default)]
    next_page_token: Option<String>,
    #[serde(default)]
    is_last: Option<bool>,
}

#[derive(Deserialize)]
struct JiraIssue {
    #[allow(dead_code)]
    id: String,
    key: String,
    #[serde(rename = "self")]
    _self_url: String,
    fields: JiraFields,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct JiraFields {
    summary: String,
    description: Option<serde_json::Value>,
    status: Option<JiraStatus>,
    priority: Option<JiraPriority>,
    assignee: Option<JiraUser>,
    labels: Vec<String>,
    #[serde(rename = "updated")]
    updated: Option<String>,
    /// Date-only `YYYY-MM-DD` (Jira's `duedate` field); absent when unset.
    duedate: Option<String>,
    comment: Option<JiraCommentSection>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraStatus {
    #[allow(dead_code)]
    name: String,
    status_category: Option<JiraStatusCategory>,
}

#[derive(Deserialize)]
struct JiraStatusCategory {
    key: String, // "new" | "indeterminate" | "done"
}

#[derive(Deserialize)]
struct JiraPriority {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraUser {
    display_name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraCommentSection {
    #[serde(default)]
    start_at: usize,
    #[serde(default)]
    #[allow(dead_code)]
    max_results: usize,
    #[serde(default)]
    total: Option<usize>,
    #[serde(default)]
    comments: Vec<JiraComment>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraComment {
    id: Option<String>,
    body: Option<serde_json::Value>,
    author: Option<JiraUser>,
    created: Option<String>,
}

#[derive(Deserialize)]
struct JiraTransitions {
    transitions: Vec<JiraTransition>,
}

#[derive(Deserialize)]
struct JiraTransition {
    id: String,
    #[serde(rename = "to")]
    to: JiraTransitionState,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraTransitionState {
    #[allow(dead_code)]
    status_category: Option<JiraStatusCategory>,
    #[allow(dead_code)]
    name: String,
}

fn map_jira_status(status: Option<&JiraStatus>) -> IssueStatus {
    let cat = status
        .and_then(|s| s.status_category.as_ref())
        .map(|c| c.key.as_str());
    match cat {
        Some("new") => IssueStatus::Todo,
        Some("indeterminate") => IssueStatus::InProgress,
        Some("done") => IssueStatus::Done,
        _ => IssueStatus::Backlog,
    }
}

fn target_status_category(status: IssueStatus) -> &'static str {
    match status {
        IssueStatus::Backlog | IssueStatus::Todo => "new",
        IssueStatus::InProgress => "indeterminate",
        IssueStatus::Done | IssueStatus::Cancelled => "done",
    }
}

fn jira_status_category(status: Option<&JiraStatus>) -> Option<&str> {
    status
        .and_then(|status| status.status_category.as_ref())
        .map(|category| category.key.as_str())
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

fn is_definitive_transition_rejection(error: &IssueError) -> bool {
    match error {
        IssueError::Auth(_) | IssueError::PermissionDenied(_) => true,
        IssueError::Api(message) => {
            jira_http_status(message).is_some_and(|status| matches!(status, 400 | 404 | 409 | 422))
        }
        _ => false,
    }
}

/// Extract the status code from the bounded HTTP diagnostic emitted by the
/// shared tracker client. `StatusCode`'s display includes a reason phrase on
/// current http versions, so parsing the entire suffix would misclassify a
/// definitive rejection such as `jira HTTP 400 Bad Request` as ambiguous.
fn jira_http_status(message: &str) -> Option<u16> {
    message
        .strip_prefix("jira HTTP ")
        .and_then(|status| status.split_ascii_whitespace().next())
        .and_then(|status| status.parse::<u16>().ok())
}

fn map_jira_priority(p: Option<&JiraPriority>) -> IssuePriority {
    match p.map(|p| p.name.as_str()) {
        Some("Highest") => IssuePriority::Urgent,
        Some("High") => IssuePriority::High,
        Some("Medium") => IssuePriority::Medium,
        Some("Low") => IssuePriority::Low,
        Some("Lowest") => IssuePriority::Low,
        _ => IssuePriority::None,
    }
}

/// Parse an RFC 3339 timestamp or Jira's `YYYY-MM-DDTHH:MM:SS.sss+HHMM` form.
fn parse_jira_datetime(s: &str) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .or_else(|| chrono::DateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f%z").ok())
}

fn parse_ms(s: Option<&str>) -> i64 {
    s.and_then(parse_jira_datetime)
        .map(|dt| dt.timestamp_millis())
        .unwrap_or(0)
}

/// ADF inline nodes carry their own whitespace: a word split across marks
/// (`un` + bold `believ` + `able`) is several sibling text nodes.
fn is_adf_inline(val: &serde_json::Value) -> bool {
    matches!(
        val.get("type").and_then(|t| t.as_str()),
        Some(
            "text"
                | "hardBreak"
                | "mention"
                | "emoji"
                | "inlineCard"
                | "mediaInline"
                | "date"
                | "status"
                | "placeholder"
        )
    )
}

fn extract_text(val: &serde_json::Value) -> String {
    match val {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Object(m) => {
            let node_type = m.get("type").and_then(|t| t.as_str());
            let attrs = m.get("attrs");
            match node_type {
                Some("mention" | "status") => {
                    if let Some(text) = attrs
                        .and_then(|attrs| attrs.get("text"))
                        .and_then(|text| text.as_str())
                    {
                        return text.to_string();
                    }
                }
                Some("emoji") => {
                    if let Some(text) = attrs
                        .and_then(|attrs| attrs.get("shortName"))
                        .and_then(|text| text.as_str())
                    {
                        return text.to_string();
                    }
                }
                Some("date") => {
                    if let Some(timestamp) = attrs
                        .and_then(|attrs| attrs.get("timestamp"))
                        .and_then(|timestamp| timestamp.as_str())
                    {
                        if let Some(date) = parse_jira_datetime(timestamp) {
                            return date.format("%Y-%m-%d").to_string();
                        }
                        if let Ok(milliseconds) = timestamp.parse::<i64>()
                            && let Some(date) =
                                chrono::DateTime::from_timestamp_millis(milliseconds)
                        {
                            return date.format("%Y-%m-%d").to_string();
                        }
                        return timestamp.to_string();
                    }
                }
                _ => {}
            }
            // Atlassian Document Format (ADF) — walk `content` array.
            if let Some(content) = m.get("content").and_then(|c| c.as_array()) {
                // Inline runs concatenate verbatim; block nodes stay separated.
                let separator = if !content.is_empty() && content.iter().all(is_adf_inline) {
                    ""
                } else {
                    " "
                };
                content
                    .iter()
                    .map(|child| {
                        if child.get("type").and_then(|t| t.as_str()) == Some("hardBreak") {
                            "\n".to_string()
                        } else {
                            extract_text(child)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(separator)
            } else if let Some(text) = m.get("text").and_then(|t| t.as_str()) {
                text.to_string()
            } else {
                String::new()
            }
        }
        serde_json::Value::Array(arr) => arr.iter().map(extract_text).collect::<Vec<_>>().join(" "),
        _ => String::new(),
    }
}

fn jira_issue_to_domain(ji: JiraIssue, configured_base_url: &str) -> Issue {
    let body = ji
        .fields
        .description
        .as_ref()
        .map(extract_text)
        .filter(|s| !s.is_empty());
    // The response's `self` link is untrusted; browse links stay on the
    // configured Jira origin and never inherit a response-controlled host.
    let url = jira_browse_url(configured_base_url, &ji.key);
    Issue {
        id: format!("jira:{}", ji.key),
        number: ji.key.clone(),
        provider: "jira".into(),
        title: ji.fields.summary,
        body,
        status: map_jira_status(ji.fields.status.as_ref()),
        priority: map_jira_priority(ji.fields.priority.as_ref()),
        assignees: ji
            .fields
            .assignee
            .map(|u| vec![u.display_name])
            .unwrap_or_default(),
        labels: ji.fields.labels,
        url,
        branch_hint: None,
        updated_at_ms: parse_ms(ji.fields.updated.as_deref()),
        due_at_ms: ji
            .fields
            .duedate
            .as_deref()
            .and_then(super::parse_due_date_ms),
        ..Default::default()
    }
}

fn jira_browse_url(configured_base_url: &str, key: &str) -> String {
    if super::identity::jira_key(key).is_err() {
        return String::new();
    }
    let Ok(mut base) = reqwest::Url::parse(configured_base_url) else {
        return String::new();
    };
    if !matches!(base.scheme(), "https" | "http")
        || base.host_str().is_none()
        || !base.username().is_empty()
        || base.password().is_some()
        || base.query().is_some()
        || base.fragment().is_some()
    {
        return String::new();
    }
    let path = format!("{}/browse/{key}", base.path().trim_end_matches('/'));
    base.set_path(&path);
    base.set_query(None);
    base.to_string()
}

fn checked_jira_key(raw: &str) -> Result<&str, IssueError> {
    super::identity::jira_key(raw).map_err(IssueError::Parse)
}

fn project_filter_jql(project: &str) -> Result<String, IssueError> {
    super::identity::jira_project(project).map_err(IssueError::Parse)?;
    Ok(format!("project = \"{project}\""))
}

fn jira_path(key: &str, suffix: &str) -> Result<String, IssueError> {
    checked_jira_key(key)?;
    if !matches!(suffix, "" | "/transitions" | "/comment") {
        return Err(IssueError::Parse(
            "Jira path suffix contains an unstructured delimiter".into(),
        ));
    }
    Ok(format!("issue/{key}{suffix}"))
}

fn append_jira_comments(existing: &mut Vec<JiraComment>, incoming: Vec<JiraComment>) {
    let mut ids: std::collections::HashSet<String> = existing
        .iter()
        .filter_map(|comment| comment.id.clone())
        .collect();
    for comment in incoming {
        if comment.id.as_ref().is_none_or(|id| ids.insert(id.clone())) {
            existing.push(comment);
        }
    }
}

const JIRA_ISSUE_FIELDS: &str =
    "summary,description,status,priority,assignee,labels,updated,duedate";
const JIRA_DETAIL_FIELDS: &str =
    "summary,description,status,priority,assignee,labels,updated,duedate,comment";
const MAX_LIST_PAGES: usize = 20;

struct PageReasons {
    deadline: &'static str,
    empty_before_total: &'static str,
    page_cap: &'static str,
    byte_cap: &'static str,
}

const LIST_REASONS: PageReasons = PageReasons {
    deadline: "Jira listing deadline exceeded",
    empty_before_total: "Jira returned an empty page before total",
    page_cap: "Jira listing page cap reached",
    byte_cap: "Jira listing response byte cap reached",
};

const SEARCH_REASONS: PageReasons = PageReasons {
    deadline: "Jira search deadline exceeded",
    empty_before_total: "Jira search returned an empty page before total",
    page_cap: "Jira search page cap reached",
    byte_cap: "Jira search response byte cap reached",
};

async fn collect_jira_pages(
    backend: &JiraBackend,
    op: &mut TrackerHttpOperation<'_>,
    base_url: &str,
    jql: &str,
    limit: usize,
    reasons: &PageReasons,
) -> Result<Vec<Issue>, IssueError> {
    let mut start_at = 0;
    let mut issues = Vec::new();
    let mut total = None;
    let mut next_page_token: Option<String> = None;
    let mut seen_keys = std::collections::HashSet::new();
    for page in 0..MAX_LIST_PAGES {
        let page_size = if limit == 0 {
            100
        } else {
            limit.saturating_sub(issues.len()).min(100)
        };
        if page_size == 0 {
            return Ok(issues);
        }
        let path = if backend.api_version == "2" {
            format!(
                "search?jql={}&fields={JIRA_ISSUE_FIELDS}&startAt={start_at}&maxResults={page_size}",
                urlencoding_simple(jql)
            )
        } else {
            let token = next_page_token
                .as_deref()
                .map(|token| format!("&nextPageToken={}", urlencoding_simple(token)))
                .unwrap_or_default();
            format!(
                "search/jql?jql={}&fields={JIRA_ISSUE_FIELDS}&maxResults={page_size}{token}",
                urlencoding_simple(jql)
            )
        };
        let result: SearchResult = match backend.get(op, &path).await {
            Ok(result) => result,
            Err(IssueError::Timeout(_)) if !issues.is_empty() => {
                return Err(IssueError::PartialList {
                    issues,
                    reason: reasons.deadline,
                });
            }
            Err(IssueError::BodyLimit(why))
                if why == super::http::OPERATION_BYTES_REASON && !issues.is_empty() =>
            {
                return Err(IssueError::PartialList {
                    issues,
                    reason: reasons.byte_cap,
                });
            }
            Err(error) => return Err(error),
        };
        total = result.total.or(total);
        let is_last = result.is_last.unwrap_or(false);
        next_page_token = result.next_page_token;
        let received = result.issues.len();
        for issue in result.issues {
            checked_jira_key(&issue.key)?;
            if seen_keys.insert(issue.key.clone()) {
                issues.push(jira_issue_to_domain(issue, base_url));
            }
        }
        if limit > 0 && issues.len() >= limit {
            issues.truncate(limit);
            return Ok(issues);
        }
        if received == 0 {
            if backend.api_version == "2" && total.is_some_and(|total| start_at < total) {
                return Err(IssueError::PartialList {
                    issues,
                    reason: reasons.empty_before_total,
                });
            }
            if backend.api_version == "3" && !is_last && next_page_token.is_some() {
                // A valid continuation token can point past an empty page.
                // Keep walking; the shared page cap still bounds the scan.
            } else {
                return Ok(issues);
            }
        }
        start_at += received;
        if backend.api_version == "2" && total.is_some_and(|total| start_at >= total) {
            return Ok(issues);
        }
        if backend.api_version == "3" && (is_last || next_page_token.is_none()) {
            return Ok(issues);
        }
        if page + 1 == MAX_LIST_PAGES {
            return Err(IssueError::PartialList {
                issues,
                reason: reasons.page_cap,
            });
        }
    }
    Ok(issues)
}

impl IssueBackend for JiraBackend {
    fn provider_id(&self) -> &str {
        "jira"
    }

    fn caps(&self) -> super::IssueCaps {
        super::IssueCaps {
            patch_status: true,
            patch_title: true,
            ..Default::default()
        }
    }

    fn list_issues<'a>(
        &'a self,
        filter: &'a IssueFilter,
    ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
        Box::pin(async move {
            let http = self.http()?;
            let mut op = http.operation();
            op.prepare().await?;
            if let Some(project_key) = self.project_key.as_deref() {
                ensure_dynamic_input(project_key)?;
            }
            if let Some(query) = filter.query.as_deref() {
                ensure_dynamic_input(query)?;
            }
            let mut jql_parts = Vec::new();

            if filter.assignee_me {
                jql_parts.push("assignee = currentUser()".to_string());
            }

            if let Some(proj) = &self.project_key {
                jql_parts.push(project_filter_jql(proj)?);
            }

            if !filter.statuses.is_empty() {
                jql_parts.push(status_category_jql(&filter.statuses));
            } else {
                // Default: active issues only.
                jql_parts.push(r#"statusCategory in ("To Do", "In Progress")"#.to_string());
            }

            if let Some(q) = &filter.query {
                jql_parts.push(format!("text ~ \"{}\"", escape_jql_str(q)));
            }

            let jql = if jql_parts.is_empty() {
                "ORDER BY updated DESC".to_string()
            } else {
                format!("{} ORDER BY updated DESC", jql_parts.join(" AND "))
            };

            collect_jira_pages(
                self,
                &mut op,
                &self.base_url,
                &jql,
                filter.limit,
                &LIST_REASONS,
            )
            .await
        })
    }

    fn get_issue<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<IssueDetail, IssueError>> {
        Box::pin(async move {
            let http = self.http()?;
            let mut op = http.operation();
            op.prepare().await?;
            let key = id.strip_prefix("jira:").unwrap_or(id);
            checked_jira_key(key)?;
            let mut ji: JiraIssue = self
                .get(
                    &mut op,
                    &format!("{}?fields={JIRA_DETAIL_FIELDS}", jira_path(key, "")?),
                )
                .await?;
            let mut comment_section = ji.fields.comment.take().unwrap_or(JiraCommentSection {
                start_at: 0,
                max_results: 0,
                total: None,
                comments: Vec::new(),
            });
            let embedded_count = comment_section.comments.len();
            let embedded = std::mem::take(&mut comment_section.comments);
            append_jira_comments(&mut comment_section.comments, embedded);
            if let Some(total) = comment_section.total
                && total > embedded_count
            {
                let mut start_at = comment_section.start_at.saturating_add(embedded_count);
                for page in 0..MAX_LIST_PAGES {
                    let path = format!(
                        "{}?startAt={start_at}&maxResults=100&orderBy=created",
                        jira_path(key, "/comment")?
                    );
                    let page_result: JiraCommentSection = self.get(&mut op, &path).await?;
                    let received = page_result.comments.len();
                    if received == 0 {
                        return Err(IssueError::Parse(
                            "Jira comment pagination incomplete: empty page before total".into(),
                        ));
                    }
                    append_jira_comments(&mut comment_section.comments, page_result.comments);
                    start_at = start_at.saturating_add(received);
                    if start_at >= total {
                        break;
                    }
                    if page + 1 == MAX_LIST_PAGES {
                        return Err(IssueError::Parse(
                            "Jira comment pagination incomplete: page cap reached".into(),
                        ));
                    }
                }
            }
            if let Some(total) = comment_section.total
                && comment_section.comments.len() < total
            {
                return Err(IssueError::Parse(format!(
                    "Jira comment pagination incomplete: duplicate or missing comments (received {}, expected {total})",
                    comment_section.comments.len()
                )));
            }
            let comments = comment_section
                .comments
                .into_iter()
                .map(|c| IssueComment {
                    author: c
                        .author
                        .as_ref()
                        .map(|a| a.display_name.clone())
                        .unwrap_or_else(|| "unknown".into()),
                    body: c.body.as_ref().map(extract_text).unwrap_or_default(),
                    created_at_ms: parse_ms(c.created.as_deref()),
                })
                .collect();
            checked_jira_key(&ji.key)?;
            Ok(IssueDetail {
                issue: jira_issue_to_domain(ji, &self.base_url),
                comments,
                // Incomplete comment paging returns an error before reaching this result.
                comments_complete: true,
                // Jira returns every label in the issue fields.
                labels_complete: true,
            })
        })
    }

    fn create_issue<'a>(
        &'a self,
        draft: &'a IssueDraft,
    ) -> BoxFuture<'a, Result<Issue, IssueError>> {
        Box::pin(async move {
            let http = self.http()?;
            let mut op = http.operation();
            op.prepare().await?;
            let project_key = self
                .project_key
                .as_deref()
                .or(draft.project_id.as_deref())
                .ok_or_else(|| {
                    IssueError::Api("Jira create requires a project key in config".into())
                })?;
            ensure_dynamic_input(project_key)?;
            ensure_dynamic_input(&draft.title)?;
            if let Some(body) = draft.body.as_deref() {
                ensure_dynamic_input(body)?;
            }
            ensure_dynamic_input(&self.issue_type)?;
            super::identity::jira_project(project_key).map_err(IssueError::Parse)?;

            // No priority leaves the project's scheme default in place: a
            // forced "Medium" overrides it and is rejected outright on
            // instances that renamed their priorities or hide the field.
            let priority_name = match draft.priority {
                IssuePriority::Urgent => Some("Highest"),
                IssuePriority::High => Some("High"),
                IssuePriority::Medium => Some("Medium"),
                IssuePriority::Low => Some("Low"),
                IssuePriority::None => None,
            };

            #[derive(Serialize)]
            struct CreateBody<'a> {
                fields: CreateFields<'a>,
            }
            #[derive(Serialize)]
            struct CreateFields<'a> {
                project: ProjectKey<'a>,
                summary: &'a str,
                #[serde(skip_serializing_if = "Option::is_none")]
                description: Option<serde_json::Value>,
                issuetype: IssueType<'a>,
                #[serde(skip_serializing_if = "Option::is_none")]
                priority: Option<PriorityName>,
            }
            #[derive(Serialize)]
            struct ProjectKey<'a> {
                key: &'a str,
            }
            #[derive(Serialize)]
            struct IssueType<'a> {
                name: &'a str,
            }
            #[derive(Serialize)]
            struct PriorityName {
                name: &'static str,
            }
            #[derive(Deserialize)]
            struct CreateResponse {
                key: String,
            }

            let body = CreateBody {
                fields: CreateFields {
                    project: ProjectKey { key: project_key },
                    summary: &draft.title,
                    // Empty descriptions are omitted rather than sent as an
                    // invalid ADF text node or a blank Server/Data Center value.
                    description: draft.body.as_deref().filter(|body| !body.is_empty()).map(
                        |body| {
                            if self.api_version == "2" {
                                serde_json::Value::String(body.to_string())
                            } else {
                                serde_json::json!({
                                    "type": "doc",
                                    "version": 1,
                                    "content": [{
                                        "type": "paragraph",
                                        "content": [{ "type": "text", "text": body }]
                                    }]
                                })
                            }
                        },
                    ),
                    issuetype: IssueType {
                        name: &self.issue_type,
                    },
                    priority: priority_name.map(|name| PriorityName { name }),
                },
            };

            let created: CreateResponse = self.post(&mut op, "issue", &body).await?;
            checked_jira_key(&created.key)?;
            let ji: JiraIssue = self
                .get(
                    &mut op,
                    &format!(
                        "{}?fields={JIRA_ISSUE_FIELDS}",
                        jira_path(&created.key, "")?
                    ),
                )
                .await?;
            checked_jira_key(&ji.key)?;
            Ok(jira_issue_to_domain(ji, &self.base_url))
        })
    }

    fn update_issue<'a>(
        &'a self,
        id: &'a str,
        patch: &'a IssuePatch,
    ) -> BoxFuture<'a, Result<Issue, IssueError>> {
        Box::pin(async move {
            let http = self.http()?;
            let mut op = http.operation();
            op.prepare().await?;
            let key = id.strip_prefix("jira:").unwrap_or(id);
            checked_jira_key(key)?;
            if let Some(title) = patch.title.as_deref() {
                ensure_dynamic_input(title)?;
            }

            let mut applied = Vec::new();

            // Title is cosmetic, idempotent, and reversible, so apply it before
            // the workflow transition. A title failure leaves status untouched.
            if let Some(title) = &patch.title {
                #[derive(Serialize)]
                struct UpdateBody {
                    fields: UpdateFields,
                }
                #[derive(Serialize)]
                struct UpdateFields {
                    summary: String,
                }
                self.put(
                    &mut op,
                    &jira_path(key, "")?,
                    &UpdateBody {
                        fields: UpdateFields {
                            summary: title.clone(),
                        },
                    },
                )
                .await?;
                applied.push("title");
            }

            // Status transitions can trigger irreversible workflow effects, so
            // they are the last mutation. If this fails after a title write,
            // retain the source error and report the field-level outcome.
            let mut unknown_transition = None;
            let mut unavailable_transition = None;
            if let Some(status) = patch.status {
                let target_cat = target_status_category(status);
                let transitions: JiraTransitions =
                    match self.get(&mut op, &jira_path(key, "/transitions")?).await {
                        Ok(transitions) => transitions,
                        Err(error) if !applied.is_empty() => {
                            return Err(partial_update(&applied, &["status"], &[], error));
                        }
                        Err(error) => return Err(error),
                    };
                let trans = transitions
                    .transitions
                    .iter()
                    .find(|t| {
                        t.to.status_category
                            .as_ref()
                            .map(|c| c.key == target_cat)
                            .unwrap_or(false)
                    })
                    .ok_or_else(|| {
                        IssueError::Api(format!(
                            "Jira transition target unavailable for {key}: {} ({target_cat})",
                            status.label()
                        ))
                    });
                match trans {
                    Ok(trans) => {
                        #[derive(Serialize)]
                        struct TransitionBody {
                            transition: TransitionId,
                        }
                        #[derive(Serialize)]
                        struct TransitionId {
                            id: String,
                        }
                        if let Err(error) = self
                            .post_empty(
                                &mut op,
                                &jira_path(key, "/transitions")?,
                                &TransitionBody {
                                    transition: TransitionId {
                                        id: trans.id.clone(),
                                    },
                                },
                            )
                            .await
                        {
                            if is_definitive_transition_rejection(&error) {
                                if !applied.is_empty() {
                                    return Err(partial_update(&applied, &["status"], &[], error));
                                }
                                return Err(error);
                            }
                            // A network, timeout, connection-reset, 5xx,
                            // redirect, or other intermediary failure does
                            // not prove that Jira did not receive the POST.
                            // Keep status out of `unapplied` until the
                            // existing final fetch disambiguates it.
                            unknown_transition = Some(error);
                        }
                        if unknown_transition.is_none() {
                            applied.push("status");
                        }
                    }
                    // Jira workflows rarely offer a transition into the
                    // issue's current status, so an issue that is already in
                    // the target category has no matching transition. Nothing
                    // is posted; the final fetch decides whether the status
                    // already holds or the target is genuinely unavailable.
                    Err(error) => unavailable_transition = Some(error),
                }
            }

            let ji: JiraIssue = match self
                .get(
                    &mut op,
                    &format!("{}?fields={JIRA_ISSUE_FIELDS}", jira_path(key, "")?),
                )
                .await
            {
                Ok(ji) => ji,
                Err(error) => {
                    return Err(if unavailable_transition.is_some() {
                        // The transition list succeeded, but the final fetch
                        // is what distinguishes an unavailable target from a
                        // refresh failure. Preserve the refresh's typed error.
                        if applied.is_empty() {
                            error
                        } else {
                            partial_update(&applied, &[], &["status"], error)
                        }
                    } else if let Some(post_error) = unknown_transition.take() {
                        // The POST's typed error is the strongest signal
                        // available for retry/backoff classification. The
                        // status is unverified: the existing fetch failed, so
                        // the caller must verify before retrying rather than
                        // treating status as safely retryable.
                        partial_update(&applied, &[], &["status"], post_error)
                    } else if applied.is_empty() {
                        error
                    } else {
                        partial_update(&applied, &[], &[], error)
                    });
                }
            };
            if let Err(error) = checked_jira_key(&ji.key) {
                return Err(if unavailable_transition.is_some() {
                    if applied.is_empty() {
                        error
                    } else {
                        partial_update(&applied, &[], &["status"], error)
                    }
                } else if let Some(post_error) = unknown_transition.take() {
                    partial_update(&applied, &[], &["status"], post_error)
                } else if applied.is_empty() {
                    error
                } else {
                    partial_update(&applied, &[], &[], error)
                });
            }
            let unavailable_status = unavailable_transition.is_some();
            let mut status_mismatch = false;
            if let Some(status) = patch.status {
                let target_cat = target_status_category(status);
                if jira_status_category(ji.fields.status.as_ref()) != Some(target_cat) {
                    status_mismatch = true;
                }
            }
            let title_mismatch = patch
                .title
                .as_deref()
                .is_some_and(|title| ji.fields.summary.trim() != title.trim());
            if status_mismatch || title_mismatch {
                let expected_category = patch
                    .status
                    .map(target_status_category)
                    .unwrap_or("unknown");
                let status_error = IssueError::Api(format!(
                    "Jira status verification failed for {key}: expected category {}",
                    expected_category
                ));
                let source = if status_mismatch {
                    unavailable_transition.unwrap_or(status_error)
                } else {
                    IssueError::Api("Jira did not apply the requested title".into())
                };
                let mut unapplied = Vec::new();
                let mut unverified = Vec::new();
                let mut verified_applied = applied.clone();
                if status_mismatch {
                    if unknown_transition.is_some() || unavailable_status {
                        unapplied.push("status");
                    } else {
                        verified_applied.retain(|field| *field != "status");
                        unverified.push("status");
                    }
                } else if patch.status.is_some() && !verified_applied.contains(&"status") {
                    // The final fetch confirmed the status after an ambiguous
                    // POST (or it already held), so report it as applied
                    // rather than dropping it from every outcome list.
                    verified_applied.push("status");
                }
                if title_mismatch {
                    verified_applied.retain(|field| *field != "title");
                    unverified.push("title");
                }
                if unavailable_status
                    && status_mismatch
                    && verified_applied.is_empty()
                    && unverified.is_empty()
                {
                    return Err(source);
                }
                return Err(partial_update(
                    &verified_applied,
                    &unapplied,
                    &unverified,
                    source,
                ));
            }
            Ok(jira_issue_to_domain(ji, &self.base_url))
        })
    }

    fn search<'a>(
        &'a self,
        query_str: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
        Box::pin(async move {
            let http = self.http()?;
            let mut op = http.operation();
            op.prepare().await?;
            ensure_dynamic_input(query_str)?;
            // Escape JQL string-literal metachars first, then percent-encode the
            // whole `text ~ "…"` clause so quotes/backslashes in the query neither
            // break the JQL nor the query string.
            let jql = format!(
                "text ~ \"{}\" ORDER BY updated DESC",
                escape_jql_str(query_str)
            );
            collect_jira_pages(self, &mut op, &self.base_url, &jql, limit, &SEARCH_REASONS).await
        })
    }
}

/// Build the `statusCategory in (...)` JQL clause for a set of domain statuses.
/// Filters on statusCategory, not status display names: category names
/// ("To Do"/"In Progress"/"Done") are fixed per Jira, whereas an instance may
/// rename its workflow statuses (Open/Resolved/…) — a `status in ("To Do")`
/// clause 400s the whole query on those.
fn status_category_jql(statuses: &[IssueStatus]) -> String {
    let cats_deduped: Vec<&str> = statuses
        .iter()
        .map(|s| match s {
            IssueStatus::Backlog | IssueStatus::Todo => "\"To Do\"",
            IssueStatus::InProgress => "\"In Progress\"",
            IssueStatus::Done | IssueStatus::Cancelled => "\"Done\"",
        })
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    format!("statusCategory in ({})", cats_deduped.join(", "))
}

/// Escape a user string for embedding inside a JQL double-quoted literal.
/// Escape Lucene query syntax first, then quote the result for JQL. JQL
/// backslashes must be doubled so Jira passes the Lucene escape through once.
fn escape_jql_str(s: &str) -> String {
    let mut lucene = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' | '+' | '-' | '&' | '|' | '!' | '(' | ')' | '{' | '}' | '[' | ']' | '^' | '~'
            | '*' | '?' | ':' => {
                lucene.push('\\');
                lucene.push(c);
            }
            _ => lucene.push(c),
        }
    }
    let mut out = String::with_capacity(lucene.len());
    for c in lucene.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(c),
        }
    }
    out
}

/// Minimal percent-encoding for JQL query strings (no external dep needed).
/// `+` and `=` are NOT in the pass-through set: since ' ' is emitted as '+', a
/// literal '+' must be percent-encoded (%2B) so the server doesn't decode it
/// back to a space; '=' (%3D) would otherwise be read as a query-param break.
fn urlencoding_simple(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '_' | '.' | '~' => out.push(c),
            ' ' => out.push('+'),
            _ => {
                for byte in c.to_string().as_bytes() {
                    write!(out, "%{byte:02X}").expect("writing to String cannot fail");
                }
            }
        }
    }
    out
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

    fn status(cat: &str) -> Option<JiraStatus> {
        serde_json::from_value(json!({
            "name": "whatever",
            "statusCategory": { "key": cat }
        }))
        .unwrap()
    }

    #[test]
    fn map_status_by_category_and_fallback() {
        assert_eq!(map_jira_status(status("new").as_ref()), IssueStatus::Todo);
        assert_eq!(
            map_jira_status(status("indeterminate").as_ref()),
            IssueStatus::InProgress
        );
        assert_eq!(map_jira_status(status("done").as_ref()), IssueStatus::Done);
        // Unknown category and a status with no category both fall back to Backlog.
        assert_eq!(
            map_jira_status(status("mystery").as_ref()),
            IssueStatus::Backlog
        );
        assert_eq!(map_jira_status(None), IssueStatus::Backlog);
    }

    #[test]
    fn map_priority_by_name_and_fallback() {
        let p = |name: &str| -> Option<JiraPriority> {
            serde_json::from_value(json!({ "name": name })).unwrap()
        };
        assert_eq!(
            map_jira_priority(p("Highest").as_ref()),
            IssuePriority::Urgent
        );
        assert_eq!(map_jira_priority(p("High").as_ref()), IssuePriority::High);
        assert_eq!(
            map_jira_priority(p("Medium").as_ref()),
            IssuePriority::Medium
        );
        assert_eq!(map_jira_priority(p("Low").as_ref()), IssuePriority::Low);
        assert_eq!(map_jira_priority(p("Lowest").as_ref()), IssuePriority::Low);
        assert_eq!(
            map_jira_priority(p("Trivial").as_ref()),
            IssuePriority::None
        );
        assert_eq!(map_jira_priority(None), IssuePriority::None);
    }

    #[test]
    fn parse_ms_valid_and_invalid() {
        assert_eq!(
            parse_ms(Some("1970-01-01T00:00:01Z")),
            1000,
            "one second past the epoch"
        );
        assert_eq!(
            parse_ms(Some("1970-01-01T00:00:01.000+0000")),
            1000,
            "Jira compact offset form"
        );
        assert_eq!(
            parse_ms(Some("1970-01-01T01:00:01.000+0100")),
            1000,
            "Jira compact offset form honors the offset"
        );
        assert_eq!(parse_ms(Some("not-a-date")), 0);
        assert_eq!(parse_ms(None), 0);
    }

    #[test]
    fn extract_text_walks_adf_and_handles_edges() {
        // A realistic ADF doc with nested paragraphs.
        let doc = json!({
            "type": "doc",
            "content": [
                { "type": "paragraph", "content": [{ "type": "text", "text": "Hello" }] },
                { "type": "paragraph", "content": [
                    { "type": "text", "text": "world " },
                    { "type": "text", "text": "again" }
                ]}
            ]
        });
        assert_eq!(extract_text(&doc), "Hello world again");
        // A bare string node round-trips.
        assert_eq!(extract_text(&json!("plain")), "plain");
        // An object that is neither content-bearing nor a text node is empty.
        assert_eq!(extract_text(&json!({ "type": "hardBreak" })), "");
        // Null / number nodes contribute nothing.
        assert_eq!(extract_text(&json!(null)), "");
        assert_eq!(extract_text(&json!(42)), "");
    }

    #[test]
    fn extract_text_keeps_marked_inline_runs_intact() {
        // Jira splits text into sibling nodes at every mark boundary; each
        // node carries its own whitespace, so no separator may be inserted.
        let doc = json!({
            "type": "doc",
            "content": [{ "type": "paragraph", "content": [
                { "type": "text", "text": "un" },
                { "type": "text", "text": "believ", "marks": [{ "type": "strong" }] },
                { "type": "text", "text": "able: call " },
                { "type": "text", "text": "foo", "marks": [{ "type": "code" }] },
                { "type": "text", "text": "()" },
                { "type": "hardBreak" },
                { "type": "text", "text": "next line" }
            ]}]
        });
        assert_eq!(extract_text(&doc), "unbelievable: call foo()\nnext line");
    }

    #[test]
    fn extract_text_keeps_inline_spacing_and_hard_breaks_with_media() {
        let doc = json!({
            "type": "doc",
            "content": [{ "type": "paragraph", "content": [
                { "type": "text", "text": "un" },
                { "type": "text", "text": "believ", "marks": [{ "type": "strong" }] },
                { "type": "text", "text": "able" },
                { "type": "hardBreak" },
                { "type": "text", "text": "next" },
                { "type": "mediaInline", "attrs": { "id": "attachment-1" } }
            ]}]
        });

        assert_eq!(extract_text(&doc), "unbelievable\nnext");
    }

    #[test]
    fn extract_text_renders_adf_mention_emoji_date_and_status_attributes() {
        let doc = json!({
            "type": "doc",
            "content": [{ "type": "paragraph", "content": [
                { "type": "text", "text": "ping " },
                { "type": "mention", "attrs": { "text": "@Dana" } },
                { "type": "text", "text": " " },
                { "type": "emoji", "attrs": { "shortName": ":thumbsup:" } },
                { "type": "text", "text": " " },
                { "type": "date", "attrs": { "timestamp": "2026-12-16T00:00:00.000Z" } },
                { "type": "text", "text": " " },
                { "type": "status", "attrs": { "text": "In Review" } }
            ]}]
        });

        assert_eq!(
            extract_text(&doc),
            "ping @Dana :thumbsup: 2026-12-16 In Review"
        );
        assert_eq!(
            extract_text(&json!({
                "type": "date",
                "attrs": { "timestamp": "1700000000000" }
            })),
            "2023-11-14"
        );
        assert_eq!(
            extract_text(&json!({
                "type": "date",
                "attrs": { "timestamp": "2026-12-16T00:30:00.000+0100" }
            })),
            "2026-12-16"
        );
    }

    #[test]
    fn issue_to_domain_maps_all_fields_and_derives_browse_url() {
        let ji: JiraIssue = serde_json::from_value(json!({
            "id": "10001",
            "key": "PROJ-7",
            "self": "https://myorg.atlassian.net/rest/api/3/issue/10001",
            "fields": {
                "summary": "Fix the thing",
                "description": {
                    "type": "doc",
                    "content": [{ "type": "paragraph",
                        "content": [{ "type": "text", "text": "details here" }] }]
                },
                "status": { "name": "In Progress",
                    "statusCategory": { "key": "indeterminate" } },
                "priority": { "name": "High" },
                "assignee": { "displayName": "Dana Scully" },
                "labels": ["bug", "p1"],
                "updated": "1970-01-01T00:00:02Z"
            }
        }))
        .unwrap();
        let issue = jira_issue_to_domain(ji, "https://jira.example");
        assert_eq!(issue.id, "jira:PROJ-7");
        assert_eq!(issue.number, "PROJ-7");
        assert_eq!(issue.provider, "jira");
        assert_eq!(issue.title, "Fix the thing");
        assert_eq!(issue.body.as_deref(), Some("details here"));
        assert_eq!(issue.status, IssueStatus::InProgress);
        assert_eq!(issue.priority, IssuePriority::High);
        assert_eq!(issue.assignees, vec!["Dana Scully".to_string()]);
        assert_eq!(issue.labels, vec!["bug".to_string(), "p1".to_string()]);
        assert_eq!(issue.url, "https://jira.example/browse/PROJ-7");
        assert_eq!(issue.updated_at_ms, 2000);
    }

    #[test]
    fn status_filter_uses_statuscategory_not_display_names() {
        // The clause must reference statusCategory (fixed names) — never a bare
        // `status in (...)` on renamable display names.
        let jql = status_category_jql(&[IssueStatus::Todo, IssueStatus::InProgress]);
        assert!(
            jql.starts_with("statusCategory in ("),
            "must filter on statusCategory, got: {jql}"
        );
        assert!(
            !jql.contains("status in ("),
            "must not use bare status: {jql}"
        );
        assert!(jql.contains("\"To Do\""));
        assert!(jql.contains("\"In Progress\""));
        // Backlog+Todo collapse to a single "To Do", Done+Cancelled to "Done".
        let all = status_category_jql(&[
            IssueStatus::Backlog,
            IssueStatus::Todo,
            IssueStatus::InProgress,
            IssueStatus::Done,
            IssueStatus::Cancelled,
        ]);
        assert_eq!(all.matches("\"To Do\"").count(), 1, "deduped: {all}");
        assert_eq!(all.matches("\"Done\"").count(), 1, "deduped: {all}");
    }

    #[test]
    fn project_filter_accepts_configured_project_without_issue_number() {
        assert_eq!(project_filter_jql("PROJ").unwrap(), "project = \"PROJ\"");
        assert!(project_filter_jql("PROJ-7").is_err());
    }

    #[test]
    fn urlencoding_percent_encodes_plus_and_equals() {
        // A literal '+' must become %2B (not pass through), else the server
        // decodes it as a space; '=' must become %3D; ' ' stays '+'.
        assert_eq!(urlencoding_simple("C++"), "C%2B%2B");
        assert_eq!(urlencoding_simple("a b"), "a+b");
        assert_eq!(urlencoding_simple("x=1"), "x%3D1");
        // Unreserved chars pass through untouched.
        assert_eq!(urlencoding_simple("A-z_0.~9"), "A-z_0.~9");
    }

    #[test]
    fn escape_jql_str_neutralizes_quote_backslash_newline() {
        assert_eq!(escape_jql_str(r#"say "hi""#), r#"say \"hi\""#);
        assert_eq!(escape_jql_str(r"trailing\"), r"trailing\\\\");
        assert_eq!(escape_jql_str("line1\nline2\rx"), "line1\\nline2\\rx");
        assert_eq!(escape_jql_str("plain"), "plain");
        assert_eq!(escape_jql_str(r"foo\("), format!("foo{}(", "\\".repeat(6)));
    }

    #[test]
    fn escape_jql_str_escapes_every_lucene_reserved_character() {
        for character in [
            '+', '-', '&', '|', '!', '(', ')', '{', '}', '[', ']', '^', '~', '*', '?', ':',
        ] {
            assert_eq!(
                escape_jql_str(&character.to_string()),
                format!("\\\\{character}")
            );
        }
    }

    #[test]
    fn issue_to_domain_tolerates_missing_optionals() {
        // Only the required key/self plus an empty fields object.
        let ji: JiraIssue = serde_json::from_value(json!({
            "id": "1",
            "key": "X-1",
            "self": "https://h.example/rest/api/3/issue/1",
            "fields": {}
        }))
        .unwrap();
        let issue = jira_issue_to_domain(ji, "https://jira.example");
        assert_eq!(issue.title, "");
        assert_eq!(issue.body, None, "empty description filtered to None");
        assert_eq!(issue.status, IssueStatus::Backlog);
        assert_eq!(issue.priority, IssuePriority::None);
        assert!(issue.assignees.is_empty());
        assert_eq!(issue.updated_at_ms, 0);
        assert_eq!(issue.url, "https://jira.example/browse/X-1");
    }

    #[test]
    fn constructor_admits_self_hosted_base_path() {
        let backend = JiraBackend::new_with_budget(
            "http://jira.lan:8080/company/jira".into(),
            "user@example.test".into(),
            "jira-test-token".into(),
            Some("PROJ".into()),
            std::sync::Arc::new(TrackerHttpBudget::with_permits(1)),
        );
        assert!(backend.http().is_ok());
    }

    #[derive(Clone)]
    struct FixtureResponse {
        status: StatusCode,
        body: String,
    }

    impl FixtureResponse {
        fn new(status: StatusCode, body: impl Into<String>) -> Self {
            Self {
                status,
                body: body.into(),
            }
        }
    }

    fn transition_fixture(category: &str) -> FixtureResponse {
        FixtureResponse::new(
            StatusCode::OK,
            json!({
                "transitions": [{
                    "id": "31",
                    "to": {
                        "name": "fixture status",
                        "statusCategory": { "key": category }
                    }
                }]
            })
            .to_string(),
        )
    }

    fn issue_fixture(summary: &str, category: &str) -> FixtureResponse {
        FixtureResponse::new(
            StatusCode::OK,
            json!({
                "id": "10001",
                "key": "PROJ-1",
                "self": "http://jira.example/rest/api/3/issue/10001",
                "fields": {
                    "summary": summary,
                    "status": {
                        "name": "fixture status",
                        "statusCategory": { "key": category }
                    }
                }
            })
            .to_string(),
        )
    }

    #[derive(Debug, Clone, PartialEq)]
    struct RecordedRequest {
        call: String,
        uri: String,
        body: serde_json::Value,
        authorization: String,
    }

    type RecordedCalls = Arc<std::sync::Mutex<Vec<RecordedRequest>>>;

    async fn spawn_recording_server(
        responses: Vec<FixtureResponse>,
    ) -> (String, RecordedCalls, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let responses = Arc::new(responses);
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let route_responses = Arc::clone(&responses);
        let route_calls = Arc::clone(&calls);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |request: Request| {
                let route_responses = Arc::clone(&route_responses);
                let route_calls = Arc::clone(&route_calls);
                async move {
                    let route = format!("{} {}", request.method(), request.uri().path());
                    let uri = request.uri().to_string();
                    let authorization = request
                        .headers()
                        .get(reqwest::header::AUTHORIZATION)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_string();
                    let body = axum::body::to_bytes(request.into_body(), 64 * 1024)
                        .await
                        .unwrap();
                    let body = serde_json::from_slice(&body).unwrap_or_default();
                    let call = {
                        let mut calls = route_calls.lock().unwrap();
                        let call = calls.len();
                        calls.push(RecordedRequest {
                            call: route,
                            uri,
                            body,
                            authorization,
                        });
                        call
                    };
                    let fixture = route_responses.get(call).cloned().unwrap_or_else(|| {
                        FixtureResponse::new(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "fixture response exhausted",
                        )
                    });
                    let has_json = !fixture.body.is_empty();
                    let mut response = (fixture.status, Body::from(fixture.body)).into_response();
                    if has_json {
                        response.headers_mut().insert(
                            reqwest::header::CONTENT_TYPE,
                            HeaderValue::from_static("application/json"),
                        );
                    }
                    response
                }
            }));
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{address}"), calls, server)
    }

    fn recording_backend(base_url: String) -> JiraBackend {
        JiraBackend::new_with_budget(
            base_url,
            "user@example.test".into(),
            "jira-secret".into(),
            None,
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
    }

    async fn run_update_recorded(
        patch: IssuePatch,
        responses: Vec<FixtureResponse>,
    ) -> (Result<Issue, IssueError>, Vec<RecordedRequest>) {
        let (base_url, calls, server) = spawn_recording_server(responses).await;
        let backend = recording_backend(base_url);
        let result = backend.update_issue("jira:PROJ-1", &patch).await;
        server.abort();
        let _ = server.await; // best-effort: reaping an aborted task; the join always yields Cancelled
        let calls = calls.lock().unwrap().clone();
        (result, calls)
    }

    async fn run_update(
        patch: IssuePatch,
        responses: Vec<FixtureResponse>,
    ) -> (Result<Issue, IssueError>, Vec<String>) {
        let (result, calls) = run_update_recorded(patch, responses).await;
        (
            result,
            calls.into_iter().map(|request| request.call).collect(),
        )
    }

    async fn run_list(
        filter: IssueFilter,
        responses: Vec<FixtureResponse>,
        api_version: &str,
        budget: Arc<TrackerHttpBudget>,
    ) -> (Result<Vec<Issue>, IssueError>, Vec<String>) {
        use std::sync::Mutex;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let route_calls = Arc::clone(&calls);
        let route_responses = Arc::new(responses);
        let response_fixture = Arc::clone(&route_responses);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |request: Request| {
                let route_calls = Arc::clone(&route_calls);
                let response_fixture = Arc::clone(&response_fixture);
                async move {
                    let mut recorded = route_calls.lock().unwrap();
                    let index = recorded.len();
                    recorded.push(request.uri().to_string());
                    drop(recorded);
                    let response = response_fixture
                        .get(index)
                        .or_else(|| response_fixture.last())
                        .expect("at least one Jira fixture response")
                        .clone();
                    let mut result = (response.status, Body::from(response.body)).into_response();
                    result.headers_mut().insert(
                        reqwest::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    result
                }
            }));
            axum::serve(listener, app).await.unwrap();
        });
        let backend = JiraBackend::new_with_options_and_budget(
            format!("http://{address}"),
            "user@example.test".into(),
            "jira-secret".into(),
            None,
            api_version.into(),
            "Task".into(),
            budget,
        );
        let result = backend.list_issues(&filter).await;
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        let calls = calls.lock().unwrap().clone();
        (result, calls)
    }

    async fn run_search(
        query: &str,
        limit: usize,
        responses: Vec<FixtureResponse>,
        api_version: &str,
        budget: Arc<TrackerHttpBudget>,
    ) -> (Result<Vec<Issue>, IssueError>, Vec<String>) {
        use std::sync::Mutex;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let route_calls = Arc::clone(&calls);
        let route_responses = Arc::new(responses);
        let response_fixture = Arc::clone(&route_responses);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |request: Request| {
                let route_calls = Arc::clone(&route_calls);
                let response_fixture = Arc::clone(&response_fixture);
                async move {
                    let mut recorded = route_calls.lock().unwrap();
                    let index = recorded.len();
                    recorded.push(request.uri().to_string());
                    drop(recorded);
                    let response = response_fixture
                        .get(index)
                        .or_else(|| response_fixture.last())
                        .expect("at least one Jira fixture response")
                        .clone();
                    let mut result = (response.status, Body::from(response.body)).into_response();
                    result.headers_mut().insert(
                        reqwest::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    result
                }
            }));
            axum::serve(listener, app).await.unwrap();
        });
        let backend = JiraBackend::new_with_options_and_budget(
            format!("http://{address}"),
            "user@example.test".into(),
            "jira-secret".into(),
            None,
            api_version.into(),
            "Task".into(),
            budget,
        );
        let result = backend.search(query, limit).await;
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        let calls = calls.lock().unwrap().clone();
        (result, calls)
    }

    async fn run_get(
        responses: Vec<FixtureResponse>,
    ) -> (Result<IssueDetail, IssueError>, Vec<String>) {
        use std::sync::Mutex;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let route_calls = Arc::clone(&calls);
        let route_responses = Arc::new(responses);
        let response_fixture = Arc::clone(&route_responses);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |request: Request| {
                let route_calls = Arc::clone(&route_calls);
                let response_fixture = Arc::clone(&response_fixture);
                async move {
                    let mut recorded = route_calls.lock().unwrap();
                    let index = recorded.len();
                    recorded.push(request.uri().to_string());
                    drop(recorded);
                    let response = response_fixture
                        .get(index)
                        .or_else(|| response_fixture.last())
                        .expect("at least one Jira fixture response")
                        .clone();
                    let mut result = (response.status, Body::from(response.body)).into_response();
                    result.headers_mut().insert(
                        reqwest::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    result
                }
            }));
            axum::serve(listener, app).await.unwrap();
        });
        let backend = JiraBackend::new_with_budget(
            format!("http://{address}"),
            "user@example.test".into(),
            "jira-secret".into(),
            None,
            Arc::new(TrackerHttpBudget::with_permits(1)),
        );
        let result = backend.get_issue("jira:PROJ-1").await;
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        let requests = calls.lock().unwrap().clone();
        (result, requests)
    }

    fn jira_comment(id: usize) -> serde_json::Value {
        json!({
            "id": id.to_string(),
            "body": format!("comment-{id}"),
            "created": "1970-01-01T00:00:00Z"
        })
    }

    fn jira_detail_with_comments(total: usize, start_at: usize, count: usize) -> FixtureResponse {
        let comments: Vec<_> = (start_at..start_at + count).map(jira_comment).collect();
        FixtureResponse::new(
            StatusCode::OK,
            json!({
                "id": "10001",
                "key": "PROJ-1",
                "self": "http://jira.example/rest/api/3/issue/10001",
                "fields": {
                    "summary": "Issue",
                    "comment": {
                        "startAt": start_at,
                        "maxResults": 100,
                        "total": total,
                        "comments": comments
                    }
                }
            })
            .to_string(),
        )
    }

    #[tokio::test]
    async fn get_issue_paginates_embedded_comments_to_total() {
        let embedded = jira_detail_with_comments(150, 0, 100);
        let page = FixtureResponse::new(
            StatusCode::OK,
            json!({
                "startAt": 100,
                "maxResults": 100,
                "total": 150,
                "comments": (100..150).map(jira_comment).collect::<Vec<_>>()
            })
            .to_string(),
        );
        let (result, requests) = run_get(vec![embedded, page]).await;
        let comments = result.unwrap().comments;
        assert_eq!(comments.len(), 150);
        for (index, comment) in comments.iter().enumerate() {
            assert_eq!(comment.body, format!("comment-{index}"));
        }
        assert_eq!(requests.len(), 2);
        assert!(requests[0].contains("comment"), "{}", requests[0]);
        assert!(
            requests[1].contains("issue/PROJ-1/comment"),
            "{}",
            requests[1]
        );
        assert!(requests[1].contains("startAt=100"), "{}", requests[1]);
    }

    #[tokio::test]
    async fn get_issue_deduplicates_comment_ids_in_first_seen_order() {
        let embedded = jira_detail_with_comments(3, 0, 2);
        let page = FixtureResponse::new(
            StatusCode::OK,
            json!({
                "startAt": 2,
                "maxResults": 100,
                "total": 3,
                "comments": [jira_comment(1), jira_comment(2)]
            })
            .to_string(),
        );
        let (result, requests) = run_get(vec![embedded, page]).await;
        let comments = result.unwrap().comments;
        assert_eq!(comments.len(), 3);
        assert_eq!(comments[0].body, "comment-0");
        assert_eq!(comments[1].body, "comment-1");
        assert_eq!(comments[2].body, "comment-2");
        assert_eq!(requests.len(), 2);
    }

    #[tokio::test]
    async fn get_issue_fails_closed_on_empty_comment_page_before_total() {
        let embedded = jira_detail_with_comments(3, 0, 2);
        let empty = FixtureResponse::new(
            StatusCode::OK,
            json!({"startAt": 2, "maxResults": 100, "total": 3, "comments": []}).to_string(),
        );
        let (result, requests) = run_get(vec![embedded, empty]).await;
        assert!(
            matches!(result, Err(IssueError::Parse(message)) if message.contains("comment pagination incomplete"))
        );
        assert_eq!(requests.len(), 2);
    }

    #[tokio::test]
    async fn get_issue_fails_closed_when_duplicate_pages_leave_comments_missing() {
        let embedded = jira_detail_with_comments(3, 0, 2);
        let duplicate_page = FixtureResponse::new(
            StatusCode::OK,
            json!({
                "startAt": 2,
                "maxResults": 100,
                "total": 3,
                "comments": [jira_comment(1), jira_comment(1)]
            })
            .to_string(),
        );
        let (result, requests) = run_get(vec![embedded, duplicate_page]).await;
        assert!(
            matches!(result, Err(IssueError::Parse(message)) if message.contains("duplicate or missing comments"))
        );
        assert_eq!(requests.len(), 2);
    }

    #[tokio::test]
    async fn get_issue_saturates_hostile_comment_offsets() {
        let embedded = FixtureResponse::new(
            StatusCode::OK,
            json!({
                "id": "10001",
                "key": "PROJ-1",
                "self": "http://jira.example/rest/api/3/issue/10001",
                "fields": {
                    "summary": "Issue",
                    "comment": {
                        "startAt": usize::MAX,
                        "maxResults": 100,
                        "total": 2,
                        "comments": [jira_comment(0)]
                    }
                }
            })
            .to_string(),
        );
        let page = FixtureResponse::new(
            StatusCode::OK,
            json!({
                "startAt": usize::MAX,
                "maxResults": 100,
                "total": 2,
                "comments": [jira_comment(1)]
            })
            .to_string(),
        );
        let (result, requests) = run_get(vec![embedded, page]).await;
        assert!(result.is_ok());
        assert_eq!(requests.len(), 2);
        let expected_start_at = format!("startAt={}", usize::MAX);
        assert!(requests[1].contains(expected_start_at.as_str()));
    }

    #[tokio::test]
    async fn get_issue_does_not_request_comments_when_embedded_total_is_satisfied() {
        let embedded = jira_detail_with_comments(2, 0, 2);
        let (result, requests) = run_get(vec![embedded]).await;
        assert_eq!(result.unwrap().comments.len(), 2);
        assert_eq!(requests.len(), 1);
    }

    fn jira_search_page(start_at: usize, total: usize, count: usize) -> FixtureResponse {
        let issues: Vec<_> = (start_at..start_at + count)
            .map(|number| {
                json!({
                    "id": number.to_string(),
                    "key": format!("PROJ-{}", number + 1),
                    "self": format!("http://jira.example/rest/api/3/issue/{number}"),
                    "fields": {"summary": format!("Issue {number}")}
                })
            })
            .collect();
        FixtureResponse::new(
            StatusCode::OK,
            json!({
                "startAt": start_at,
                "maxResults": 100,
                "total": total,
                "issues": issues
            })
            .to_string(),
        )
    }

    #[tokio::test]
    async fn search_follows_start_at_until_total_is_reached() {
        let (result, requests) = run_search(
            "needle",
            150,
            vec![
                jira_search_page(0, 150, 100),
                jira_search_page(100, 150, 50),
            ],
            "2",
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        assert_eq!(result.unwrap().len(), 150);
        assert_eq!(requests.len(), 2);
        assert!(requests[0].contains("startAt=0"), "{}", requests[0]);
        assert!(requests[1].contains("startAt=100"), "{}", requests[1]);
    }

    #[tokio::test]
    async fn cloud_search_uses_jql_endpoint_and_next_page_token_without_total() {
        let cloud_page = |key: &str, next_page_token: Option<&str>, is_last: bool| {
            let mut page = json!({
                "issues": [{
                    "id": key,
                    "key": key,
                    "self": "https://jira.example/rest/api/3/issue/1",
                    "fields": { "summary": key }
                }],
                "isLast": is_last
            });
            if let Some(token) = next_page_token {
                page["nextPageToken"] = json!(token);
            }
            FixtureResponse::new(StatusCode::OK, page.to_string())
        };
        let (result, requests) = run_search(
            "needle",
            0,
            vec![
                cloud_page("PROJ-1", Some("page two"), false),
                cloud_page("PROJ-2", None, true),
            ],
            "3",
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;

        let issues = result.unwrap();
        assert_eq!(
            issues
                .iter()
                .map(|issue| issue.number.as_str())
                .collect::<Vec<_>>(),
            ["PROJ-1", "PROJ-2"]
        );
        assert_eq!(requests.len(), 2);
        assert!(
            requests[0].starts_with("/rest/api/3/search/jql?"),
            "{}",
            requests[0]
        );
        assert!(
            requests[1].contains("nextPageToken=page+two"),
            "{}",
            requests[1]
        );
        assert!(
            requests.iter().all(|request| {
                request.contains("fields=summary") && !request.contains("comment")
            }),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn cloud_search_follows_token_after_empty_nonterminal_page() {
        let empty_page = FixtureResponse::new(
            StatusCode::OK,
            json!({
                "issues": [],
                "nextPageToken": "after-empty",
                "isLast": false
            })
            .to_string(),
        );
        let populated_page = FixtureResponse::new(
            StatusCode::OK,
            json!({
                "issues": [{
                    "id": "1",
                    "key": "PROJ-1",
                    "self": "https://jira.example/rest/api/3/issue/1",
                    "fields": { "summary": "Issue" }
                }],
                "isLast": true
            })
            .to_string(),
        );
        let (result, requests) = run_search(
            "needle",
            0,
            vec![empty_page, populated_page],
            "3",
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;

        assert_eq!(
            result
                .unwrap()
                .iter()
                .map(|issue| issue.number.as_str())
                .collect::<Vec<_>>(),
            ["PROJ-1"]
        );
        assert_eq!(requests.len(), 2);
        assert!(
            requests[1].contains("nextPageToken=after-empty"),
            "{}",
            requests[1]
        );
        assert!(
            requests.iter().all(|request| {
                request.contains("fields=summary") && !request.contains("comment")
            }),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn cloud_search_page_cap_keeps_collected_rows_as_partial() {
        let responses = (0..MAX_LIST_PAGES)
            .map(|page| {
                FixtureResponse::new(
                    StatusCode::OK,
                    json!({
                        "issues": [{
                            "id": page.to_string(),
                            "key": format!("PROJ-{}", page + 1),
                            "self": "https://jira.example/rest/api/3/issue/1",
                            "fields": { "summary": "Issue" }
                        }],
                        "nextPageToken": format!("page-{}", page + 1),
                        "isLast": false
                    })
                    .to_string(),
                )
            })
            .collect();
        let (result, requests) = run_search(
            "needle",
            0,
            responses,
            "3",
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;

        match result {
            Err(IssueError::PartialList { issues, reason }) => {
                assert_eq!(issues.len(), MAX_LIST_PAGES);
                assert_eq!(reason, "Jira search page cap reached");
            }
            other => panic!("expected capped partial search, got {other:?}"),
        }
        assert_eq!(requests.len(), MAX_LIST_PAGES);
        assert!(
            requests.iter().all(|request| {
                request.contains("fields=summary") && !request.contains("comment")
            }),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn search_dedupes_a_key_repeated_on_a_later_page() {
        let (result, requests) = run_search(
            "needle",
            0,
            vec![jira_search_page(0, 4, 2), jira_search_page(1, 4, 2)],
            "2",
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        let numbers = result
            .unwrap()
            .into_iter()
            .map(|issue| issue.number)
            .collect::<Vec<_>>();
        assert_eq!(numbers, ["PROJ-1", "PROJ-2", "PROJ-3"]);
        assert_eq!(requests.len(), 2);
    }

    #[tokio::test]
    async fn search_dedupes_before_counting_the_limit() {
        let (result, requests) = run_search(
            "needle",
            3,
            vec![jira_search_page(0, 10, 2), jira_search_page(1, 10, 2)],
            "2",
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        let numbers = result
            .unwrap()
            .into_iter()
            .map(|issue| issue.number)
            .collect::<Vec<_>>();
        assert_eq!(numbers, ["PROJ-1", "PROJ-2", "PROJ-3"]);
        assert_eq!(requests.len(), 2);
        assert!(requests[0].contains("maxResults=3"), "{}", requests[0]);
    }

    #[tokio::test]
    async fn search_limit_zero_requests_a_bounded_page() {
        let (result, requests) = run_search(
            "needle",
            0,
            vec![jira_search_page(0, 0, 0)],
            "2",
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        assert!(result.unwrap().is_empty());
        assert_eq!(requests.len(), 1);
        assert!(requests[0].contains("maxResults=100"), "{}", requests[0]);
        assert!(requests[0].contains("startAt=0"), "{}", requests[0]);
    }

    #[tokio::test]
    async fn search_truncates_rows_at_the_requested_limit() {
        let (result, requests) = run_search(
            "needle",
            1,
            vec![jira_search_page(0, 2, 2)],
            "2",
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        assert_eq!(result.unwrap().len(), 1);
        assert_eq!(requests.len(), 1);
        assert!(requests[0].contains("maxResults=1"), "{}", requests[0]);
    }

    #[tokio::test]
    async fn search_page_cap_returns_collected_rows_as_partial() {
        let (result, requests) = run_search(
            "needle",
            0,
            (0..MAX_LIST_PAGES)
                .map(|page| jira_search_page(page * 100, usize::MAX, 100))
                .collect(),
            "2",
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        match result {
            Err(IssueError::PartialList { issues, reason }) => {
                assert_eq!(issues.len(), 100 * MAX_LIST_PAGES);
                assert_eq!(reason, "Jira search page cap reached");
            }
            other => panic!("expected capped partial search, got {other:?}"),
        }
        assert_eq!(requests.len(), MAX_LIST_PAGES);
    }

    #[tokio::test]
    async fn list_limit_zero_requests_a_bounded_page() {
        let (result, requests) = run_list(
            IssueFilter::default(),
            vec![jira_search_page(0, 0, 0)],
            "2",
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        assert!(result.unwrap().is_empty());
        assert_eq!(requests.len(), 1);
        assert!(requests[0].contains("maxResults=100"), "{}", requests[0]);
    }

    #[tokio::test]
    async fn list_and_search_omit_the_unused_comment_field() {
        let (listed, list_requests) = run_list(
            IssueFilter::default(),
            vec![jira_search_page(0, 1, 1)],
            "2",
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        listed.expect("list succeeds");
        assert_eq!(list_requests.len(), 1);
        assert!(
            !list_requests[0].contains("comment"),
            "{}",
            list_requests[0]
        );
        assert!(
            list_requests[0].contains("fields=summary"),
            "{}",
            list_requests[0]
        );

        let (searched, search_requests) = run_search(
            "needle",
            1,
            vec![jira_search_page(0, 1, 1)],
            "2",
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        searched.expect("search succeeds");
        assert_eq!(search_requests.len(), 1);
        assert!(
            !search_requests[0].contains("comment"),
            "{}",
            search_requests[0]
        );
        assert!(
            search_requests[0].contains("fields=summary"),
            "{}",
            search_requests[0]
        );
    }

    #[tokio::test]
    async fn cloud_listing_uses_search_jql_without_total() {
        let response = FixtureResponse::new(
            StatusCode::OK,
            json!({
                "issues": [{
                    "id": "1",
                    "key": "PROJ-1",
                    "self": "https://jira.example/rest/api/3/issue/1",
                    "fields": { "summary": "Issue" }
                }],
                "isLast": true
            })
            .to_string(),
        );
        let (result, requests) = run_list(
            IssueFilter::default(),
            vec![response],
            "3",
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;

        assert_eq!(result.unwrap().len(), 1);
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0].starts_with("/rest/api/3/search/jql?"),
            "{}",
            requests[0]
        );
        assert!(!requests[0].contains("startAt="), "{}", requests[0]);
        assert!(
            requests[0].contains("fields=summary") && !requests[0].contains("comment"),
            "{}",
            requests[0]
        );
    }

    #[tokio::test]
    async fn list_follows_start_at_until_total_is_reached() {
        let (result, requests) = run_list(
            IssueFilter {
                limit: 150,
                ..Default::default()
            },
            vec![
                jira_search_page(0, 150, 100),
                jira_search_page(100, 150, 50),
            ],
            "2",
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        assert_eq!(result.unwrap().len(), 150);
        assert_eq!(requests.len(), 2);
        assert!(requests[0].contains("startAt=0"), "{}", requests[0]);
        assert!(requests[1].contains("startAt=100"), "{}", requests[1]);
    }

    #[tokio::test]
    async fn list_page_cap_returns_collected_rows_as_partial() {
        let (result, requests) = run_list(
            IssueFilter::default(),
            (0..MAX_LIST_PAGES)
                .map(|page| jira_search_page(page * 100, usize::MAX, 100))
                .collect(),
            "2",
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        match result {
            Err(IssueError::PartialList { issues, reason }) => {
                assert_eq!(issues.len(), 100 * MAX_LIST_PAGES);
                assert_eq!(reason, "Jira listing page cap reached");
            }
            other => panic!("expected capped partial listing, got {other:?}"),
        }
        assert_eq!(requests.len(), MAX_LIST_PAGES);
        assert!(requests.last().unwrap().contains("startAt=1900"));
    }

    #[tokio::test]
    async fn list_stops_at_exact_limit_without_another_page() {
        let (result, requests) = run_list(
            IssueFilter {
                limit: 150,
                ..Default::default()
            },
            vec![
                jira_search_page(0, 900, 100),
                jira_search_page(100, 900, 50),
                jira_search_page(150, 900, 100),
            ],
            "2",
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        assert_eq!(result.unwrap().len(), 150);
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert!(requests[0].contains("maxResults=100"), "{}", requests[0]);
        assert!(requests[1].contains("maxResults=50"), "{}", requests[1]);
        assert!(requests.iter().all(|r| !r.contains("startAt=150")));
    }

    #[tokio::test]
    async fn list_total_shrinking_between_pages_is_not_an_infinite_loop_or_error() {
        // The collector stops once startAt reaches the latest reported total
        // and returns the rows gathered so far as complete.
        let (result, requests) = run_list(
            IssueFilter::default(),
            vec![
                jira_search_page(0, 250, 100),
                jira_search_page(100, 120, 100),
                jira_search_page(200, 120, 100),
            ],
            "2",
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        assert_eq!(result.unwrap().len(), 200);
        assert_eq!(requests.len(), 2, "{requests:?}");
    }

    #[tokio::test]
    async fn list_total_growth_between_pages_follows_until_page_cap_then_partial() {
        let (result, requests) = run_list(
            IssueFilter::default(),
            (0..MAX_LIST_PAGES)
                .map(|page| jira_search_page(page * 100, (page + 2) * 100, 100))
                .collect(),
            "2",
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        match result {
            Err(IssueError::PartialList { issues, reason }) => {
                assert_eq!(issues.len(), 100 * MAX_LIST_PAGES);
                assert_eq!(reason, "Jira listing page cap reached");
            }
            other => panic!("expected capped partial listing, got {other:?}"),
        }
        assert_eq!(requests.len(), MAX_LIST_PAGES);
    }

    #[tokio::test]
    async fn list_deadline_after_first_page_returns_collected_rows_as_partial() {
        let budget = Arc::new(TrackerHttpBudget::with_permits(1));
        budget.expire_after_responses_for_test(1);
        let (result, requests) = run_list(
            IssueFilter::default(),
            vec![jira_search_page(0, 250, 100)],
            "2",
            budget,
        )
        .await;
        match result {
            Err(IssueError::PartialList { issues, reason }) => {
                assert_eq!(issues.len(), 100);
                assert_eq!(reason, "Jira listing deadline exceeded");
            }
            other => panic!("expected deadline partial listing, got {other:?}"),
        }
        assert_eq!(requests.len(), 1);
    }

    #[tokio::test]
    async fn list_response_byte_cap_after_first_page_returns_partial_rows() {
        let first_page = jira_search_page(0, 250, 100);
        let second_page = jira_search_page(100, 250, 100);
        let cap = first_page.body.len() + 1;
        let budget = Arc::new(TrackerHttpBudget::with_permits(1));
        budget.response_byte_cap_for_test(cap);
        let (result, requests) = run_list(
            IssueFilter::default(),
            vec![first_page, second_page],
            "2",
            budget,
        )
        .await;
        match result {
            Err(IssueError::PartialList { issues, reason }) => {
                assert_eq!(issues.len(), 100);
                assert_eq!(reason, "Jira listing response byte cap reached");
            }
            other => panic!("expected byte-capped partial listing, got {other:?}"),
        }
        assert_eq!(requests.len(), 2);
    }

    #[test]
    fn target_status_categories_preserve_domain_equivalence() {
        assert_eq!(target_status_category(IssueStatus::Backlog), "new");
        assert_eq!(target_status_category(IssueStatus::Todo), "new");
        assert_eq!(
            target_status_category(IssueStatus::InProgress),
            "indeterminate"
        );
        assert_eq!(target_status_category(IssueStatus::Done), "done");
        assert_eq!(target_status_category(IssueStatus::Cancelled), "done");
    }

    fn assert_jira_api_status(error: &IssueError, status: StatusCode) {
        match error {
            IssueError::Api(message) => {
                assert_eq!(message, &format!("jira HTTP {status}"));
            }
            other => panic!("expected Jira API error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn title_failure_does_not_attempt_status_transition() {
        let (result, calls) = run_update(
            IssuePatch {
                title: Some("new title".into()),
                status: Some(IssueStatus::Done),
                ..Default::default()
            },
            vec![FixtureResponse::new(StatusCode::BAD_GATEWAY, "secret-body")],
        )
        .await;

        match &result {
            Err(error) => assert_jira_api_status(error, StatusCode::BAD_GATEWAY),
            Ok(issue) => panic!("expected title failure, got {issue:?}"),
        }
        assert_eq!(calls, vec!["PUT /rest/api/3/issue/PROJ-1"]);
    }

    #[tokio::test]
    async fn title_success_then_status_http_failure_reports_partial_fields() {
        let (result, requests) = run_update_recorded(
            IssuePatch {
                title: Some("new title".into()),
                status: Some(IssueStatus::InProgress),
                ..Default::default()
            },
            vec![
                FixtureResponse::new(StatusCode::NO_CONTENT, ""),
                transition_fixture("indeterminate"),
                FixtureResponse::new(StatusCode::BAD_REQUEST, "secret-body"),
            ],
        )
        .await;

        match result {
            Err(IssueError::PartialUpdate {
                applied,
                unapplied,
                unverified,
                source,
            }) => {
                assert_eq!(applied, vec!["title"]);
                assert_eq!(unapplied, vec!["status"]);
                assert!(unverified.is_empty());
                let source_debug = format!("{source:?}");
                assert_jira_api_status(source.as_ref(), StatusCode::BAD_REQUEST);
                assert!(!source_debug.contains("secret-body"));
            }
            other => panic!("expected typed partial update, got {other:?}"),
        }
        assert_eq!(
            requests
                .iter()
                .map(|request| request.call.as_str())
                .collect::<Vec<_>>(),
            vec![
                "PUT /rest/api/3/issue/PROJ-1",
                "GET /rest/api/3/issue/PROJ-1/transitions",
                "POST /rest/api/3/issue/PROJ-1/transitions",
            ]
        );
        assert_eq!(
            requests[0].body,
            json!({"fields": {"summary": "new title"}})
        );
        assert_eq!(requests[2].body, json!({"transition": {"id": "31"}}));
    }

    #[tokio::test]
    async fn ambiguous_transition_failure_is_not_reported_as_unapplied() {
        let (result, requests) = run_update_recorded(
            IssuePatch {
                title: Some("new title".into()),
                status: Some(IssueStatus::InProgress),
                ..Default::default()
            },
            vec![
                FixtureResponse::new(StatusCode::NO_CONTENT, ""),
                transition_fixture("indeterminate"),
                FixtureResponse::new(StatusCode::SERVICE_UNAVAILABLE, "secret-body"),
                FixtureResponse::new(StatusCode::BAD_GATEWAY, "verification-secret"),
            ],
        )
        .await;

        match result {
            Err(IssueError::PartialUpdate {
                applied,
                unapplied,
                unverified,
                source,
            }) => {
                assert_eq!(applied, vec!["title"]);
                assert!(unapplied.is_empty(), "unknown status must not be retryable");
                assert_eq!(unverified, vec!["status"]);
                assert_jira_api_status(source.as_ref(), StatusCode::SERVICE_UNAVAILABLE);
                let source_debug = format!("{source:?}");
                assert!(!source_debug.contains("secret-body"));
                assert!(!source_debug.contains("verification-secret"));
            }
            other => panic!("expected unknown partial update, got {other:?}"),
        }
        assert_eq!(
            requests,
            vec![
                RecordedRequest {
                    call: "PUT /rest/api/3/issue/PROJ-1".into(),
                    uri: "/rest/api/3/issue/PROJ-1".into(),
                    body: json!({"fields": {"summary": "new title"}}),
                    authorization: "Basic dXNlckBleGFtcGxlLnRlc3Q6amlyYS1zZWNyZXQ=".into(),
                },
                RecordedRequest {
                    call: "GET /rest/api/3/issue/PROJ-1/transitions".into(),
                    uri: "/rest/api/3/issue/PROJ-1/transitions".into(),
                    body: serde_json::Value::Null,
                    authorization: "Basic dXNlckBleGFtcGxlLnRlc3Q6amlyYS1zZWNyZXQ=".into(),
                },
                RecordedRequest {
                    call: "POST /rest/api/3/issue/PROJ-1/transitions".into(),
                    uri: "/rest/api/3/issue/PROJ-1/transitions".into(),
                    body: json!({"transition": {"id": "31"}}),
                    authorization: "Basic dXNlckBleGFtcGxlLnRlc3Q6amlyYS1zZWNyZXQ=".into(),
                },
                RecordedRequest {
                    call: "GET /rest/api/3/issue/PROJ-1".into(),
                    uri: concat!(
                        "/rest/api/3/issue/PROJ-1?fields=summary,description,status,",
                        "priority,assignee,labels,updated,duedate"
                    )
                    .into(),
                    body: serde_json::Value::Null,
                    authorization: "Basic dXNlckBleGFtcGxlLnRlc3Q6amlyYS1zZWNyZXQ=".into(),
                },
            ]
        );
    }

    #[tokio::test]
    async fn ambiguous_transition_failure_is_confirmed_by_final_fetch() {
        let (result, requests) = run_update(
            IssuePatch {
                title: Some("new title".into()),
                status: Some(IssueStatus::InProgress),
                ..Default::default()
            },
            vec![
                FixtureResponse::new(StatusCode::NO_CONTENT, ""),
                transition_fixture("indeterminate"),
                FixtureResponse::new(StatusCode::SERVICE_UNAVAILABLE, "secret-body"),
                issue_fixture("new title", "indeterminate"),
            ],
        )
        .await;

        let issue = result.expect("verification should resolve an ambiguous transition");
        assert_eq!(issue.title, "new title");
        assert_eq!(issue.status, IssueStatus::InProgress);
        assert_eq!(requests.len(), 4);
    }

    #[tokio::test]
    async fn request_timeout_transition_failure_is_not_reported_as_unapplied() {
        let (result, requests) = run_update_recorded(
            IssuePatch {
                status: Some(IssueStatus::Done),
                ..Default::default()
            },
            vec![
                transition_fixture("done"),
                FixtureResponse::new(StatusCode::REQUEST_TIMEOUT, "request-timeout-body"),
                FixtureResponse::new(StatusCode::BAD_GATEWAY, "verification-body"),
            ],
        )
        .await;

        match result {
            Err(IssueError::PartialUpdate {
                applied,
                unapplied,
                unverified,
                source,
            }) => {
                assert!(applied.is_empty());
                assert!(
                    unapplied.is_empty(),
                    "an HTTP timeout/intermediary response is ambiguous"
                );
                assert_eq!(unverified, vec!["status"]);
                assert_jira_api_status(source.as_ref(), StatusCode::REQUEST_TIMEOUT);
            }
            other => panic!("expected unknown transition outcome, got {other:?}"),
        }
        assert_eq!(
            requests
                .iter()
                .map(|request| request.call.as_str())
                .collect::<Vec<_>>(),
            vec![
                "GET /rest/api/3/issue/PROJ-1/transitions",
                "POST /rest/api/3/issue/PROJ-1/transitions",
                "GET /rest/api/3/issue/PROJ-1",
            ]
        );
        assert!(
            requests[2].uri.contains("fields=summary") && !requests[2].uri.contains("comment"),
            "{}",
            requests[2].uri
        );
    }

    #[tokio::test]
    async fn unrecognized_transition_4xx_is_not_reported_as_unapplied() {
        let (result, requests) = run_update_recorded(
            IssuePatch {
                status: Some(IssueStatus::Done),
                ..Default::default()
            },
            vec![
                transition_fixture("done"),
                FixtureResponse::new(StatusCode::IM_A_TEAPOT, "unrecognized-4xx-body"),
                FixtureResponse::new(StatusCode::BAD_GATEWAY, "verification-body"),
            ],
        )
        .await;

        match result {
            Err(IssueError::PartialUpdate {
                applied,
                unapplied,
                unverified,
                source,
            }) => {
                assert!(applied.is_empty());
                assert!(
                    unapplied.is_empty(),
                    "an unrecognized 4xx response is ambiguous"
                );
                assert_eq!(unverified, vec!["status"]);
                assert_jira_api_status(source.as_ref(), StatusCode::IM_A_TEAPOT);
                assert!(!format!("{source:?}").contains("unrecognized-4xx-body"));
            }
            other => panic!("expected unknown transition outcome, got {other:?}"),
        }
        assert_eq!(
            requests
                .iter()
                .map(|request| request.call.as_str())
                .collect::<Vec<_>>(),
            vec![
                "GET /rest/api/3/issue/PROJ-1/transitions",
                "POST /rest/api/3/issue/PROJ-1/transitions",
                "GET /rest/api/3/issue/PROJ-1",
            ]
        );
    }

    #[test]
    fn partial_update_preserves_transient_source_classification() {
        let error = partial_update(
            &["title"],
            &[],
            &["status"],
            IssueError::Timeout("tracker HTTP operation deadline exceeded"),
        );

        assert!(error.is_transient());
        let message = format!("{error}");
        assert!(message.contains("partial update"));
        assert!(message.contains("unverified: status"));
        assert!(message.contains("verify before retrying"));
    }

    #[test]
    fn partial_update_field_outcomes_are_disjoint() {
        let error = partial_update(
            &["title"],
            &["assignee"],
            &["status"],
            IssueError::Api("bounded source".into()),
        );

        let IssueError::PartialUpdate {
            applied,
            unapplied,
            unverified,
            ..
        } = error
        else {
            panic!("expected a typed partial update");
        };
        let outcomes = [&applied, &unapplied, &unverified];
        for (index, outcome) in outcomes.iter().enumerate() {
            for other in outcomes.iter().skip(index + 1) {
                assert!(
                    outcome.iter().all(|field| !other.contains(field)),
                    "field outcomes must be disjoint: {outcome:?} vs {other:?}"
                );
            }
        }
    }

    #[test]
    fn definitive_transition_rejections_use_jira_allowlist() {
        for status in [400, 404, 409, 422] {
            assert!(is_definitive_transition_rejection(&IssueError::Api(
                format!("jira HTTP {status}"),
            )));
            assert!(is_definitive_transition_rejection(&IssueError::Api(
                format!("jira HTTP {status} reason phrase"),
            )));
        }
        for status in [408, 418, 425, 429, 500] {
            assert!(!is_definitive_transition_rejection(&IssueError::Api(
                format!("jira HTTP {status}"),
            )));
            assert!(!is_definitive_transition_rejection(&IssueError::Api(
                format!("jira HTTP {status} reason phrase"),
            )));
        }
        assert!(is_definitive_transition_rejection(&IssueError::Auth(
            "jira HTTP 401".into(),
        )));
        assert!(is_definitive_transition_rejection(
            &IssueError::PermissionDenied("jira HTTP 403".into())
        ));
    }

    #[tokio::test]
    async fn transition_lookup_http_failure_is_propagated_without_followup() {
        let (result, calls) = run_update(
            IssuePatch {
                status: Some(IssueStatus::Done),
                ..Default::default()
            },
            vec![FixtureResponse::new(StatusCode::BAD_GATEWAY, "")],
        )
        .await;

        match &result {
            Err(error) => assert_jira_api_status(error, StatusCode::BAD_GATEWAY),
            Ok(issue) => panic!("expected transition lookup failure, got {issue:?}"),
        }
        assert_eq!(calls, vec!["GET /rest/api/3/issue/PROJ-1/transitions"]);
    }

    #[tokio::test]
    async fn unavailable_transition_is_bounded_and_does_not_post() {
        // The final fetch shows the issue is not already in the target
        // category, so the missing transition is a genuine failure.
        let (result, calls) = run_update(
            IssuePatch {
                status: Some(IssueStatus::InProgress),
                ..Default::default()
            },
            vec![transition_fixture("new"), issue_fixture("title", "new")],
        )
        .await;

        match result {
            Err(IssueError::Api(message)) => {
                assert!(message.contains("In Progress"));
                assert!(message.contains("indeterminate"));
                assert!(!message.contains("secret-body"));
            }
            other => panic!("expected unavailable transition error, got {other:?}"),
        }
        assert_eq!(
            calls,
            vec![
                "GET /rest/api/3/issue/PROJ-1/transitions",
                "GET /rest/api/3/issue/PROJ-1",
            ]
        );
    }

    #[tokio::test]
    async fn status_already_in_target_category_succeeds_without_transition() {
        // Workflows rarely offer a transition into the current status: an
        // issue already In Progress lists only other targets. Re-requesting
        // In Progress (as autopilot does on every worker start) must not fail.
        let (result, calls) = run_update(
            IssuePatch {
                status: Some(IssueStatus::InProgress),
                ..Default::default()
            },
            vec![
                transition_fixture("done"),
                issue_fixture("title", "indeterminate"),
            ],
        )
        .await;

        let issue = result.expect("a status that already holds is not a failure");
        assert_eq!(issue.status, IssueStatus::InProgress);
        assert_eq!(
            calls,
            vec![
                "GET /rest/api/3/issue/PROJ-1/transitions",
                "GET /rest/api/3/issue/PROJ-1",
            ],
            "no transition is posted"
        );
    }

    #[tokio::test]
    async fn unavailable_transition_after_title_reports_status_unapplied() {
        let (result, _) = run_update(
            IssuePatch {
                title: Some("new title".into()),
                status: Some(IssueStatus::Done),
                ..Default::default()
            },
            vec![
                FixtureResponse::new(StatusCode::NO_CONTENT, ""),
                transition_fixture("indeterminate"),
                issue_fixture("old title", "new"),
            ],
        )
        .await;
        match result {
            Err(IssueError::PartialUpdate {
                applied,
                unapplied,
                unverified,
                source,
            }) => {
                assert!(applied.is_empty());
                assert_eq!(unapplied, vec!["status"]);
                assert_eq!(unverified, vec!["title"]);
                assert!(
                    matches!(source.as_ref(), IssueError::Api(message) if message.contains("transition target unavailable"))
                );
            }
            other => panic!("expected partial update, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn unavailable_transition_refresh_failure_preserves_auth_error() {
        let (result, calls) = run_update(
            IssuePatch {
                title: Some("new title".into()),
                status: Some(IssueStatus::Done),
                ..Default::default()
            },
            vec![
                FixtureResponse::new(StatusCode::NO_CONTENT, ""),
                transition_fixture("new"),
                FixtureResponse::new(StatusCode::UNAUTHORIZED, "credential detail"),
            ],
        )
        .await;

        match result {
            Err(IssueError::PartialUpdate {
                applied,
                unapplied,
                unverified,
                source,
            }) => {
                assert_eq!(applied, vec!["title"]);
                assert!(unapplied.is_empty());
                assert_eq!(unverified, vec!["status"]);
                assert!(matches!(source.as_ref(), IssueError::Auth(_)));
            }
            other => panic!("expected typed partial update, got {other:?}"),
        }
        assert_eq!(calls.len(), 3);
    }

    #[tokio::test]
    async fn unavailable_transition_invalid_refresh_key_preserves_parse_error() {
        let (result, _) = run_update(
            IssuePatch {
                title: Some("new title".into()),
                status: Some(IssueStatus::Done),
                ..Default::default()
            },
            vec![
                FixtureResponse::new(StatusCode::NO_CONTENT, ""),
                transition_fixture("new"),
                FixtureResponse::new(
                    StatusCode::OK,
                    json!({
                        "id": "10001",
                        "key": "PROJ/1",
                        "self": "http://jira.example/rest/api/3/issue/10001",
                        "fields": {
                            "summary": "new title",
                            "status": {
                                "name": "fixture status",
                                "statusCategory": { "key": "new" }
                            }
                        }
                    })
                    .to_string(),
                ),
            ],
        )
        .await;

        match result {
            Err(IssueError::PartialUpdate {
                applied,
                unapplied,
                unverified,
                source,
                ..
            }) => {
                assert_eq!(applied, vec!["title"]);
                assert!(unapplied.is_empty());
                assert_eq!(unverified, vec!["status"]);
                assert!(matches!(source.as_ref(), IssueError::Parse(_)));
            }
            other => panic!("expected parse error in partial update, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn status_verified_after_ambiguous_post_is_reported_applied_on_title_mismatch() {
        let (result, calls) = run_update(
            IssuePatch {
                title: Some("requested title".into()),
                status: Some(IssueStatus::Done),
                ..Default::default()
            },
            vec![
                FixtureResponse::new(StatusCode::NO_CONTENT, ""),
                transition_fixture("done"),
                FixtureResponse::new(StatusCode::BAD_GATEWAY, ""),
                issue_fixture("different title", "done"),
            ],
        )
        .await;
        match result {
            Err(IssueError::PartialUpdate {
                applied,
                unapplied,
                unverified,
                ..
            }) => {
                assert_eq!(applied, vec!["status"], "fetch confirmed the status");
                assert!(unapplied.is_empty());
                assert_eq!(unverified, vec!["title"]);
            }
            other => panic!("expected title verification error, got {other:?}"),
        }
        assert_eq!(calls.len(), 4);
    }

    async fn run_create_recorded(
        draft: IssueDraft,
        responses: Vec<FixtureResponse>,
    ) -> (Result<Issue, IssueError>, Vec<RecordedRequest>) {
        let (base_url, calls, server) = spawn_recording_server(responses).await;
        let backend = recording_backend(base_url);
        let result = backend.create_issue(&draft).await;
        server.abort();
        let _ = server.await; // best-effort: reaping an aborted task; the join always yields Cancelled
        let calls = calls.lock().unwrap().clone();
        (result, calls)
    }

    async fn run_create_with_settings(
        draft: IssueDraft,
        responses: Vec<FixtureResponse>,
        api_version: &str,
        issue_type: &str,
    ) -> (Result<Issue, IssueError>, Vec<RecordedRequest>) {
        let (base_url, calls, server) = spawn_recording_server(responses).await;
        let backend = JiraBackend::new_with_options_and_budget(
            base_url,
            "user@example.test".into(),
            "jira-secret".into(),
            None,
            api_version.into(),
            issue_type.into(),
            Arc::new(TrackerHttpBudget::with_permits(1)),
        );
        let result = backend.create_issue(&draft).await;
        server.abort();
        let _ = server.await;
        let calls = calls.lock().unwrap().clone();
        (result, calls)
    }

    fn created_fixture() -> Vec<FixtureResponse> {
        vec![
            FixtureResponse::new(StatusCode::CREATED, json!({"key": "PROJ-1"}).to_string()),
            issue_fixture("created", "new"),
        ]
    }

    #[tokio::test]
    async fn create_without_priority_leaves_the_project_default() {
        let (result, calls) = run_create_recorded(
            IssueDraft {
                title: "created".into(),
                project_id: Some("PROJ".into()),
                priority: IssuePriority::None,
                ..Default::default()
            },
            created_fixture(),
        )
        .await;
        result.expect("create succeeds");
        let fields = &calls[0].body["fields"];
        assert!(
            fields.get("priority").is_none(),
            "an unset priority must not be forced to Medium: {fields}"
        );
        assert!(
            calls[1].call == "GET /rest/api/3/issue/PROJ-1"
                && calls[1].uri.contains("fields=summary")
                && !calls[1].uri.contains("comment"),
            "{}",
            calls[1].uri
        );

        let (_, calls) = run_create_recorded(
            IssueDraft {
                title: "created".into(),
                project_id: Some("PROJ".into()),
                priority: IssuePriority::Urgent,
                ..Default::default()
            },
            created_fixture(),
        )
        .await;
        assert_eq!(calls[0].body["fields"]["priority"]["name"], "Highest");
    }

    #[tokio::test]
    async fn create_with_empty_body_sends_no_empty_adf_text_node() {
        let (result, calls) = run_create_recorded(
            IssueDraft {
                title: "created".into(),
                body: Some(String::new()),
                project_id: Some("PROJ".into()),
                ..Default::default()
            },
            created_fixture(),
        )
        .await;
        result.expect("create succeeds");
        assert!(
            calls[0].body["fields"].get("description").is_none(),
            "{}",
            calls[0].body
        );
    }

    #[tokio::test]
    async fn server_create_uses_configured_issue_type_and_plain_description() {
        let (result, calls) = run_create_with_settings(
            IssueDraft {
                title: "created".into(),
                body: Some("plain description".into()),
                project_id: Some("PROJ".into()),
                ..Default::default()
            },
            created_fixture(),
            "2",
            "Story",
        )
        .await;

        result.expect("create succeeds");
        assert_eq!(calls[0].call, "POST /rest/api/2/issue");
        assert_eq!(calls[0].body["fields"]["issuetype"]["name"], "Story");
        assert_eq!(calls[0].body["fields"]["description"], "plain description");
        assert_eq!(calls[1].call, "GET /rest/api/2/issue/PROJ-1");
        assert!(
            calls[1].uri.contains("fields=summary") && !calls[1].uri.contains("comment"),
            "{}",
            calls[1].uri
        );
    }

    #[tokio::test]
    async fn server_create_uses_bearer_pat_under_configured_base_path() {
        let (base_url, calls, server) = spawn_recording_server(created_fixture()).await;
        let account = thegn_core::config::IssueAccount {
            provider: thegn_core::config::IssueProviderKind::Jira,
            base_url: format!("{base_url}/company/jira"),
            token: "jira-pat".into(),
            api_version: thegn_core::config::JiraApiVersion::V2,
            ..Default::default()
        };
        let backend = super::super::backend_from_account(
            &account,
            None,
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .expect("configured Jira account builds a backend");
        let result = backend
            .create_issue(&IssueDraft {
                title: "created".into(),
                project_id: Some("PROJ".into()),
                ..Default::default()
            })
            .await;
        server.abort();
        let _ = server.await;
        result.expect("create succeeds");
        let calls = calls.lock().unwrap().clone();
        assert_eq!(calls[0].call, "POST /company/jira/rest/api/2/issue");
        assert_eq!(calls[0].authorization, "Bearer jira-pat");
    }

    #[tokio::test]
    async fn stale_transition_id_propagates_post_failure_without_final_fetch() {
        let (result, calls) = run_update(
            IssuePatch {
                status: Some(IssueStatus::Done),
                ..Default::default()
            },
            vec![
                transition_fixture("done"),
                FixtureResponse::new(StatusCode::NOT_FOUND, "stale transition body"),
            ],
        )
        .await;

        match &result {
            Err(error) => assert_jira_api_status(error, StatusCode::NOT_FOUND),
            Ok(issue) => panic!("expected stale transition failure, got {issue:?}"),
        }
        assert_eq!(
            calls,
            vec![
                "GET /rest/api/3/issue/PROJ-1/transitions",
                "POST /rest/api/3/issue/PROJ-1/transitions",
            ]
        );
    }

    #[tokio::test]
    async fn forbidden_transition_post_is_definitive_and_does_not_refetch() {
        let (result, calls) = run_update(
            IssuePatch {
                status: Some(IssueStatus::Done),
                ..Default::default()
            },
            vec![
                transition_fixture("done"),
                FixtureResponse::new(StatusCode::FORBIDDEN, "secret-body"),
            ],
        )
        .await;

        match &result {
            Err(IssueError::PermissionDenied(_)) => {}
            Ok(issue) => panic!("expected permission denial, got {issue:?}"),
            Err(error) => panic!("expected permission denial, got {error:?}"),
        }
        assert_eq!(
            calls,
            vec![
                "GET /rest/api/3/issue/PROJ-1/transitions",
                "POST /rest/api/3/issue/PROJ-1/transitions",
            ]
        );
    }

    #[tokio::test]
    async fn empty_transition_response_is_followed_by_verified_fetch() {
        let (result, calls) = run_update(
            IssuePatch {
                status: Some(IssueStatus::Backlog),
                ..Default::default()
            },
            vec![
                transition_fixture("new"),
                FixtureResponse::new(StatusCode::NO_CONTENT, ""),
                issue_fixture("existing title", "new"),
            ],
        )
        .await;

        let issue = result.expect("verified transition should succeed");
        assert_eq!(issue.status, IssueStatus::Todo);
        assert_eq!(
            calls,
            vec![
                "GET /rest/api/3/issue/PROJ-1/transitions",
                "POST /rest/api/3/issue/PROJ-1/transitions",
                "GET /rest/api/3/issue/PROJ-1",
            ]
        );
    }

    #[tokio::test]
    async fn partial_status_failure_can_retry_only_the_unapplied_field() {
        let (first, _) = run_update(
            IssuePatch {
                title: Some("new title".into()),
                status: Some(IssueStatus::Done),
                ..Default::default()
            },
            vec![
                FixtureResponse::new(StatusCode::NO_CONTENT, ""),
                transition_fixture("done"),
                FixtureResponse::new(StatusCode::BAD_REQUEST, ""),
            ],
        )
        .await;
        match &first {
            Err(IssueError::PartialUpdate {
                applied,
                unapplied,
                unverified,
                ..
            }) => {
                assert_eq!(applied, &vec!["title"]);
                assert_eq!(unapplied, &vec!["status"]);
                assert!(unverified.is_empty());
            }
            other => panic!("expected retryable partial update, got {other:?}"),
        }

        let (retry, calls) = run_update(
            IssuePatch {
                status: Some(IssueStatus::Done),
                ..Default::default()
            },
            vec![
                transition_fixture("done"),
                FixtureResponse::new(StatusCode::NO_CONTENT, ""),
                issue_fixture("new title", "done"),
            ],
        )
        .await;
        assert!(
            retry.is_ok(),
            "the caller can retry only the unapplied field"
        );
        assert_eq!(
            calls,
            vec![
                "GET /rest/api/3/issue/PROJ-1/transitions",
                "POST /rest/api/3/issue/PROJ-1/transitions",
                "GET /rest/api/3/issue/PROJ-1",
            ]
        );
    }

    #[tokio::test]
    async fn mismatched_final_category_is_not_reported_as_success() {
        let (result, calls) = run_update(
            IssuePatch {
                status: Some(IssueStatus::InProgress),
                ..Default::default()
            },
            vec![
                transition_fixture("indeterminate"),
                FixtureResponse::new(StatusCode::NO_CONTENT, ""),
                issue_fixture("existing title", "done"),
            ],
        )
        .await;

        match result {
            Err(IssueError::PartialUpdate {
                applied,
                unapplied,
                unverified,
                source,
            }) => {
                assert!(applied.is_empty());
                assert!(unapplied.is_empty());
                assert_eq!(unverified, vec!["status"]);
                assert!(
                    matches!(source.as_ref(), IssueError::Api(message) if message.contains("expected category indeterminate"))
                );
            }
            other => panic!("expected verification error, got {other:?}"),
        }
        assert_eq!(calls.len(), 3, "verification must fetch the issue");
    }

    #[tokio::test]
    async fn title_mismatch_after_refetch_is_unverified() {
        let (result, calls) = run_update(
            IssuePatch {
                title: Some("requested title".into()),
                ..Default::default()
            },
            vec![
                FixtureResponse::new(StatusCode::NO_CONTENT, ""),
                issue_fixture("different title", "new"),
            ],
        )
        .await;
        match result {
            Err(IssueError::PartialUpdate {
                applied,
                unapplied,
                unverified,
                source,
            }) => {
                assert!(applied.is_empty());
                assert!(unapplied.is_empty());
                assert_eq!(unverified, vec!["title"]);
                assert!(
                    matches!(source.as_ref(), IssueError::Api(message) if message == "Jira did not apply the requested title")
                );
            }
            other => panic!("expected title verification error, got {other:?}"),
        }
        assert_eq!(
            calls,
            vec![
                "PUT /rest/api/3/issue/PROJ-1",
                "GET /rest/api/3/issue/PROJ-1",
            ]
        );
    }

    #[tokio::test]
    async fn title_then_status_success_returns_verified_issue() {
        let (result, calls) = run_update(
            IssuePatch {
                title: Some("new title".into()),
                status: Some(IssueStatus::Done),
                ..Default::default()
            },
            vec![
                FixtureResponse::new(StatusCode::NO_CONTENT, ""),
                transition_fixture("done"),
                FixtureResponse::new(StatusCode::NO_CONTENT, ""),
                issue_fixture("new title", "done"),
            ],
        )
        .await;

        let issue = result.expect("title and verified status should succeed");
        assert_eq!(issue.title, "new title");
        assert_eq!(issue.status, IssueStatus::Done);
        assert_eq!(
            calls,
            vec![
                "PUT /rest/api/3/issue/PROJ-1",
                "GET /rest/api/3/issue/PROJ-1/transitions",
                "POST /rest/api/3/issue/PROJ-1/transitions",
                "GET /rest/api/3/issue/PROJ-1",
            ]
        );
    }

    #[tokio::test]
    async fn create_issue_returns_budget_error_before_jira_followup() {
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
                        json!({"key": "PROJ-2"})
                    } else {
                        json!({})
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
        let backend = JiraBackend::new_with_budget(
            format!("http://{address}"),
            "user@example.test".into(),
            "jira-secret".into(),
            None,
            Arc::clone(&budget),
        );
        let result = backend
            .create_issue(&IssueDraft {
                title: "created through fixture".into(),
                project_id: Some("PROJ".into()),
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
