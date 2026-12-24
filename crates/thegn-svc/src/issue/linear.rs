//! Linear.app GraphQL backend.
//!
//! Auth: `Authorization: <api_key>` (no "Bearer" prefix — Linear's convention).
//! All queries are hand-rolled strings; no graphql_client codegen.

use serde::{Deserialize, Serialize};
use thegn_core::issue::{
    Issue, IssueComment, IssueDetail, IssueDraft, IssueFilter, IssuePatch, IssuePriority,
    IssueStatus,
};

use super::http::{
    MAX_DYNAMIC_INPUT_BYTES, TrackerHttpBudget, TrackerHttpClient, TrackerHttpOperation,
    ensure_dynamic_input,
};
use super::{IssueBackend, IssueError, IssuePage};
use futures_util::future::BoxFuture;
use serde_json::Value;

const LINEAR_API: &str = "https://api.linear.app";
const MAX_GRAPHQL_ERROR_MESSAGES: usize = 3;
const MAX_GRAPHQL_ERROR_MESSAGE_CHARS: usize = 256;

fn safe_linear_update_reason(messages: impl IntoIterator<Item = String>) -> String {
    let messages = messages
        .into_iter()
        .take(MAX_GRAPHQL_ERROR_MESSAGES)
        .map(|message| {
            message
                .chars()
                .filter(|c| !c.is_control())
                .take(MAX_GRAPHQL_ERROR_MESSAGE_CHARS)
                .collect::<String>()
        })
        .collect::<Vec<_>>();
    let normalized = messages.join(" ").to_ascii_lowercase();
    let reason = if normalized.contains("permission")
        || normalized.contains("forbidden")
        || normalized.contains("not authorized")
    {
        "permission denied"
    } else if normalized.contains("rate limit")
        || normalized.contains("too many requests")
        || normalized.contains("throttl")
    {
        "rate limited"
    } else if normalized.contains("workflow state") || normalized.contains("state id") {
        "requested workflow state is unavailable"
    } else if normalized.contains("not found") {
        "issue not found"
    } else if normalized.contains("invalid") || normalized.contains("validation") {
        "rejected requested values"
    } else {
        "rejected by Linear"
    };
    format!("Linear update failed: {reason}")
}

pub(crate) const VERIFY_QUERY: &str = "query VerifyCredentials { viewer { id } }";

pub struct LinearBackend {
    http: Option<TrackerHttpClient>,
    http_error: Option<&'static str>,
    team_id: Option<String>,
}

impl LinearBackend {
    pub fn new(api_key: String, team_id: Option<String>) -> Self {
        Self::new_with_budget(api_key, team_id, TrackerHttpBudget::process())
    }

    pub(crate) fn new_with_budget(
        api_key: String,
        team_id: Option<String>,
        budget: std::sync::Arc<TrackerHttpBudget>,
    ) -> Self {
        Self::new_at_origin(api_key, team_id, budget, LINEAR_API)
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(
        api_key: String,
        team_id: Option<String>,
        budget: std::sync::Arc<TrackerHttpBudget>,
        origin: &str,
    ) -> Self {
        Self::new_at_origin(api_key, team_id, budget, origin)
    }

    fn new_at_origin(
        api_key: String,
        team_id: Option<String>,
        budget: std::sync::Arc<TrackerHttpBudget>,
        origin: &str,
    ) -> Self {
        let (http, http_error) =
            match TrackerHttpClient::new("linear", origin, api_key.clone(), budget) {
                Ok(http) => (Some(http), None),
                Err(IssueError::Policy(message)) => (None, Some(message)),
                Err(_) => (None, Some("tracker HTTP client configuration failed")),
            };
        LinearBackend {
            http,
            http_error,
            team_id,
        }
    }

    fn http(&self) -> Result<&TrackerHttpClient, IssueError> {
        self.http.as_ref().ok_or_else(|| {
            IssueError::Policy(self.http_error.unwrap_or("tracker HTTP origin refused"))
        })
    }

    async fn gql<Q: Serialize, R: for<'de> Deserialize<'de>>(
        op: &mut TrackerHttpOperation<'_>,
        query: &str,
        variables: Q,
    ) -> Result<R, IssueError> {
        Self::gql_inner(op, query, variables, false).await
    }

    async fn gql_for_update<Q: Serialize, R: for<'de> Deserialize<'de>>(
        op: &mut TrackerHttpOperation<'_>,
        query: &str,
        variables: Q,
    ) -> Result<R, IssueError> {
        Self::gql_inner(op, query, variables, true).await
    }

    async fn gql_inner<Q: Serialize, R: for<'de> Deserialize<'de>>(
        op: &mut TrackerHttpOperation<'_>,
        query: &str,
        variables: Q,
        update_diagnostic: bool,
    ) -> Result<R, IssueError> {
        #[derive(Serialize)]
        struct Body<'a, V> {
            query: &'a str,
            variables: V,
        }
        #[derive(Deserialize)]
        struct GqlEnvelope {
            data: Option<Value>,
            errors: Option<Vec<GqlError>>,
        }
        #[derive(Deserialize)]
        struct GqlError {
            message: String,
        }

        let response = op
            .json_envelope(
                reqwest::Method::POST,
                "/graphql",
                &Body { query, variables },
            )
            .await?;
        if response.status == reqwest::StatusCode::UNAUTHORIZED
            || response.status == reqwest::StatusCode::FORBIDDEN
        {
            if update_diagnostic {
                return Err(IssueError::Api(format!(
                    "Linear update failed: HTTP {}",
                    response.status
                )));
            }
            return Err(IssueError::Auth(format!("linear HTTP {}", response.status)));
        }
        let parsed = serde_json::from_slice::<GqlEnvelope>(&response.body);
        let gql = match parsed {
            Ok(gql) => gql,
            Err(_) if !response.status.is_success() => {
                let message = if update_diagnostic {
                    format!("Linear update failed: HTTP {}", response.status)
                } else {
                    format!("linear HTTP {}", response.status)
                };
                return Err(IssueError::Api(message));
            }
            Err(_) => return Err(IssueError::Parse("tracker JSON decode failed".into())),
        };
        if let Some(errors) = gql.errors
            && !errors.is_empty()
        {
            let message = if update_diagnostic {
                safe_linear_update_reason(errors.into_iter().map(|error| error.message))
            } else if !response.status.is_success() {
                format!("linear HTTP {}", response.status)
            } else {
                "Linear GraphQL operation failed".into()
            };
            return Err(IssueError::Api(message));
        }
        if !response.status.is_success() {
            let message = if update_diagnostic {
                format!("Linear update failed: HTTP {}", response.status)
            } else {
                format!("linear HTTP {}", response.status)
            };
            return Err(IssueError::Api(message));
        }
        let data = gql
            .data
            .ok_or_else(|| IssueError::Parse("no data in response".into()))?;
        serde_json::from_value(data)
            .map_err(|_| IssueError::Parse("tracker JSON decode failed".into()))
    }
}

// ---- GraphQL response shapes ------------------------------------------------

#[derive(Deserialize)]
struct IssueNodes {
    issues: IssueConnection,
}

#[derive(Deserialize)]
struct ViewerData {
    // Decoded only to prove the credential resolves a viewer.
    #[allow(dead_code)]
    viewer: LinearViewer,
}

#[derive(Deserialize)]
struct LinearViewer {
    #[allow(dead_code)]
    id: String,
}

#[derive(Deserialize)]
struct IssueConnection {
    nodes: Vec<LinearIssue>,
    #[serde(default, rename = "pageInfo")]
    page_info: Option<LinearPageInfo>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearPageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearIssue {
    #[allow(dead_code)]
    id: String,
    identifier: String,
    title: String,
    description: Option<String>,
    #[serde(default)]
    state: Option<LinearState>,
    #[serde(default)]
    priority: i64,
    /// Linear's `Issue.assignee` is singular and nullable; the domain type
    /// carries a `Vec` because other providers have many (see THE-72).
    #[serde(default)]
    assignee: Option<LinearUser>,
    #[serde(default)]
    labels: Option<LinearLabelList>,
    #[serde(default)]
    attachments: Option<LinearAttachmentList>,
    #[serde(default, rename = "inverseRelations")]
    inverse_relations: Option<LinearIssueRelationList>,
    #[serde(default)]
    branch_name: Option<String>,
    /// Date-only `YYYY-MM-DD` (Linear `dueDate`); absent when unset.
    #[serde(default)]
    due_date: Option<String>,
    url: String,
    updated_at: String,
}

#[derive(Deserialize)]
struct LinearState {
    #[serde(rename = "type")]
    state_type: String,
}

#[derive(Deserialize)]
struct LinearUser {
    name: String,
}

#[derive(Deserialize, Default)]
struct LinearLabelList {
    nodes: Vec<LinearLabel>,
    #[serde(default, rename = "pageInfo")]
    page_info: Option<LinearPageInfo>,
}

#[derive(Deserialize)]
struct LinearLabel {
    name: String,
}

#[derive(Deserialize)]
struct LinearIssueWithComments {
    issue: LinearIssueDetail,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearIssueDetail {
    #[serde(flatten)]
    issue: LinearIssue,
    comments: Option<LinearCommentList>,
}

#[derive(Deserialize, Default)]
struct LinearCommentList {
    nodes: Vec<LinearComment>,
    #[serde(default, rename = "pageInfo")]
    page_info: Option<LinearPageInfo>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearComment {
    id: String,
    body: String,
    user: Option<LinearUser>,
    created_at: String,
}

#[derive(Deserialize)]
struct IssueCreateData {
    #[serde(rename = "issueCreate")]
    issue_create: IssueCreatePayload,
}

#[derive(Deserialize)]
struct IssueCreatePayload {
    issue: Option<LinearIssue>,
}

#[derive(Deserialize)]
struct LinearLabelId {
    id: String,
    name: String,
}

#[derive(Deserialize)]
struct IssueUpdateData {
    #[serde(rename = "issueUpdate")]
    issue_update: IssueUpdatePayload,
}

#[derive(Deserialize)]
struct IssueUpdatePayload {
    issue: Option<LinearIssue>,
}

#[derive(Deserialize)]
struct CommentCreateData {
    #[serde(rename = "commentCreate")]
    comment_create: CommentCreatePayload,
}

#[derive(Deserialize)]
struct CommentCreatePayload {
    success: bool,
}

#[derive(Serialize)]
struct CommentCreateVars<'a> {
    #[serde(rename = "issueId")]
    issue_id: &'a str,
    body: &'a str,
}

#[derive(Serialize)]
struct IssueCreateVars<'a> {
    title: &'a str,
    priority: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
    #[serde(rename = "teamId")]
    team_id: &'a str,
    #[serde(rename = "projectId", skip_serializing_if = "Option::is_none")]
    project_id: Option<&'a str>,
    #[serde(rename = "parentId", skip_serializing_if = "Option::is_none")]
    parent_id: Option<&'a str>,
    #[serde(rename = "labelIds")]
    label_ids: Vec<&'a str>,
}

// ---- domain type conversion -------------------------------------------------

/// Linear's workflow-state `type` values, folded onto the five domain
/// statuses. `triage` merges into `Backlog`: it is Linear's intake queue and
/// the domain has no separate status for it.
fn map_state(state: Option<&LinearState>) -> IssueStatus {
    match state.map(|s| s.state_type.as_str()) {
        Some("triage") | Some("backlog") => IssueStatus::Backlog,
        Some("unstarted") => IssueStatus::Todo,
        Some("started") => IssueStatus::InProgress,
        Some("completed") => IssueStatus::Done,
        Some("canceled") => IssueStatus::Cancelled,
        _ => IssueStatus::Backlog,
    }
}

/// Every Linear state `type` that reads back as `s`. Backlog covers both
/// `backlog` and `triage` so a `--status backlog` filter cannot drop issues the
/// unfiltered list labels Backlog.
fn status_to_state_types(s: IssueStatus) -> &'static [&'static str] {
    match s {
        IssueStatus::Backlog => &["backlog", "triage"],
        IssueStatus::Todo => &["unstarted"],
        IssueStatus::InProgress => &["started"],
        IssueStatus::Done => &["completed"],
        IssueStatus::Cancelled => &["canceled"],
    }
}

/// The single canonical write target for `issueUpdate`'s stateId lookup —
/// Backlog writes to `backlog`, never to the `triage` intake queue.
fn status_to_write_state_type(s: IssueStatus) -> &'static str {
    match s {
        IssueStatus::Backlog => "backlog",
        IssueStatus::Todo => "unstarted",
        IssueStatus::InProgress => "started",
        IssueStatus::Done => "completed",
        IssueStatus::Cancelled => "canceled",
    }
}

fn map_priority(p: i64) -> IssuePriority {
    match p {
        1 => IssuePriority::Urgent,
        2 => IssuePriority::High,
        3 => IssuePriority::Medium,
        4 => IssuePriority::Low,
        _ => IssuePriority::None,
    }
}

fn priority_to_int(p: IssuePriority) -> i64 {
    match p {
        IssuePriority::Urgent => 1,
        IssuePriority::High => 2,
        IssuePriority::Medium => 3,
        IssuePriority::Low => 4,
        IssuePriority::None => 0,
    }
}

// ---- team key lookup -------------------------------------------------------

/// Team keys are matched case-insensitively (the reply is re-checked with
/// `eq_ignore_ascii_case`), so the server-side filter must be too: Linear's
/// `eq` is case-sensitive and would drop `THE` for a typed `the-123`.
const TEAM_KEY_QUERY: &str = concat!(
    "query($key: String!) { teams(filter: { key: { eqIgnoreCase: $key } }) ",
    "{ nodes { id key } } }"
);

/// `issueId` takes an issue identifier (`ABC-123`) as well as a UUID, so a
/// comment needs no lookup before the write. Both values are user-controlled
/// and travel as variables, never inside the document.
const COMMENT_CREATE_MUTATION: &str = concat!(
    "mutation($issueId: String!, $body: String!) ",
    "{ commentCreate(input: { issueId: $issueId, body: $body }) { success } }"
);

// ---- team workflow-state resolution ----------------------------------------

/// Upper bound on the team workflow states read in one request. Linear's
/// default connection page is 50; the catalog is asked for its page maximum
/// and a longer catalog fails loudly rather than resolving against a prefix.
const TEAM_STATES_PAGE_SIZE: usize = MAX_PAGE_SIZE;

const TEAM_STATES_QUERY: &str = "query($id: String!) { issue(id: $id) { team { id states(first: 250) { nodes { id name type position } pageInfo { hasNextPage } } } } }";

#[derive(Serialize)]
struct TeamStatesVars<'a> {
    id: &'a str,
}

#[derive(Deserialize)]
struct TeamStatesData {
    issue: Option<TeamStatesIssue>,
}

#[derive(Deserialize)]
struct TeamStatesIssue {
    team: Option<TeamStates>,
}

#[derive(Deserialize)]
struct TeamStates {
    states: TeamStateNodes,
}

#[derive(Deserialize)]
struct TeamStateNodes {
    nodes: Vec<TeamStateNode>,
    #[serde(default, rename = "pageInfo")]
    page_info: Option<LinearPageInfo>,
}

#[derive(Deserialize)]
struct TeamStateNode {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(rename = "type")]
    state_type: String,
    #[serde(default)]
    position: f64,
}

/// The state of `type_str` in the issue's own team, lowest position first. No
/// match is an explicit error: never another team's state. An incomplete
/// catalog is also an error: the lowest-position state could be on a page
/// that was never read.
fn pick_team_state(data: &TeamStatesData, type_str: &str) -> Result<String, IssueError> {
    let team = data
        .issue
        .as_ref()
        .ok_or_else(|| IssueError::Api("Linear update failed: issue not found".into()))?
        .team
        .as_ref()
        .ok_or_else(|| IssueError::Api("Linear update failed: issue has no team".into()))?;
    match &team.states.page_info {
        None => {
            return Err(IssueError::Parse(
                "Linear workflow states incomplete: missing pagination metadata".into(),
            ));
        }
        Some(info) if info.has_next_page => {
            return Err(IssueError::Api(format!(
                "the issue's team has more than {TEAM_STATES_PAGE_SIZE} workflow states; \
                 Linear returned an incomplete list"
            )));
        }
        Some(_) => {}
    }
    let matches: Vec<&TeamStateNode> = team
        .states
        .nodes
        .iter()
        .filter(|n| n.state_type == type_str)
        .collect();
    // Several states may share a type; the lowest workflow `position` (column
    // order) wins, ties broken by name then id. Never API order.
    matches
        .into_iter()
        .min_by(|a, b| {
            a.position
                .total_cmp(&b.position)
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.id.cmp(&b.id))
        })
        .map(|n| n.id.clone())
        .ok_or_else(|| {
            IssueError::Api("Linear update failed: requested workflow state is unavailable".into())
        })
}

/// Escape a string for embedding inside a GraphQL double-quoted literal.
/// A bare `"`, a trailing `\`, or a raw newline would terminate/break the
/// literal (GraphQL string literals cannot contain raw line terminators);
/// backslash must be escaped first so we don't double-escape our own output.
fn escape_graphql_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            // Other C0 controls are not GraphQL `SourceCharacter`s (spec
            // 2018: `[\u0009\u000A\u000D -￿]`), so a raw one makes
            // the whole document unparseable. Emit a `\uXXXX` escape instead.
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04X}", c as u32)),
            _ => out.push(c),
        }
    }
    out
}

fn parse_updated_at(s: &str) -> i64 {
    // RFC3339 → unix ms; fall back to 0 on parse failure.
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.timestamp_millis())
        .unwrap_or(0)
}

fn checked_workflow_state_id(raw: &str) -> Result<String, IssueError> {
    let admitted = super::identity::builtin_segment(raw, "Linear workflow state id")
        .map_err(IssueError::Parse)?;
    // This value is still placed in a GraphQL string literal below. Escape it
    // even after syntax admission so a provider response cannot terminate the
    // literal or graft fields onto the mutation.
    Ok(escape_graphql_str(admitted))
}

fn linear_issue_to_domain(li: LinearIssue) -> Result<Issue, IssueError> {
    super::identity::builtin_identity(&li.identifier).map_err(IssueError::Parse)?;
    super::validate_public_url(&li.url)?;
    let issue = Issue {
        id: format!("linear:{}", li.identifier),
        number: li.identifier.clone(),
        provider: "linear".into(),
        title: li.title,
        body: li.description,
        status: map_state(li.state.as_ref()),
        priority: map_priority(li.priority),
        assignees: li.assignee.map(|u| u.name).into_iter().collect(),
        blocked_by: li
            .inverse_relations
            .unwrap_or_default()
            .nodes
            .into_iter()
            .filter(|relation| relation.relation_type == "blocks")
            .filter_map(|relation| {
                relation
                    .issue
                    .map(|issue| format!("linear:{}", issue.identifier))
            })
            .collect(),
        labels: li
            .labels
            .unwrap_or_default()
            .nodes
            .into_iter()
            .map(|l| l.name)
            .collect(),
        url: li.url,
        integration_urls: li
            .attachments
            .unwrap_or_default()
            .nodes
            .into_iter()
            .filter_map(|attachment| {
                let url = attachment
                    .url
                    .split(['?', '#'])
                    .next()?
                    .trim_end_matches('/');
                (!url.is_empty()).then(|| url.to_string())
            })
            .collect(),
        branch_hint: li.branch_name,
        updated_at_ms: parse_updated_at(&li.updated_at),
        due_at_ms: li.due_date.as_deref().and_then(super::parse_due_date_ms),
        ..Default::default()
    };
    super::validate_issue_identity(&issue)?;
    Ok(issue)
}

// ---- query constants --------------------------------------------------------

const ISSUE_FIELDS: &str = r#"
    id identifier title description
    state { type }
    priority
    assignee { name }
    labels { nodes { name } }
    attachments(first: 50) {
        nodes { url }
        pageInfo { hasNextPage endCursor }
    }
    inverseRelations(first: 10) {
        nodes { type issue { identifier } }
        pageInfo { hasNextPage endCursor }
    }
    branchName dueDate url updatedAt
"#;

// Mutations need to echo the fields used to verify writes, not the paged
// blocker connection selected by list and detail reads: `update_issue` reads
// blockers back separately once the write is verified.
const ISSUE_MUTATION_FIELDS: &str = r#"
    id identifier title description
    state { type }
    priority
    assignee { name }
    labels { nodes { name } }
    attachments(first: 50) {
        nodes { url }
        pageInfo { hasNextPage endCursor }
    }
    branchName dueDate url updatedAt
"#;

#[derive(Deserialize, Default)]
struct LinearAttachmentList {
    nodes: Vec<LinearAttachment>,
    #[serde(default, rename = "pageInfo")]
    page_info: Option<LinearPageInfo>,
}

#[derive(Deserialize)]
struct LinearIssueAttachments {
    issue: LinearAttachmentDetail,
}

#[derive(Deserialize)]
struct LinearAttachmentDetail {
    attachments: Option<LinearAttachmentList>,
}

#[derive(Deserialize)]
struct LinearAttachment {
    url: String,
}

#[derive(Deserialize, Default)]
struct LinearIssueRelationList {
    #[serde(default)]
    nodes: Vec<LinearIssueRelation>,
    #[serde(default, rename = "pageInfo")]
    page_info: Option<LinearPageInfo>,
}

#[derive(Deserialize)]
struct LinearIssueRelation {
    #[serde(rename = "type")]
    relation_type: String,
    issue: Option<LinearRelatedIssue>,
}

#[derive(Deserialize)]
struct LinearRelatedIssue {
    identifier: String,
}

#[derive(Deserialize)]
struct LinearIssueRelations {
    issue: LinearRelationDetail,
}

#[derive(Deserialize)]
struct LinearRelationDetail {
    #[serde(rename = "inverseRelations")]
    inverse_relations: Option<LinearIssueRelationList>,
}

/// Linear's pagination arguments accept `1..=250`; `first: 0` is rejected.
const MAX_PAGE_SIZE: usize = 250;
/// Keep list/search fan-out within Linear's GraphQL complexity limit when each
/// issue also selects a bounded first page of blocker relations.
const MAX_ISSUE_PAGE_SIZE: usize = 100;
const MAX_LIST_PAGES: usize = 20;

struct PageReasons {
    deadline: &'static str,
    no_page_info: &'static str,
    no_cursor: &'static str,
    repeated_cursor: &'static str,
    page_cap: &'static str,
    byte_cap: &'static str,
}

const LIST_REASONS: PageReasons = PageReasons {
    deadline: "Linear listing deadline reached",
    no_page_info: "Linear omitted pagination metadata",
    no_cursor: "Linear marked another page but returned no end cursor",
    repeated_cursor: "Linear repeated a page cursor",
    page_cap: "Linear listing page cap reached",
    byte_cap: "Linear listing response byte cap reached",
};

const LIST_LIMIT_REASON: &str =
    "Linear listing caller limit reached before the result was complete";

const SEARCH_REASONS: PageReasons = PageReasons {
    deadline: "Linear search deadline reached",
    no_page_info: "Linear search omitted pagination metadata",
    no_cursor: "Linear search marked another page but returned no end cursor",
    repeated_cursor: "Linear search repeated a page cursor",
    page_cap: "Linear search page cap reached",
    byte_cap: "Linear search response byte cap reached",
};

/// `limit == 0` means "no cap" to our callers (`cmd/issue.rs` only truncates
/// when `limit > 0`), so it maps to the page maximum, not to 1.
fn page_size(limit: usize) -> usize {
    if limit == 0 {
        MAX_ISSUE_PAGE_SIZE
    } else {
        limit.min(MAX_ISSUE_PAGE_SIZE)
    }
}

// The document builders are free functions with no `self` and no I/O so the
// emitted strings are reachable from unit tests — every THE-72 defect was a
// query string no test could see.

fn build_list_page_query(
    filter: &IssueFilter,
    team_id: Option<&str>,
    after: Option<&str>,
    first: usize,
) -> String {
    let mut conditions = Vec::new();

    if filter.assignee_me {
        conditions.push(r#"assignee: { isMe: { eq: true } }"#.to_string());
    }

    let statuses = if filter.statuses.is_empty() {
        // The shared IssueFilter contract defines an empty status set as the
        // active work queue. Never let the provider's unfiltered query include
        // completed and canceled issues by default.
        &[
            IssueStatus::Backlog,
            IssueStatus::Todo,
            IssueStatus::InProgress,
        ][..]
    } else {
        &filter.statuses
    };
    {
        // `WorkflowStateFilter.type` is a StringComparator: `in` is `[String!]`,
        // bare strings. Backlog expands to two types, so de-duplicate.
        let mut types: Vec<&str> = Vec::new();
        for s in statuses {
            for t in status_to_state_types(*s) {
                if !types.contains(t) {
                    types.push(t);
                }
            }
        }
        let types_str = types
            .iter()
            .map(|t| format!(r#""{t}""#))
            .collect::<Vec<_>>()
            .join(", ");
        conditions.push(format!("state: {{ type: {{ in: [{types_str}] }} }}"));
    }

    if let Some(project) = filter.project_id.as_deref() {
        conditions.push(format!(
            "project: {{ name: {{ eq: \"{}\" }} }}",
            escape_graphql_str(project)
        ));
    }

    if let Some(query) = filter.query.as_deref() {
        conditions.push(format!(
            "title: {{ containsIgnoreCase: \"{}\" }}",
            escape_graphql_str(query)
        ));
    }

    if !filter.labels.is_empty() {
        let labels = filter
            .labels
            .iter()
            .map(|label| format!("\"{}\"", escape_graphql_str(label)))
            .collect::<Vec<_>>()
            .join(", ");
        conditions.push(format!(
            "labels: {{ some: {{ name: {{ in: [{labels}] }} }} }}"
        ));
    }

    if let Some(team_id) = filter.team.as_deref().or(team_id) {
        conditions.push(team_condition(team_id));
    }

    // Join the arguments rather than splicing a possibly-empty filter block:
    // `issues(, first: 250)` is a GraphQL *parse* error, and an unfiltered list
    // is the default CLI shape.
    let mut args = Vec::new();
    if !conditions.is_empty() {
        args.push(format!("filter: {{ {} }}", conditions.join(", ")));
    }
    args.push(format!("first: {}", first.clamp(1, MAX_ISSUE_PAGE_SIZE)));
    if let Some(cursor) = after {
        args.push(format!(r#"after: "{}""#, escape_graphql_str(cursor)));
    }
    args.push("orderBy: updatedAt".to_string());
    let args = args.join(", ");

    format!(
        r#"query {{ issues({args}) {{
                nodes {{ {ISSUE_FIELDS} }}
                pageInfo {{ hasNextPage endCursor }}
            }} }}"#
    )
}

/// The `IssueFilter` clause that scopes a query to one team, by id when the
/// value is a UUID and by case-insensitive key otherwise. Shared by list and
/// search so neither can drift out of the configured team pin.
fn team_condition(team_id: &str) -> String {
    let team_id = escape_graphql_str(team_id);
    let (field, comparator) = if is_uuid(team_id.as_str()) {
        ("id", "eq")
    } else {
        ("key", "eqIgnoreCase")
    };
    format!(r#"team: {{ {field}: {{ {comparator}: "{team_id}" }} }}"#)
}

fn is_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && [8, 13, 18, 23].iter().all(|index| bytes[*index] == b'-')
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| [8, 13, 18, 23].contains(&index) || byte.is_ascii_hexdigit())
}

/// Bound every caller-supplied filter value spliced into the list document,
/// as `search` bounds its query text.
fn ensure_list_filter_inputs(filter: &IssueFilter) -> Result<(), IssueError> {
    if let Some(project) = filter.project_id.as_deref() {
        ensure_dynamic_input(project)?;
    }
    if let Some(query) = filter.query.as_deref() {
        ensure_dynamic_input(query)?;
    }
    for label in &filter.labels {
        ensure_dynamic_input(label)?;
    }
    Ok(())
}

fn team_pins_equivalent(left: &str, right: &str) -> bool {
    left == right || (!is_uuid(left) && !is_uuid(right) && left.eq_ignore_ascii_case(right))
}

fn team_pin_requires_lookup(requested: Option<&str>, configured: Option<&str>) -> bool {
    matches!((requested, configured), (Some(requested), Some(configured))
        if !team_pins_equivalent(requested, configured))
}

/// A resolved team satisfies the configured pin when its id matches a UUID
/// pin, or when its key matches a key pin ignoring case (id equality is kept
/// for id-shaped pins that do not look like UUIDs).
fn team_matches_pin(team_id: &str, team_key: &str, pin: Option<&str>) -> bool {
    match pin {
        None => true,
        Some(pin) if is_uuid(pin) => team_id == pin,
        Some(pin) => team_id == pin || team_key.eq_ignore_ascii_case(pin),
    }
}

#[cfg(test)]
fn build_list_query(filter: &IssueFilter, team_id: Option<&str>) -> String {
    build_list_page_query(filter, team_id, None, page_size(filter.limit))
}

/// `team_id` is the account's configured team pin. Search has no caller-chosen
/// team, so the pin is applied to every page: a pinned account must not answer
/// a search with another team's issues.
fn build_search_page_query(
    query: &str,
    team_id: Option<&str>,
    after: Option<&str>,
    first: usize,
) -> String {
    let q_escaped = escape_graphql_str(query);
    let team = team_id
        .map(|team_id| format!(", {}", team_condition(team_id)))
        .unwrap_or_default();
    let after = after.map(|cursor| format!(r#", after: "{}""#, escape_graphql_str(cursor)));
    format!(
        r#"query {{
                issues(filter: {{ title: {{ containsIgnoreCase: "{q_escaped}" }}{team} }},
                       first: {}{}, orderBy: updatedAt) {{
                    nodes {{ {ISSUE_FIELDS} }}
                    pageInfo {{ hasNextPage endCursor }}
                }}
            }}"#,
        first.clamp(1, MAX_ISSUE_PAGE_SIZE),
        after.as_deref().unwrap_or("")
    )
}

#[cfg(test)]
fn build_search_query(query: &str, limit: usize) -> String {
    build_search_page_query(query, None, None, page_size(limit))
}

/// Every user-controlled value is a GraphQL variable, so the mutation document
/// itself is constant apart from the shared selection.
fn build_create_mutation() -> String {
    format!(
        r#"mutation($title: String!, $priority: Int, $description: String, $teamId: String!, $projectId: String, $parentId: String, $labelIds: [String!]) {{
            issueCreate(input: {{ title: $title, priority: $priority, description: $description, teamId: $teamId, projectId: $projectId, parentId: $parentId, labelIds: $labelIds }}) {{
                issue {{ {ISSUE_MUTATION_FIELDS} }}
            }}
        }}"#
    )
}

/// The identifier is user-controlled — it arrives from `thegn issue get <id>`,
/// `wt new --from-issue <id>` and the `issues.get` control-API verb — so it is
/// escaped, not spliced raw: an unescaped `"` would terminate the literal and
/// let the caller graft selections onto a document sent with the user's Linear
/// token. A legitimate `ABC-123` is unchanged by the escape.
fn build_get_query(identifier: &str) -> String {
    let identifier = escape_graphql_str(identifier);
    format!(
        r#"query {{ issue(id: "{identifier}") {{
                {ISSUE_FIELDS}
                labels {{ pageInfo {{ hasNextPage endCursor }} }}
                comments(first: {MAX_PAGE_SIZE}) {{
                    nodes {{ id body user {{ name }} createdAt }}
                    pageInfo {{ hasNextPage endCursor }}
                }}
            }} }}"#
    )
}

fn build_comments_page_query(identifier: &str, after: &str) -> String {
    let identifier = escape_graphql_str(identifier);
    let after = escape_graphql_str(after);
    format!(
        r#"query {{ issue(id: "{identifier}") {{
                comments(first: {MAX_PAGE_SIZE}, after: "{after}") {{
                    nodes {{ id body user {{ name }} createdAt }}
                    pageInfo {{ hasNextPage endCursor }}
                }}
            }} }}"#
    )
}

/// A page of an issue's inverse relations: the first page when `after` is
/// `None`, otherwise the page after that cursor.
fn build_relations_page_query(identifier: &str, after: Option<&str>) -> String {
    let identifier = escape_graphql_str(identifier);
    let after = after
        .map(|cursor| format!(r#", after: "{}""#, escape_graphql_str(cursor)))
        .unwrap_or_default();
    format!(
        r#"query {{ issue(id: "{identifier}") {{
                inverseRelations(first: {MAX_PAGE_SIZE}{after}) {{
                    nodes {{ type issue {{ identifier }} }}
                    pageInfo {{ hasNextPage endCursor }}
                }}
            }} }}"#
    )
}

fn build_attachments_page_query(identifier: &str, after: &str) -> String {
    let identifier = escape_graphql_str(identifier);
    let after = escape_graphql_str(after);
    format!(
        r#"query {{ issue(id: "{identifier}") {{
                attachments(first: {MAX_PAGE_SIZE}, after: "{after}") {{
                    nodes {{ url }}
                    pageInfo {{ hasNextPage endCursor }}
                }}
            }} }}"#
    )
}

/// Follow a per-issue connection to its last page. Missing metadata, a missing
/// or repeated cursor and the page cap are errors, so a truncated list is never
/// treated as the whole connection. `what` names the connection in errors.
async fn collect_connection_pages<N, D>(
    op: &mut TrackerHttpOperation<'_>,
    what: &str,
    mut all: Vec<N>,
    mut info: Option<LinearPageInfo>,
    build_query: impl Fn(&str) -> String,
    next_page: impl Fn(D) -> Option<(Vec<N>, Option<LinearPageInfo>)>,
) -> Result<(Vec<N>, LinearPageInfo), IssueError>
where
    D: for<'de> Deserialize<'de>,
{
    #[derive(Serialize)]
    struct Vars {}

    let mut seen_cursors = std::collections::HashSet::new();
    for page_number in 0..MAX_LIST_PAGES {
        let page_info = info.take().ok_or_else(|| {
            IssueError::Parse(format!(
                "Linear {what} pagination incomplete: missing metadata"
            ))
        })?;
        if !page_info.has_next_page {
            return Ok((all, page_info));
        }
        let cursor = page_info.end_cursor.ok_or_else(|| {
            IssueError::Parse(format!(
                "Linear {what} pagination incomplete: missing end cursor"
            ))
        })?;
        if !seen_cursors.insert(cursor.clone()) {
            return Err(IssueError::Parse(format!(
                "Linear {what} pagination incomplete: repeated cursor"
            )));
        }
        if page_number + 1 == MAX_LIST_PAGES {
            break;
        }
        let data: D = LinearBackend::gql(op, &build_query(&cursor), Vars {}).await?;
        let (mut nodes, next_info) = next_page(data).ok_or_else(|| {
            IssueError::Parse(format!("Linear {what} pagination incomplete: missing page"))
        })?;
        all.append(&mut nodes);
        info = next_info;
    }
    Err(IssueError::Parse(format!(
        "Linear {what} pagination incomplete: page cap reached"
    )))
}

/// Read every page of an issue's inverse relations. Returning an error when
/// Linear omits pagination metadata prevents a partial blocker list from being
/// treated as a complete issue.
async fn collect_relation_pages(
    op: &mut TrackerHttpOperation<'_>,
    identifier: &str,
    page: LinearIssueRelationList,
) -> Result<LinearIssueRelationList, IssueError> {
    let (nodes, info) = collect_connection_pages(
        op,
        "blocker",
        page.nodes,
        page.page_info,
        |after| build_relations_page_query(identifier, Some(after)),
        |data: LinearIssueRelations| {
            data.issue
                .inverse_relations
                .map(|page| (page.nodes, page.page_info))
        },
    )
    .await?;
    Ok(LinearIssueRelationList {
        nodes,
        page_info: Some(info),
    })
}

/// Read an issue's blocker relations from scratch: the first page, then every
/// follow-up page.
async fn read_relation_pages(
    op: &mut TrackerHttpOperation<'_>,
    identifier: &str,
) -> Result<LinearIssueRelationList, IssueError> {
    #[derive(Serialize)]
    struct Vars {}

    let query = build_relations_page_query(identifier, None);
    let data: LinearIssueRelations = LinearBackend::gql(op, &query, Vars {}).await?;
    let first = data.issue.inverse_relations.ok_or_else(|| {
        IssueError::Parse("Linear blocker pagination incomplete: missing page".into())
    })?;
    collect_relation_pages(op, identifier, first).await
}

/// Follow the issue's attachment connection past its first page, so
/// `integration_urls` is never silently missing links from a long list. An
/// issue whose response carries no attachment connection is left as is.
async fn complete_attachment_pages(
    op: &mut TrackerHttpOperation<'_>,
    issue: &mut LinearIssue,
) -> Result<(), IssueError> {
    let page = issue.attachments.take().ok_or_else(|| {
        IssueError::Parse("Linear attachment pagination incomplete: missing page".into())
    })?;
    let identifier = issue.identifier.clone();
    let (nodes, info) = collect_connection_pages(
        op,
        "attachment",
        page.nodes,
        page.page_info,
        |after| build_attachments_page_query(&identifier, after),
        |data: LinearIssueAttachments| {
            data.issue
                .attachments
                .map(|page| (page.nodes, page.page_info))
        },
    )
    .await?;
    issue.attachments = Some(LinearAttachmentList {
        nodes,
        page_info: Some(info),
    });
    Ok(())
}

/// A paged listing that already completed earlier rows reports a static
/// reason for an attachment follow-up failure, never a provider message.
fn attachment_incomplete_reason(error: IssueError) -> &'static str {
    match error {
        IssueError::Timeout(_) => LIST_REASONS.deadline,
        IssueError::BodyLimit(why) if why.contains("request") || why.contains("input") => {
            "Linear attachment request exceeds tracker input limit"
        }
        IssueError::BodyLimit(_) => LIST_REASONS.byte_cap,
        IssueError::Parse(_) => "Linear attachment pagination incomplete",
        _ => "Linear attachment follow-up failed",
    }
}

/// One follow-up page of an issue's labels, after `after` (escaped like the
/// comments query: both values are spliced into the document).
fn build_labels_page_query(identifier: &str, after: &str) -> String {
    let identifier = escape_graphql_str(identifier);
    let after = escape_graphql_str(after);
    format!(
        r#"query {{ issue(id: "{identifier}") {{
                labels(first: {MAX_PAGE_SIZE}, after: "{after}") {{
                    nodes {{ name }}
                    pageInfo {{ hasNextPage endCursor }}
                }}
            }} }}"#
    )
}

#[derive(Deserialize)]
struct LinearIssueLabels {
    issue: LinearLabelDetail,
}

#[derive(Deserialize)]
struct LinearLabelDetail {
    labels: Option<LinearLabelList>,
}

/// What the label pager wants next.
#[derive(Debug, PartialEq, Eq)]
enum LabelStep {
    /// Fetch the page after this cursor.
    Fetch(String),
    /// Stop; `true` when every page was read.
    Done(bool),
}

/// Folds an issue's label pages with the comment loop's discipline: a repeated
/// cursor, a missing cursor or the page cap stops paging as incomplete. Names
/// are de-duplicated, keeping first-seen order.
#[derive(Default)]
struct LabelPager {
    labels: Vec<String>,
    seen_names: std::collections::HashSet<String>,
    seen_cursors: std::collections::HashSet<String>,
    pages: usize,
}

impl LabelPager {
    fn absorb(&mut self, names: Vec<String>, info: Option<LinearPageInfo>) -> LabelStep {
        self.pages = self.pages.saturating_add(1);
        for name in names {
            if self.seen_names.insert(name.clone()) {
                self.labels.push(name);
            }
        }
        // Absent metadata on the issue's own page reads as one complete page
        // (an issue with no label connection); on a follow-up page it is a
        // malformed answer, so paging stops incomplete.
        let Some(info) = info else {
            return LabelStep::Done(self.pages == 1);
        };
        if !info.has_next_page {
            return LabelStep::Done(true);
        }
        let Some(cursor) = info.end_cursor else {
            return LabelStep::Done(false);
        };
        if !self.seen_cursors.insert(cursor.clone()) || self.pages >= MAX_LIST_PAGES {
            return LabelStep::Done(false);
        }
        LabelStep::Fetch(cursor)
    }
}

#[derive(Deserialize)]
struct LinearIssueComments {
    issue: LinearCommentDetail,
}

#[derive(Deserialize)]
struct LinearCommentDetail {
    comments: Option<LinearCommentList>,
}

async fn collect_linear_pages<F>(
    op: &mut TrackerHttpOperation<'_>,
    limit: usize,
    reasons: &PageReasons,
    limit_reason: Option<&'static str>,
    build_query: F,
) -> Result<Vec<Issue>, IssueError>
where
    F: Fn(Option<&str>, usize) -> String,
{
    #[derive(Serialize)]
    struct Vars {}
    let mut all = Vec::new();
    let mut after: Option<String> = None;
    let mut seen_cursors = std::collections::HashSet::new();
    let mut seen_ids = std::collections::HashSet::new();
    for page in 0..MAX_LIST_PAGES {
        let first = if limit == 0 {
            MAX_ISSUE_PAGE_SIZE
        } else {
            limit.saturating_sub(all.len()).min(MAX_ISSUE_PAGE_SIZE)
        };
        if first == 0 {
            return Ok(all);
        }
        let query = build_query(after.as_deref(), first);
        // The operation's deadline and byte budget are shared by issue pages
        // and the blocker pages they trigger; running out in either keeps the
        // rows of earlier, fully read pages as a partial list. Rows from the
        // page being read are dropped: their blockers are unknown.
        let budget_partial = |error: IssueError, all: Vec<Issue>| match error {
            IssueError::Timeout(_) if !all.is_empty() => IssueError::PartialList {
                issues: all,
                reason: reasons.deadline,
            },
            IssueError::BodyLimit(why)
                if why == super::http::OPERATION_BYTES_REASON && !all.is_empty() =>
            {
                IssueError::PartialList {
                    issues: all,
                    reason: reasons.byte_cap,
                }
            }
            error => error,
        };
        let data: IssueNodes = match LinearBackend::gql(op, &query, Vars {}).await {
            Ok(data) => data,
            Err(error) => return Err(budget_partial(error, all)),
        };
        let page_info = data.issues.page_info;
        for mut issue in data.issues.nodes {
            let first_relations = issue
                .inverse_relations
                .take()
                .ok_or_else(|| IssueError::Parse("Linear issue omitted inverseRelations".into()))?;
            match collect_relation_pages(op, &issue.identifier, first_relations).await {
                Ok(relations) => issue.inverse_relations = Some(relations),
                Err(error) => return Err(budget_partial(error, all)),
            }
            match complete_attachment_pages(op, &mut issue).await {
                Err(IssueError::Timeout(_)) if !all.is_empty() => {
                    return Err(IssueError::PartialList {
                        issues: all,
                        reason: reasons.deadline,
                    });
                }
                Err(IssueError::BodyLimit(why))
                    if why == super::http::OPERATION_BYTES_REASON && !all.is_empty() =>
                {
                    return Err(IssueError::PartialList {
                        issues: all,
                        reason: reasons.byte_cap,
                    });
                }
                Err(error) => return Err(error),
                Ok(()) => {}
            }
            let issue = linear_issue_to_domain(issue)?;
            // First-seen wins: repeated rows neither appear twice nor consume the caller's limit.
            if seen_ids.insert(issue.id.clone()) {
                all.push(issue);
            }
        }
        let Some(info) = page_info else {
            return Err(IssueError::PartialList {
                issues: all,
                reason: reasons.no_page_info,
            });
        };
        if limit > 0 && all.len() >= limit {
            all.truncate(limit);
            if info.has_next_page
                && let Some(reason) = limit_reason
            {
                return Err(IssueError::PartialList {
                    issues: all,
                    reason,
                });
            }
            return Ok(all);
        }
        if !info.has_next_page {
            return Ok(all);
        }
        let Some(cursor) = info.end_cursor else {
            return Err(IssueError::PartialList {
                issues: all,
                reason: reasons.no_cursor,
            });
        };
        if !seen_cursors.insert(cursor.clone()) {
            return Err(IssueError::PartialList {
                issues: all,
                reason: reasons.repeated_cursor,
            });
        }
        after = Some(cursor);
        if page + 1 == MAX_LIST_PAGES {
            return Err(IssueError::PartialList {
                issues: all,
                reason: reasons.page_cap,
            });
        }
    }
    Ok(all)
}

impl IssueBackend for LinearBackend {
    fn provider_id(&self) -> &str {
        "linear"
    }

    fn caps(&self) -> super::IssueCaps {
        super::IssueCaps {
            patch_status: true,
            patch_title: true,
            patch_priority: true,
            comments: true,
            ..Default::default()
        }
    }

    fn verify_credentials<'a>(&'a self) -> BoxFuture<'a, Result<(), IssueError>> {
        Box::pin(async move {
            let http = self.http()?;
            let mut op = http.operation();
            op.prepare().await?;
            let _: ViewerData = Self::gql(&mut op, VERIFY_QUERY, serde_json::json!({})).await?;
            Ok(())
        })
    }

    fn list_issues<'a>(
        &'a self,
        filter: &'a IssueFilter,
    ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
        Box::pin(async move {
            ensure_list_filter_inputs(filter)?;
            if let Some(requested) = filter.team.as_deref()
                && team_pin_requires_lookup(Some(requested), self.team_id.as_deref())
                && !self.has_team_key(requested).await?
            {
                return Err(IssueError::unsupported(
                    "requested Linear team conflicts with the configured team pin",
                ));
            }
            let http = self.http()?;
            let mut op = http.operation();
            op.prepare().await?;
            if let Some(team_id) = filter.team.as_deref().or(self.team_id.as_deref()) {
                ensure_dynamic_input(team_id)?;
            }
            collect_linear_pages(
                &mut op,
                filter.limit,
                &LIST_REASONS,
                Some(LIST_LIMIT_REASON),
                |after, first| {
                    build_list_page_query(
                        filter,
                        filter.team.as_deref().or(self.team_id.as_deref()),
                        after,
                        first,
                    )
                },
            )
            .await
        })
    }

    fn list_issues_page<'a>(
        &'a self,
        filter: &'a IssueFilter,
        continuation: Option<&'a str>,
    ) -> BoxFuture<'a, Result<IssuePage, IssueError>> {
        Box::pin(async move {
            if filter.repo.is_some() {
                return Err(IssueError::unsupported("Linear repository issue filter"));
            }
            ensure_list_filter_inputs(filter)?;
            if let Some(requested) = filter.team.as_deref()
                && team_pin_requires_lookup(Some(requested), self.team_id.as_deref())
                && !self.has_team_key(requested).await?
            {
                return Err(IssueError::unsupported(
                    "requested Linear team conflicts with the configured team pin",
                ));
            }
            let http = self.http()?;
            let mut op = http.operation();
            op.prepare().await?;
            if let Some(team_id) = filter.team.as_deref().or(self.team_id.as_deref()) {
                ensure_dynamic_input(team_id)?;
            }
            if let Some(cursor) = continuation {
                ensure_dynamic_input(cursor)?;
            }
            let first = page_size(filter.limit);
            let query = build_list_page_query(
                filter,
                filter.team.as_deref().or(self.team_id.as_deref()),
                continuation,
                first,
            );
            let data: IssueNodes = Self::gql(&mut op, &query, serde_json::json!({})).await?;
            let page_info = data.issues.page_info;
            let linear_issues = data.issues.nodes;
            let mut issues = Vec::with_capacity(linear_issues.len());
            for mut issue in linear_issues {
                let Some(first_relations) = issue.inverse_relations.take() else {
                    if !issues.is_empty() {
                        return Err(IssueError::PartialList {
                            issues,
                            reason: "Linear issue omitted inverseRelations",
                        });
                    }
                    return Err(IssueError::Parse(
                        "Linear issue omitted inverseRelations".into(),
                    ));
                };
                issue.inverse_relations =
                    match collect_relation_pages(&mut op, &issue.identifier, first_relations).await
                    {
                        Ok(relations) => Some(relations),
                        Err(error) if !issues.is_empty() => {
                            let reason = match &error {
                                IssueError::BodyLimit(_) => LIST_REASONS.byte_cap,
                                IssueError::Parse(_) => "Linear blocker pagination incomplete",
                                _ => return Err(error),
                            };
                            return Err(IssueError::PartialList { issues, reason });
                        }
                        Err(error) => return Err(error),
                    };
                // Same completeness rule as the unpaged listing and the detail
                // read: `integration_urls` is never built from a first
                // attachment page alone.
                if let Err(error) = complete_attachment_pages(&mut op, &mut issue).await {
                    if issues.is_empty() {
                        return Err(error);
                    }
                    return Err(IssueError::PartialList {
                        issues,
                        reason: attachment_incomplete_reason(error),
                    });
                }
                match linear_issue_to_domain(issue) {
                    Ok(issue) => issues.push(issue),
                    Err(error) => return Err(error),
                }
            }
            let Some(info) = page_info else {
                return Err(IssueError::PartialList {
                    issues,
                    reason: LIST_REASONS.no_page_info,
                });
            };
            if !info.has_next_page {
                return Ok(IssuePage {
                    issues,
                    next_cursor: None,
                });
            }
            let Some(cursor) = info.end_cursor else {
                return Err(IssueError::PartialList {
                    issues,
                    reason: LIST_REASONS.no_cursor,
                });
            };
            if cursor.len() > MAX_DYNAMIC_INPUT_BYTES {
                return Err(IssueError::PartialList {
                    issues,
                    reason: "Linear continuation exceeds tracker input limit",
                });
            }
            if continuation == Some(cursor.as_str()) {
                return Err(IssueError::PartialList {
                    issues,
                    reason: LIST_REASONS.repeated_cursor,
                });
            }
            Ok(IssuePage {
                issues,
                next_cursor: Some(cursor),
            })
        })
    }

    fn get_issue<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<IssueDetail, IssueError>> {
        Box::pin(async move {
            // id is in "linear:ABC-123" form; the raw Linear id is the identifier.
            let identifier = id.strip_prefix("linear:").unwrap_or(id);
            #[derive(Serialize)]
            struct Vars {}
            let http = self.http()?;
            let mut op = http.operation();
            op.prepare().await?;
            ensure_dynamic_input(identifier)?;
            let query = build_get_query(identifier);
            let data: LinearIssueWithComments = Self::gql(&mut op, &query, Vars {}).await?;
            let mut li = data.issue;
            let first_relation_page =
                li.issue.inverse_relations.take().ok_or_else(|| {
                    IssueError::Parse("Linear issue omitted inverseRelations".into())
                })?;
            li.issue.inverse_relations =
                Some(collect_relation_pages(&mut op, identifier, first_relation_page).await?);
            complete_attachment_pages(&mut op, &mut li.issue).await?;
            let first_label_info = li
                .issue
                .labels
                .as_mut()
                .and_then(|labels| labels.page_info.take());
            let mut comment_page = li.comments.ok_or_else(|| {
                IssueError::Parse("Linear comment pagination incomplete: missing comments".into())
            })?;
            let mut comments = comment_page.nodes;
            let mut seen_cursors = std::collections::HashSet::new();
            for page in 0..MAX_LIST_PAGES {
                let info = comment_page.page_info.ok_or_else(|| {
                    IssueError::Parse(
                        "Linear comment pagination incomplete: missing pagination metadata".into(),
                    )
                })?;
                if !info.has_next_page {
                    break;
                }
                let cursor = info.end_cursor.ok_or_else(|| {
                    IssueError::Parse(
                        "Linear comment pagination incomplete: missing end cursor".into(),
                    )
                })?;
                if !seen_cursors.insert(cursor.clone()) {
                    return Err(IssueError::Parse(
                        "Linear comment pagination incomplete: repeated cursor".into(),
                    ));
                }
                if page + 1 == MAX_LIST_PAGES {
                    return Err(IssueError::Parse(
                        "Linear comment pagination incomplete: page cap reached".into(),
                    ));
                }
                let query = build_comments_page_query(identifier, &cursor);
                let data: LinearIssueComments = Self::gql(&mut op, &query, Vars {}).await?;
                comment_page = data.issue.comments.ok_or_else(|| {
                    IssueError::Parse(
                        "Linear comment pagination incomplete: missing comments".into(),
                    )
                })?;
                comments.append(&mut comment_page.nodes);
            }
            let mut seen_comments = std::collections::HashSet::new();
            let comments = comments
                .into_iter()
                .filter(|comment| seen_comments.insert(comment.id.clone()))
                .map(|c| IssueComment {
                    author: c.user.map(|u| u.name).unwrap_or_else(|| "unknown".into()),
                    body: c.body,
                    created_at_ms: parse_updated_at(&c.created_at),
                })
                .collect();
            let mut issue = linear_issue_to_domain(li.issue)?;
            // Label paging is followed, but labels are display data: a failed,
            // cursorless, repeating or capped label page keeps what was read
            // and reports `labels_complete = false` instead of failing the read.
            let mut pager = LabelPager::default();
            let mut step = pager.absorb(std::mem::take(&mut issue.labels), first_label_info);
            let labels_complete = loop {
                let cursor = match step {
                    LabelStep::Done(complete) => break complete,
                    LabelStep::Fetch(cursor) => cursor,
                };
                let query = build_labels_page_query(identifier, &cursor);
                let page = match Self::gql::<_, LinearIssueLabels>(&mut op, &query, Vars {}).await {
                    Ok(data) => data.issue.labels,
                    Err(error) => {
                        tracing::debug!(%error, "Linear label paging stopped; labels incomplete");
                        break false;
                    }
                };
                let Some(page) = page else {
                    tracing::debug!("Linear label page missing labels; labels incomplete");
                    break false;
                };
                let names = page.nodes.into_iter().map(|label| label.name).collect();
                step = pager.absorb(names, page.page_info);
            };
            issue.labels = pager.labels;
            Ok(IssueDetail {
                issue,
                comments,
                // Incomplete comment paging returns an error before reaching this result.
                comments_complete: true,
                labels_complete,
            })
        })
    }

    fn create_issue<'a>(
        &'a self,
        draft: &'a IssueDraft,
    ) -> BoxFuture<'a, Result<Issue, IssueError>> {
        Box::pin(async move {
            // Pass every user-controlled value as a GraphQL variable rather than
            // string-splicing it into the mutation: interpolation breaks on
            // multi-line/quoted/backslash bodies (GraphQL string literals can't hold
            // raw line terminators) and would let a crafted body inject fields.
            ensure_dynamic_input(&draft.title)?;
            if let Some(body) = draft.body.as_deref() {
                ensure_dynamic_input(body)?;
            }
            let project_id = draft.project_id.as_deref();
            if let Some(project_id) = project_id {
                ensure_dynamic_input(project_id)?;
            }
            let parent_id = if let Some(parent) = draft.parent_id.as_deref() {
                ensure_dynamic_input(parent)?;
                Some(parent.strip_prefix("linear:").unwrap_or(parent))
            } else {
                None
            };
            let http = self.http()?;
            let mut op = http.operation();
            op.prepare().await?;

            #[derive(Serialize)]
            struct TeamVars<'a> {
                after: Option<&'a str>,
            }
            #[derive(Deserialize)]
            struct TeamNodes {
                nodes: Vec<LinearTeamId>,
                #[serde(rename = "pageInfo")]
                page_info: Option<LinearPageInfo>,
            }
            #[derive(Deserialize)]
            struct LinearTeamId {
                id: String,
            }
            #[derive(Deserialize)]
            struct TeamData {
                teams: TeamNodes,
            }
            let pinned_team_id = self.team_id.as_deref();
            let mut team_ids = Vec::new();
            let mut after: Option<String> = None;
            let mut seen_cursors = std::collections::HashSet::new();
            loop {
                let data: TeamData = Self::gql(
                    &mut op,
                    "query($after: String) { teams(first: 250, after: $after) { nodes { id } pageInfo { hasNextPage endCursor } } }",
                    TeamVars { after: after.as_deref() },
                )
                .await?;
                team_ids.extend(
                    data.teams
                        .nodes
                        .into_iter()
                        .map(|team| team.id)
                        .filter(|id| pinned_team_id.is_none_or(|pinned| id == pinned)),
                );
                let Some(info) = data.teams.page_info else {
                    return Err(IssueError::Parse(
                        "Linear team lookup omitted pagination metadata".into(),
                    ));
                };
                if !info.has_next_page {
                    break;
                }
                if seen_cursors.len() + 1 >= MAX_LIST_PAGES {
                    return Err(IssueError::Parse(
                        "Linear team lookup page cap reached".into(),
                    ));
                }
                let cursor = info
                    .end_cursor
                    .ok_or_else(|| IssueError::Parse("Linear team lookup omitted cursor".into()))?;
                if !seen_cursors.insert(cursor.clone()) {
                    return Err(IssueError::Parse(
                        "Linear team lookup repeated cursor".into(),
                    ));
                }
                after = Some(cursor);
            }
            let team_id = match team_ids.as_slice() {
                [team_id] => team_id.as_str(),
                [] => {
                    return Err(IssueError::NoCreateTarget {
                        provider: "linear".into(),
                        account: None,
                    });
                }
                _ => {
                    return Err(IssueError::Policy(
                        "Linear create requires a configured team when the account has multiple teams",
                    ));
                }
            };

            // Resolve every requested label in one read before the mutation so
            // an unknown name cannot create an unlabeled issue by accident.
            let label_ids = if draft.labels.is_empty() {
                Vec::new()
            } else {
                for label in &draft.labels {
                    ensure_dynamic_input(label)?;
                }
                #[derive(Deserialize)]
                struct LabelsData {
                    #[serde(rename = "issueLabels")]
                    issue_labels: LinearLabelNodes,
                }
                #[derive(Deserialize)]
                struct LinearLabelNodes {
                    nodes: Vec<LinearLabelId>,
                    #[serde(rename = "pageInfo")]
                    page_info: Option<LinearPageInfo>,
                }
                let mut after: Option<String> = None;
                let mut seen_cursors = std::collections::HashSet::new();
                let mut available = Vec::new();
                let data = loop {
                    let query = "query($names: [String!]!, $teamId: String!, $after: String) { issueLabels(first: 250, after: $after, filter: { name: { in: $names }, or: [{ team: { id: { eq: $teamId } } }, { team: { null: true } }], isGroup: { eq: false } }) { nodes { id name } pageInfo { hasNextPage endCursor } } }";
                    #[derive(Serialize)]
                    struct LabelPageVars<'a> {
                        names: &'a [String],
                        #[serde(rename = "teamId")]
                        team_id: &'a str,
                        after: Option<&'a str>,
                    }
                    let page: LabelsData = Self::gql(
                        &mut op,
                        query,
                        LabelPageVars {
                            names: &draft.labels,
                            team_id,
                            after: after.as_deref(),
                        },
                    )
                    .await?;
                    available.extend(page.issue_labels.nodes);
                    let Some(info) = page.issue_labels.page_info else {
                        return Err(IssueError::Parse(
                            "Linear label lookup omitted pagination metadata".into(),
                        ));
                    };
                    if !info.has_next_page {
                        break available;
                    }
                    if seen_cursors.len() + 1 >= MAX_LIST_PAGES {
                        return Err(IssueError::Parse(
                            "Linear label lookup page cap reached".into(),
                        ));
                    }
                    let cursor = info.end_cursor.ok_or_else(|| {
                        IssueError::Parse("Linear label lookup omitted cursor".into())
                    })?;
                    if !seen_cursors.insert(cursor.clone()) {
                        return Err(IssueError::Parse(
                            "Linear label lookup repeated cursor".into(),
                        ));
                    }
                    after = Some(cursor);
                };
                let mut ids = Vec::with_capacity(draft.labels.len());
                for name in &draft.labels {
                    let matches: Vec<&LinearLabelId> = data
                        .iter()
                        .filter(|label| label.name.eq_ignore_ascii_case(name))
                        .collect();
                    let [label] = matches.as_slice() else {
                        if matches.is_empty() {
                            return Err(IssueError::Parse(format!("unknown Linear label: {name}")));
                        }
                        return Err(IssueError::Parse(format!("ambiguous Linear label: {name}")));
                    };
                    ids.push(label.id.clone());
                }
                ids
            };
            let parent_id = if let Some(parent_id) = parent_id {
                #[derive(Serialize)]
                struct ParentVars<'a> {
                    id: &'a str,
                }
                #[derive(Deserialize)]
                struct ParentData {
                    issue: Option<ParentIssue>,
                }
                #[derive(Deserialize)]
                struct ParentIssue {
                    id: String,
                }
                let parent: ParentData = Self::gql(
                    &mut op,
                    "query($id: String!) { issue(id: $id) { id } }",
                    ParentVars { id: parent_id },
                )
                .await?;
                Some(
                    parent
                        .issue
                        .ok_or_else(|| {
                            IssueError::Parse("Linear parent issue was not found".into())
                        })?
                        .id,
                )
            } else {
                None
            };
            // The write-specific shared selection avoids duplicating the
            // fields that used to let `assignees` survive (THE-72).
            let vars = IssueCreateVars {
                title: &draft.title,
                priority: priority_to_int(draft.priority),
                description: draft.body.as_deref(),
                team_id,
                project_id,
                parent_id: parent_id.as_deref(),
                label_ids: label_ids.iter().map(String::as_str).collect(),
            };
            let query = build_create_mutation();
            let data: IssueCreateData = Self::gql(&mut op, &query, vars).await?;
            let mut created = data
                .issue_create
                .issue
                .ok_or_else(|| IssueError::Api("issueCreate returned no issue".into()))?;
            complete_attachment_pages(&mut op, &mut created).await?;
            linear_issue_to_domain(created)
        })
    }

    fn update_issue<'a>(
        &'a self,
        id: &'a str,
        patch: &'a IssuePatch,
    ) -> BoxFuture<'a, Result<Issue, IssueError>> {
        Box::pin(async move {
            // Escaped for the same reason as `build_get_query` — `issues.update`
            // is a control-API verb, so `id` is not necessarily a local user's.
            let http = self.http()?;
            let mut op = http.operation();
            op.prepare().await?;
            ensure_dynamic_input(id.strip_prefix("linear:").unwrap_or(id))?;
            if let Some(title) = patch.title.as_deref() {
                ensure_dynamic_input(title)?;
            }
            let identifier = escape_graphql_str(id.strip_prefix("linear:").unwrap_or(id));
            #[derive(Serialize)]
            struct Vars {}
            let mut fields = Vec::new();
            if let Some(p) = patch.priority {
                fields.push(format!("priority: {}", priority_to_int(p)));
            }
            if let Some(t) = &patch.title {
                fields.push(format!(r#"title: "{}""#, escape_graphql_str(t)));
            }
            // Resolve the target issue's OWN team workflow states, then pick the
            // single state of the requested type. Never a workspace-wide lookup.
            let mut wanted_state_type: Option<&'static str> = None;
            if let Some(s) = patch.status {
                let type_str = status_to_write_state_type(s);
                let states: TeamStatesData = Self::gql_for_update(
                    &mut op,
                    TEAM_STATES_QUERY,
                    TeamStatesVars {
                        id: id.strip_prefix("linear:").unwrap_or(id),
                    },
                )
                .await?;
                let state_id = pick_team_state(&states, type_str)?;
                fields.push(format!(
                    r#"stateId: "{}""#,
                    checked_workflow_state_id(&state_id)?
                ));
                wanted_state_type = Some(type_str);
            }

            let raw_identifier = id.strip_prefix("linear:").unwrap_or(id);
            if fields.is_empty() {
                // Nothing to change — fetch and return the current state.
                let query = build_get_query(raw_identifier);
                let data: LinearIssueWithComments =
                    Self::gql_for_update(&mut op, &query, Vars {}).await?;
                let mut current = data.issue.issue;
                let first_relations = current.inverse_relations.take().ok_or_else(|| {
                    IssueError::Parse("Linear issue omitted inverseRelations".into())
                })?;
                current.inverse_relations =
                    Some(collect_relation_pages(&mut op, raw_identifier, first_relations).await?);
                complete_attachment_pages(&mut op, &mut current).await?;
                return linear_issue_to_domain(current);
            }

            let fields_str = fields.join(", ");
            let query = format!(
                r#"mutation {{
                issueUpdate(id: "{identifier}", input: {{ {fields_str} }}) {{
                issue {{ {ISSUE_MUTATION_FIELDS} }}
                }}
            }}"#
            );
            let data: IssueUpdateData = Self::gql_for_update(&mut op, &query, Vars {}).await?;
            let mut updated = data.issue_update.issue.ok_or_else(|| {
                IssueError::Api("Linear update failed: update returned no issue".into())
            })?;
            let mut applied = Vec::new();
            let mut unverified = Vec::new();
            if let Some(want) = wanted_state_type {
                let got = updated.state.as_ref().map(|st| st.state_type.as_str());
                if got == Some(want) {
                    applied.push("status");
                } else {
                    unverified.push("status");
                }
            }
            if let Some(want) = patch.title.as_deref() {
                // Linear may normalize surrounding whitespace in issue titles.
                if updated.title.trim() == want.trim() {
                    applied.push("title");
                } else {
                    unverified.push("title");
                }
            }
            if let Some(want) = patch.priority {
                if map_priority(updated.priority) == want {
                    applied.push("priority");
                } else {
                    unverified.push("priority");
                }
            }
            if !unverified.is_empty() {
                return Err(IssueError::PartialUpdate {
                    applied,
                    unapplied: Vec::new(),
                    unverified,
                    source: Box::new(IssueError::Api(
                        "Linear did not apply the requested fields".into(),
                    )),
                });
            }
            // The mutation echo carries no blocker relations, so read them back
            // rather than return an issue that looks unblocked. The write has
            // landed by now: a failed read-back reports every field applied.
            let readback = match read_relation_pages(&mut op, raw_identifier).await {
                Ok(relations) => {
                    updated.inverse_relations = Some(relations);
                    complete_attachment_pages(&mut op, &mut updated).await
                }
                Err(error) => Err(error),
            };
            if let Err(source) = readback {
                return Err(IssueError::PartialUpdate {
                    applied,
                    unapplied: Vec::new(),
                    unverified: Vec::new(),
                    source: Box::new(source),
                });
            }
            linear_issue_to_domain(updated)
        })
    }

    fn add_comment<'a>(
        &'a self,
        id: &'a str,
        body: &'a str,
    ) -> BoxFuture<'a, Result<(), IssueError>> {
        Box::pin(async move {
            let issue_id = id.strip_prefix("linear:").unwrap_or(id);
            ensure_dynamic_input(issue_id)?;
            ensure_dynamic_input(body)?;
            let http = self.http()?;
            let mut op = http.operation();
            op.prepare().await?;
            let data: CommentCreateData = Self::gql_for_update(
                &mut op,
                COMMENT_CREATE_MUTATION,
                CommentCreateVars { issue_id, body },
            )
            .await?;
            if !data.comment_create.success {
                return Err(IssueError::Api(
                    "Linear update failed: comment was not created".into(),
                ));
            }
            Ok(())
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
            let team_id = self.team_id.as_deref();
            if let Some(team_id) = team_id {
                ensure_dynamic_input(team_id)?;
            }
            collect_linear_pages(&mut op, limit, &SEARCH_REASONS, None, |after, first| {
                build_search_page_query(query_str, team_id, after, first)
            })
            .await
        })
    }

    fn has_team_key<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<bool, IssueError>> {
        Box::pin(async move {
            #[derive(Serialize)]
            struct Vars<'a> {
                key: &'a str,
            }
            #[derive(Deserialize)]
            struct Team {
                id: String,
                key: String,
            }
            #[derive(Deserialize)]
            struct Teams {
                nodes: Vec<Team>,
            }
            #[derive(Deserialize)]
            struct Data {
                teams: Teams,
            }

            let http = self.http()?;
            let mut op = http.operation();
            op.prepare().await?;
            ensure_dynamic_input(key)?;
            let data: Data = Self::gql(&mut op, TEAM_KEY_QUERY, Vars { key }).await?;
            Ok(data.teams.nodes.iter().any(|team| {
                team.key.eq_ignore_ascii_case(key)
                    && team_matches_pin(&team.id, &team.key, self.team_id.as_deref())
            }))
        })
    }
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

    #[test]
    fn linear_update_diagnostics_use_safe_reasons_and_hide_provider_text() {
        assert_eq!(
            safe_linear_update_reason(["You do not have permission to update this issue".into()]),
            "Linear update failed: permission denied"
        );
        assert_eq!(
            safe_linear_update_reason(std::iter::repeat_n("x".to_string(), 5)),
            "Linear update failed: rejected by Linear"
        );
        assert_eq!(
            safe_linear_update_reason(
                std::iter::repeat_n("x".to_string(), MAX_GRAPHQL_ERROR_MESSAGES)
                    .chain(["permission denied".to_string()])
            ),
            "Linear update failed: rejected by Linear"
        );
        assert_eq!(
            safe_linear_update_reason([format!(
                "{} permission denied",
                "x".repeat(MAX_GRAPHQL_ERROR_MESSAGE_CHARS)
            )]),
            "Linear update failed: rejected by Linear"
        );
        assert_eq!(
            safe_linear_update_reason(["workflow state\nsecret-token".into()]),
            "Linear update failed: requested workflow state is unavailable"
        );
    }

    fn state(ty: &str) -> Option<LinearState> {
        serde_json::from_value(json!({ "type": ty })).unwrap()
    }

    /// The pager's verdict on an issue's own (first) label page.
    fn first_page_step(issue: LinearIssue) -> LabelStep {
        let (names, info) = match issue.labels {
            Some(list) => (
                list.nodes.into_iter().map(|label| label.name).collect(),
                list.page_info,
            ),
            None => (Vec::new(), None),
        };
        LabelPager::default().absorb(names, info)
    }

    #[test]
    fn labels_complete_reads_the_label_page_info() {
        let issue = |labels| {
            serde_json::from_value::<LinearIssue>(json!({
                "id": "u",
                "identifier": "ABC-1",
                "title": "t",
                "url": "https://linear.app/x/issue/ABC-1",
                "updatedAt": "1970-01-01T00:00:04Z",
                "labels": labels
            }))
            .unwrap()
        };

        let partial = issue(json!({
            "nodes": [{"name": "a"}],
            "pageInfo": {"hasNextPage": true, "endCursor": "c"}
        }));
        assert_eq!(first_page_step(partial), LabelStep::Fetch("c".into()));

        let complete = issue(json!({
            "nodes": [{"name": "a"}],
            "pageInfo": {"hasNextPage": false, "endCursor": null}
        }));
        assert_eq!(first_page_step(complete), LabelStep::Done(true));

        let absent_metadata = issue(json!({"nodes": [{"name": "a"}]}));
        assert_eq!(first_page_step(absent_metadata), LabelStep::Done(true));

        let no_cursor = issue(json!({
            "nodes": [{"name": "a"}],
            "pageInfo": {"hasNextPage": true, "endCursor": null}
        }));
        assert_eq!(first_page_step(no_cursor), LabelStep::Done(false));

        let absent_labels = serde_json::from_value::<LinearIssue>(json!({
            "id": "u",
            "identifier": "ABC-1",
            "title": "t",
            "url": "https://linear.app/x/issue/ABC-1",
            "updatedAt": "1970-01-01T00:00:04Z"
        }))
        .unwrap();
        assert_eq!(first_page_step(absent_labels), LabelStep::Done(true));
    }

    #[test]
    fn get_query_asks_for_label_end_cursor() {
        let query = build_get_query("ABC-1");
        assert!(query.contains("labels { pageInfo { hasNextPage endCursor } }"));
        assert!(query.contains("comments(first: 250)"));
    }

    #[test]
    fn list_query_pushes_down_team_project_query_and_status_filters() {
        let query = build_list_query(
            &IssueFilter {
                statuses: vec![IssueStatus::Backlog],
                project_id: Some("Runtime Security & Host Architecture".into()),
                query: Some("sandbox".into()),
                team: Some("THE".into()),
                labels: vec!["Dogfood".into()],
                ..Default::default()
            },
            None,
        );
        assert!(
            query.contains(r#"team: { key: { eqIgnoreCase: "THE" } }"#),
            "{query}"
        );
        assert!(
            query.contains(r#"labels: { some: { name: { in: ["Dogfood"] } } }"#),
            "{query}"
        );
        let uuid_query = build_list_page_query(
            &IssueFilter::default(),
            Some("00000000-0000-0000-0000-000000000001"),
            Some("resume"),
            100,
        );
        assert!(
            uuid_query.contains(r#"team: { id: { eq: "00000000-0000-0000-0000-000000000001" } }"#)
        );
        assert!(uuid_query.contains(r#"after: "resume""#));
        assert!(
            query.contains(r#"project: { name: { eq: "Runtime Security & Host Architecture" } }"#),
            "{query}"
        );
        assert!(
            query.contains(r#"title: { containsIgnoreCase: "sandbox" }"#),
            "{query}"
        );
        assert!(
            query.contains(r#"state: { type: { in: ["backlog", "triage"] } }"#),
            "{query}"
        );
    }

    #[test]
    fn list_query_matches_a_team_key_case_insensitively_like_the_pin_check() {
        let query = build_list_query(
            &IssueFilter {
                team: Some("the".into()),
                ..Default::default()
            },
            Some("00000000-0000-0000-0000-000000000001"),
        );
        assert!(
            query.contains(r#"team: { key: { eqIgnoreCase: "the" } }"#),
            "{query}"
        );
        assert!(!query.contains(r#"key: { eq:"#), "{query}");
    }

    #[test]
    fn requested_team_must_remain_within_the_configured_team_pin() {
        assert!(!team_pin_requires_lookup(Some("THE"), Some("THE")));
        assert!(team_pin_requires_lookup(Some("AGE"), Some("THE")));
        assert!(!team_pin_requires_lookup(Some("THE"), None));
    }

    #[tokio::test]
    async fn request_for_a_different_team_is_rejected_by_the_configured_pin() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let route_calls = Arc::clone(&calls);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |_request: Request| {
                let route_calls = Arc::clone(&route_calls);
                async move {
                    route_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let payload = json!({"data":{"teams":{"nodes":[{"id":"age-id","key":"AGE"}]}}});
                    let mut response =
                        (StatusCode::OK, Body::from(payload.to_string())).into_response();
                    response.headers_mut().insert(
                        reqwest::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    response
                }
            }));
            axum::serve(listener, app).await.unwrap();
        });
        let backend = LinearBackend::new_for_test(
            "linear-secret".into(),
            Some("the-id".into()),
            Arc::new(TrackerHttpBudget::with_permits(1)),
            &format!("http://{address}"),
        );
        let result = backend
            .list_issues(&IssueFilter {
                team: Some("AGE".into()),
                ..Default::default()
            })
            .await;

        assert!(matches!(result, Err(IssueError::Unsupported(_))));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[test]
    fn team_pin_matching_is_case_insensitive_for_keys_and_by_id_for_uuids() {
        assert!(!team_pin_requires_lookup(Some("the"), Some("THE")));
        assert!(!team_pin_requires_lookup(Some("THE"), Some("THE")));
        assert!(team_pin_requires_lookup(Some("AGE"), Some("THE")));
        let uuid = "00000000-0000-0000-0000-000000000001";
        let other = "00000000-0000-0000-0000-000000000002";
        assert!(!team_pin_requires_lookup(Some(uuid), Some(uuid)));
        assert!(team_pin_requires_lookup(Some(other), Some(uuid)));
        assert!(team_matches_pin("team-uuid", "THE", None));
        assert!(team_matches_pin("team-uuid", "THE", Some("THE")));
        assert!(team_matches_pin("team-uuid", "THE", Some("the")));
        assert!(!team_matches_pin("team-uuid", "THE", Some("AGE")));
        assert!(team_matches_pin(uuid, "THE", Some(uuid)));
        assert!(!team_matches_pin(other, "THE", Some(uuid)));
        assert!(!team_matches_pin(other, uuid, Some(uuid)));
    }

    #[tokio::test]
    async fn team_key_lookup_accepts_configured_key_pin_with_different_case() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |_request: Request| async move {
                let payload = json!({"data":{"teams":{"nodes":[{"id":"team-uuid","key":"THE"}]}}});
                let mut response =
                    (StatusCode::OK, Body::from(payload.to_string())).into_response();
                response.headers_mut().insert(
                    reqwest::header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                );
                response
            }));
            axum::serve(listener, app).await.unwrap();
        });
        let backend = LinearBackend::new_for_test(
            "linear-secret".into(),
            Some("THE".into()),
            Arc::new(TrackerHttpBudget::with_permits(1)),
            &format!("http://{address}"),
        );
        assert!(backend.has_team_key("the").await.unwrap());
        assert!(!backend.has_team_key("age").await.unwrap());
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn listing_team_key_pin_accepts_a_differently_cased_team_key() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let queries = Arc::new(std::sync::Mutex::new(Vec::new()));
        let route_queries = Arc::clone(&queries);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |request: Request| {
                let route_queries = Arc::clone(&route_queries);
                async move {
                    let body = axum::body::to_bytes(request.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let query = request["query"].as_str().unwrap().to_string();
                    let is_team_lookup = query.contains("teams(");
                    route_queries.lock().unwrap().push(query);
                    let payload = if is_team_lookup {
                        json!({"data":{"teams":{"nodes":[{"id":"team-uuid","key":"THE"}]}}})
                    } else {
                        json!({"data":{"issues":{"nodes":[list_item(1)],"pageInfo":{"hasNextPage":false,"endCursor":null}}}})
                    };
                    let mut response =
                        (StatusCode::OK, Body::from(payload.to_string())).into_response();
                    response.headers_mut().insert(
                        reqwest::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    response
                }
            }));
            axum::serve(listener, app).await.unwrap();
        });
        let backend = LinearBackend::new_for_test(
            "linear-secret".into(),
            Some("THE".into()),
            Arc::new(TrackerHttpBudget::with_permits(1)),
            &format!("http://{address}"),
        );
        let filter = IssueFilter {
            team: Some("the".into()),
            ..Default::default()
        };
        let listed = backend.list_issues(&filter).await.unwrap();
        assert_eq!(listed.len(), 1);
        let page = backend.list_issues_page(&filter, None).await.unwrap();
        assert_eq!(page.issues.len(), 1);
        let queries = queries.lock().unwrap().clone();
        assert_eq!(queries.len(), 2);
        for query in &queries {
            assert!(
                query.contains(r#"team: { key: { eqIgnoreCase: "the" } }"#),
                "{query}"
            );
        }
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[test]
    fn create_mutation_supports_parent_project_and_labels() {
        let query = build_create_mutation();
        assert!(query.contains("$teamId: String!"));
        assert!(query.contains("projectId: $projectId"));
        assert!(query.contains("parentId: $parentId"));
        assert!(query.contains("labelIds: $labelIds"));
        assert!(query.contains("$labelIds: [String!]"));
    }

    #[test]
    fn create_mutation_variables_snapshot_required_team_and_child_fields() {
        let vars = IssueCreateVars {
            title: "Follow-up",
            priority: 2,
            description: Some("repro steps"),
            team_id: "team-uuid",
            project_id: Some("project-uuid"),
            parent_id: Some("parent-uuid"),
            label_ids: vec!["label-bug", "label-agent"],
        };
        assert_eq!(
            serde_json::to_value(vars).unwrap(),
            json!({
                "title": "Follow-up",
                "priority": 2,
                "description": "repro steps",
                "teamId": "team-uuid",
                "projectId": "project-uuid",
                "parentId": "parent-uuid",
                "labelIds": ["label-bug", "label-agent"]
            })
        );
    }

    #[test]
    fn list_query_defaults_to_active_statuses() {
        let query = build_list_query(&IssueFilter::default(), Some("THE"));
        assert!(
            query.contains(
                r#"state: { type: { in: ["backlog", "triage", "unstarted", "started"] } }"#
            ),
            "{query}"
        );
        assert!(!query.contains("completed"), "{query}");
        assert!(!query.contains("canceled"), "{query}");
    }

    #[test]
    fn labels_page_query_escapes_identifier_and_cursor() {
        let query = build_labels_page_query("ABC-1\"} x", "cur\"sor\n");
        assert!(query.contains(r#"issue(id: "ABC-1\"} x")"#), "{query}");
        assert!(
            query.contains(r#"labels(first: 250, after: "cur\"sor\n")"#),
            "{query}"
        );
        assert!(query.contains("pageInfo { hasNextPage endCursor }"));
        assert!(!query.contains("comments"));
    }

    /// Outcome of folding canned label pages: the labels kept, whether every
    /// page was read, and the cursors the pager asked for.
    type LabelFold = (Vec<String>, bool, Vec<String>);

    /// Drive the pager over JSON label pages exactly as `get_issue` does: the
    /// first page is the issue's own, later pages answer the follow-up query.
    fn fold_label_pages(pages: &[String]) -> LabelFold {
        let mut pages = pages.iter().map(|page| {
            serde_json::from_str::<LinearLabelList>(page).expect("label page fixture parses")
        });
        let mut pager = LabelPager::default();
        let first = pages.next().expect("a first label page");
        let names = first.nodes.into_iter().map(|label| label.name).collect();
        let mut step = pager.absorb(names, first.page_info);
        let mut asked = Vec::new();
        let complete = loop {
            match step {
                LabelStep::Done(complete) => break complete,
                LabelStep::Fetch(cursor) => {
                    asked.push(cursor);
                    let page = pages.next().expect("the pager asked past the fixtures");
                    let names = page.nodes.into_iter().map(|label| label.name).collect();
                    step = pager.absorb(names, page.page_info);
                }
            }
        };
        (pager.labels, complete, asked)
    }

    /// Each fixture page as minified and as pretty-printed JSON.
    fn label_page_texts(pages: &[serde_json::Value]) -> [Vec<String>; 2] {
        [
            pages
                .iter()
                .map(|page| serde_json::to_string(page).unwrap())
                .collect(),
            pages
                .iter()
                .map(|page| serde_json::to_string_pretty(page).unwrap())
                .collect(),
        ]
    }

    #[test]
    fn fold_label_pages_reads_two_pages_complete_and_deduplicated() {
        let pages = [
            json!({
                "nodes": [{"name": "bug"}, {"name": "ui"}],
                "pageInfo": {"hasNextPage": true, "endCursor": "c-1"}
            }),
            json!({
                "nodes": [{"name": "ui"}, {"name": "perf"}],
                "pageInfo": {"hasNextPage": false, "endCursor": null}
            }),
        ];
        for texts in label_page_texts(&pages) {
            let (labels, complete, asked) = fold_label_pages(&texts);
            assert_eq!(labels, ["bug", "ui", "perf"]);
            assert!(complete);
            assert_eq!(asked, ["c-1"]);
        }
    }

    #[test]
    fn fold_label_pages_repeated_cursor_is_incomplete_and_keeps_first_page() {
        let pages = [
            json!({
                "nodes": [{"name": "bug"}],
                "pageInfo": {"hasNextPage": true, "endCursor": "same"}
            }),
            json!({
                "nodes": [{"name": "ui"}],
                "pageInfo": {"hasNextPage": true, "endCursor": "same"}
            }),
        ];
        for texts in label_page_texts(&pages) {
            let (labels, complete, asked) = fold_label_pages(&texts);
            assert!(!complete);
            assert_eq!(labels.first().map(String::as_str), Some("bug"));
            assert_eq!(asked, ["same"]);
        }
    }

    #[test]
    fn fold_label_pages_stops_incomplete_at_the_page_cap() {
        let pages = (0..MAX_LIST_PAGES)
            .map(|page| {
                json!({
                    "nodes": [{"name": format!("l{page}")}],
                    "pageInfo": {"hasNextPage": true, "endCursor": format!("c-{page}")}
                })
            })
            .collect::<Vec<_>>();
        for texts in label_page_texts(&pages) {
            let (labels, complete, asked) = fold_label_pages(&texts);
            assert!(!complete);
            assert_eq!(labels.len(), MAX_LIST_PAGES);
            assert_eq!(asked.len(), MAX_LIST_PAGES - 1);
        }
    }

    #[test]
    fn fold_label_pages_follow_up_without_metadata_is_incomplete() {
        let pages = [
            json!({
                "nodes": [{"name": "bug"}],
                "pageInfo": {"hasNextPage": true, "endCursor": "c-1"}
            }),
            json!({"nodes": [{"name": "ui"}]}),
        ];
        for texts in label_page_texts(&pages) {
            let (labels, complete, _) = fold_label_pages(&texts);
            assert!(!complete);
            assert_eq!(labels, ["bug", "ui"]);
        }
    }

    async fn run_get(
        responses: Vec<serde_json::Value>,
    ) -> (Result<IssueDetail, IssueError>, Vec<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let queries = Arc::new(std::sync::Mutex::new(Vec::new()));
        let route_queries = Arc::clone(&queries);
        let responses = Arc::new(responses);
        let route_responses = Arc::clone(&responses);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |request: Request| {
                let route_queries = Arc::clone(&route_queries);
                let route_responses = Arc::clone(&route_responses);
                async move {
                    let body = axum::body::to_bytes(request.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let mut queries = route_queries.lock().unwrap();
                    let index = queries.len();
                    queries.push(request["query"].as_str().unwrap().to_string());
                    drop(queries);
                    let payload = route_responses
                        .get(index)
                        .or_else(|| route_responses.last())
                        .expect("at least one Linear fixture response");
                    let mut response =
                        (StatusCode::OK, Body::from(payload.to_string())).into_response();
                    response.headers_mut().insert(
                        reqwest::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    response
                }
            }));
            axum::serve(listener, app).await.unwrap();
        });
        let backend = LinearBackend::new_for_test(
            "linear-secret".into(),
            None,
            Arc::new(TrackerHttpBudget::with_permits(1)),
            &format!("http://{address}"),
        );
        let result = backend.get_issue("linear:ABC-1").await;
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        let queries = queries.lock().unwrap().clone();
        (result, queries)
    }

    /// The issue's own page: two labels, more to come, comments complete.
    fn issue_with_label_page() -> serde_json::Value {
        let mut issue = list_item(1);
        issue["labels"] = json!({
            "nodes": [{"name": "bug"}, {"name": "ui"}],
            "pageInfo": {"hasNextPage": true, "endCursor": "l-1"}
        });
        issue["comments"] = json!({
            "nodes": [],
            "pageInfo": {"hasNextPage": false, "endCursor": null}
        });
        json!({"data": {"issue": issue}})
    }

    #[tokio::test]
    async fn get_issue_follows_label_cursors() {
        let (result, queries) = run_get(vec![
            issue_with_label_page(),
            json!({"data": {"issue": {"labels": {
                "nodes": [{"name": "ui"}, {"name": "perf"}],
                "pageInfo": {"hasNextPage": false, "endCursor": null}
            }}}}),
        ])
        .await;
        let detail = result.unwrap();
        assert_eq!(detail.issue.labels, ["bug", "ui", "perf"]);
        assert!(detail.labels_complete);
        assert!(detail.comments_complete);
        assert_eq!(queries.len(), 2);
        assert!(
            queries[1].contains(r#"labels(first: 250, after: "l-1")"#),
            "{}",
            queries[1]
        );
    }

    #[tokio::test]
    async fn get_issue_maps_linear_blockers() {
        let mut issue = issue_with_label_page();
        issue["data"]["issue"]["inverseRelations"] = json!({
            "nodes": [
                {"type": "blocks", "issue": {"identifier": "THE-2874"}},
                {"type": "related", "issue": {"identifier": "THE-3000"}},
                {"type": "blocks", "issue": null}
            ],
            "pageInfo": {"hasNextPage": false, "endCursor": null}
        });
        let (result, queries) = run_get(vec![
            issue,
            json!({"data": {"issue": {"labels": {
                "nodes": [],
                "pageInfo": {"hasNextPage": false, "endCursor": null}
            }}}}),
        ])
        .await;
        let detail = result.unwrap();
        assert_eq!(detail.issue.blocked_by, ["linear:THE-2874"]);
        assert!(queries[0].contains("inverseRelations(first: 10)"));
        assert!(queries[0].contains("issue { identifier }"));
    }

    #[tokio::test]
    async fn get_issue_reads_blocker_on_second_relation_page() {
        let mut issue = issue_with_label_page();
        issue["data"]["issue"]["inverseRelations"] = json!({
            "nodes": [{"type": "related", "issue": {"identifier": "THE-3000"}}],
            "pageInfo": {"hasNextPage": true, "endCursor": "r-1"}
        });
        let (result, queries) = run_get(vec![
            issue,
            json!({"data": {"issue": {"inverseRelations": {
                "nodes": [{"type": "blocks", "issue": {"identifier": "THE-2874"}}],
                "pageInfo": {"hasNextPage": false, "endCursor": null}
            }}}}),
            json!({"data": {"issue": {"labels": {
                "nodes": [],
                "pageInfo": {"hasNextPage": false, "endCursor": null}
            }}}}),
        ])
        .await;
        let detail = result.unwrap();
        assert_eq!(detail.issue.blocked_by, ["linear:THE-2874"]);
        assert_eq!(queries.len(), 3);
        assert!(queries[1].contains(r#"inverseRelations(first: 250, after: "r-1")"#));
    }

    #[tokio::test]
    async fn get_issue_label_page_failure_keeps_first_page() {
        let (result, queries) = run_get(vec![
            issue_with_label_page(),
            json!({"errors": [{"message": "boom"}]}),
        ])
        .await;
        let detail = result.unwrap();
        assert_eq!(detail.issue.labels, ["bug", "ui"]);
        assert!(!detail.labels_complete);
        assert_eq!(queries.len(), 2);
    }

    #[tokio::test]
    async fn get_issue_follows_attachment_cursors() {
        // HUNT-svc-28: only the default first attachment page was read, so
        // `integration_urls` silently lost PR links on a long list.
        let mut issue = list_item(1);
        issue["attachments"] = json!({
            "nodes": [{"url": "https://github.com/acme/repo/pull/1"}],
            "pageInfo": {"hasNextPage": true, "endCursor": "a-1"}
        });
        issue["comments"] = json!({
            "nodes": [],
            "pageInfo": {"hasNextPage": false, "endCursor": null}
        });
        let (result, queries) = run_get(vec![
            json!({"data": {"issue": issue}}),
            json!({"data": {"issue": {"attachments": {
                "nodes": [{"url": "https://github.com/acme/repo/pull/2"}],
                "pageInfo": {"hasNextPage": false, "endCursor": null}
            }}}}),
        ])
        .await;
        let detail = result.unwrap();
        assert_eq!(
            detail.issue.integration_urls,
            [
                "https://github.com/acme/repo/pull/1",
                "https://github.com/acme/repo/pull/2"
            ]
        );
        assert_eq!(queries.len(), 2);
        assert!(queries[0].contains("attachments(first: 50)"));
        assert!(queries[1].contains(r#"attachments(first: 250, after: "a-1")"#));
    }

    #[tokio::test]
    async fn get_issue_rejects_attachment_page_without_metadata() {
        let mut issue = list_item(1);
        issue["attachments"] = json!({"nodes": [{"url": "https://github.com/acme/repo/pull/1"}]});
        issue["comments"] = json!({
            "nodes": [],
            "pageInfo": {"hasNextPage": false, "endCursor": null}
        });
        let (result, _) = run_get(vec![json!({"data": {"issue": issue}})]).await;
        assert!(matches!(
            result,
            Err(IssueError::Parse(ref message))
                if message == "Linear attachment pagination incomplete: missing metadata"
        ));
    }

    #[tokio::test]
    async fn get_issue_rejects_missing_or_null_attachment_connection() {
        for omitted in [true, false] {
            let mut issue = list_item(1);
            if omitted {
                assert!(
                    issue
                        .as_object_mut()
                        .unwrap()
                        .remove("attachments")
                        .is_some()
                );
            } else {
                issue["attachments"] = serde_json::Value::Null;
            }
            issue["comments"] = json!({
                "nodes": [],
                "pageInfo": {"hasNextPage": false, "endCursor": null}
            });
            let (result, _) = run_get(vec![json!({"data": {"issue": issue}})]).await;
            assert!(matches!(
                result,
                Err(IssueError::Parse(ref message))
                    if message == "Linear attachment pagination incomplete: missing page"
            ));
        }
    }

    #[test]
    fn attachment_connection_requires_nodes() {
        let page = json!({
            "pageInfo": {"hasNextPage": false, "endCursor": null}
        });
        assert!(serde_json::from_value::<LinearAttachmentList>(page).is_err());
    }

    fn list_item(n: usize) -> serde_json::Value {
        json!({
            "id": format!("linear-id-{n}"),
            "identifier": format!("ABC-{n}"),
            "title": format!("Issue {n}"),
            "description": null,
            "state": {"type": "unstarted"},
            "priority": 2,
            "assignee": null,
            "labels": {"nodes": []},
            "attachments": {
                "nodes": [],
                "pageInfo": {"hasNextPage": false, "endCursor": null}
            },
            "inverseRelations": {
                "nodes": [],
                "pageInfo": {"hasNextPage": false, "endCursor": null}
            },
            "branchName": null,
            "dueDate": null,
            "url": format!("https://linear.app/acme/issue/ABC-{n}"),
            "updatedAt": "2026-09-01T00:00:00Z"
        })
    }

    async fn run_search(
        limit: usize,
        responses: Vec<serde_json::Value>,
        budget: Arc<TrackerHttpBudget>,
    ) -> (Result<Vec<Issue>, IssueError>, Vec<String>) {
        run_search_with_team(None, limit, responses, budget).await
    }

    async fn run_search_with_team(
        team_id: Option<&str>,
        limit: usize,
        responses: Vec<serde_json::Value>,
        budget: Arc<TrackerHttpBudget>,
    ) -> (Result<Vec<Issue>, IssueError>, Vec<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let queries = Arc::new(std::sync::Mutex::new(Vec::new()));
        let route_queries = Arc::clone(&queries);
        let responses = Arc::new(responses);
        let route_responses = Arc::clone(&responses);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |request: Request| {
                let route_queries = Arc::clone(&route_queries);
                let route_responses = Arc::clone(&route_responses);
                async move {
                    let body = axum::body::to_bytes(request.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let mut queries = route_queries.lock().unwrap();
                    let index = queries.len();
                    queries.push(request["query"].as_str().unwrap().to_string());
                    drop(queries);
                    let payload = route_responses
                        .get(index)
                        .or_else(|| route_responses.last())
                        .expect("at least one Linear fixture response");
                    let mut response =
                        (StatusCode::OK, Body::from(payload.to_string())).into_response();
                    response.headers_mut().insert(
                        reqwest::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    response
                }
            }));
            axum::serve(listener, app).await.unwrap();
        });
        let backend = LinearBackend::new_for_test(
            "linear-secret".into(),
            team_id.map(str::to_string),
            budget,
            &format!("http://{address}"),
        );
        let result = backend.search("needle", limit).await;
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        let queries = queries.lock().unwrap().clone();
        (result, queries)
    }

    async fn run_list(
        limit: usize,
        responses: Vec<serde_json::Value>,
        budget: Arc<TrackerHttpBudget>,
    ) -> (Result<Vec<Issue>, IssueError>, Vec<String>) {
        run_list_with_filter(
            IssueFilter {
                limit,
                ..Default::default()
            },
            responses,
            budget,
        )
        .await
    }

    async fn run_list_with_filter(
        filter: IssueFilter,
        responses: Vec<serde_json::Value>,
        budget: Arc<TrackerHttpBudget>,
    ) -> (Result<Vec<Issue>, IssueError>, Vec<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let queries = Arc::new(std::sync::Mutex::new(Vec::new()));
        let route_queries = Arc::clone(&queries);
        let responses = Arc::new(responses);
        let route_responses = Arc::clone(&responses);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |request: Request| {
                let route_queries = Arc::clone(&route_queries);
                let route_responses = Arc::clone(&route_responses);
                async move {
                    let body = axum::body::to_bytes(request.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let mut queries = route_queries.lock().unwrap();
                    let index = queries.len();
                    queries.push(request["query"].as_str().unwrap().to_string());
                    drop(queries);
                    let payload = route_responses
                        .get(index)
                        .or_else(|| route_responses.last())
                        .expect("at least one Linear fixture response");
                    let mut response =
                        (StatusCode::OK, Body::from(payload.to_string())).into_response();
                    response.headers_mut().insert(
                        reqwest::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    response
                }
            }));
            axum::serve(listener, app).await.unwrap();
        });
        let backend = LinearBackend::new_for_test(
            "linear-secret".into(),
            None,
            budget,
            &format!("http://{address}"),
        );
        let result = backend.list_issues(&filter).await;
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        let queries = queries.lock().unwrap().clone();
        (result, queries)
    }

    async fn run_list_page(
        filter: IssueFilter,
        continuation: Option<&str>,
        responses: Vec<serde_json::Value>,
        budget: Arc<TrackerHttpBudget>,
    ) -> (Result<IssuePage, IssueError>, Vec<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let queries = Arc::new(std::sync::Mutex::new(Vec::new()));
        let route_queries = Arc::clone(&queries);
        let responses = Arc::new(responses);
        let route_responses = Arc::clone(&responses);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |request: Request| {
                let route_queries = Arc::clone(&route_queries);
                let route_responses = Arc::clone(&route_responses);
                async move {
                    let body = axum::body::to_bytes(request.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let index = {
                        let mut queries = route_queries.lock().unwrap();
                        let index = queries.len();
                        queries.push(request["query"].as_str().unwrap().to_string());
                        index
                    };
                    let payload = route_responses
                        .get(index)
                        .or_else(|| route_responses.last())
                        .expect("at least one Linear fixture response");
                    let mut response =
                        (StatusCode::OK, Body::from(payload.to_string())).into_response();
                    response.headers_mut().insert(
                        reqwest::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    response
                }
            }));
            axum::serve(listener, app).await.unwrap();
        });
        let backend = LinearBackend::new_for_test(
            "linear-secret".into(),
            None,
            budget,
            &format!("http://{address}"),
        );
        let result = backend.list_issues_page(&filter, continuation).await;
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        let queries = queries.lock().unwrap().clone();
        (result, queries)
    }

    #[tokio::test]
    async fn paged_listing_reaches_beyond_200_and_reapplies_filters() {
        use std::sync::Mutex;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let queries = Arc::new(Mutex::new(Vec::new()));
        let route_queries = Arc::clone(&queries);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let route_calls = Arc::clone(&calls);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |request: Request| {
                let route_queries = Arc::clone(&route_queries);
                let route_calls = Arc::clone(&route_calls);
                async move {
                    let body = axum::body::to_bytes(request.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    route_queries
                        .lock()
                        .unwrap()
                        .push(request["query"].as_str().unwrap().to_string());
                    let call = route_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let start = call * 100 + 1;
                    let nodes = (start..start + 100).map(list_item).collect::<Vec<_>>();
                    let payload = json!({"data":{"issues":{
                        "nodes":nodes,
                        "pageInfo":{"hasNextPage":call < 2,"endCursor":format!("cursor-{call}")}
                    }}});
                    let mut response =
                        (StatusCode::OK, Body::from(payload.to_string())).into_response();
                    response.headers_mut().insert(
                        reqwest::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    response
                }
            }));
            axum::serve(listener, app).await.unwrap();
        });
        let backend = LinearBackend::new_for_test(
            "linear-secret".into(),
            Some("THE".into()),
            Arc::new(TrackerHttpBudget::with_permits(1)),
            &format!("http://{address}"),
        );
        let filter = IssueFilter {
            statuses: vec![IssueStatus::Todo],
            project_id: Some("runtime".into()),
            labels: vec!["Dogfood".into(), "priority".into()],
            query: Some("sandbox".into()),
            ..Default::default()
        };
        let mut cursor = None;
        let mut issues = Vec::new();
        loop {
            let page = backend
                .list_issues_page(&filter, cursor.as_deref())
                .await
                .unwrap();
            issues.extend(page.issues);
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(issues.len(), 300);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);
        {
            let queries = queries.lock().unwrap();
            for query in queries.iter() {
                assert!(query.contains(r#"state: { type: { in: ["unstarted"] } }"#));
                assert!(query.contains(r#"project: { name: { eq: "runtime" } }"#));
                assert!(
                    query
                        .contains(r#"labels: { some: { name: { in: ["Dogfood", "priority"] } } }"#)
                );
                assert!(query.contains(r#"title: { containsIgnoreCase: "sandbox" }"#));
                assert!(query.contains(r#"team: { key: { eqIgnoreCase: "THE" } }"#));
            }
            assert!(queries[1].contains(r#"after: "cursor-0""#));
            assert!(queries[2].contains(r#"after: "cursor-1""#));
        }
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn paged_listing_reports_repeated_cursor_and_unsupported_repo_filter() {
        use std::sync::Mutex;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let queries = Arc::new(Mutex::new(Vec::new()));
        let route_queries = Arc::clone(&queries);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |request: Request| {
                let route_queries = Arc::clone(&route_queries);
                async move {
                    let body = axum::body::to_bytes(request.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    route_queries
                        .lock()
                        .unwrap()
                        .push(request["query"].as_str().unwrap().to_string());
                    let payload = json!({"data":{"issues":{
                        "nodes":[list_item(1)],
                        "pageInfo":{"hasNextPage":true,"endCursor":"repeat"}
                    }}});
                    let mut response =
                        (StatusCode::OK, Body::from(payload.to_string())).into_response();
                    response.headers_mut().insert(
                        reqwest::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    response
                }
            }));
            axum::serve(listener, app).await.unwrap();
        });
        let backend = LinearBackend::new_for_test(
            "linear-secret".into(),
            None,
            Arc::new(TrackerHttpBudget::with_permits(1)),
            &format!("http://{address}"),
        );
        let filter = IssueFilter::default();
        let first = backend.list_issues_page(&filter, None).await.unwrap();
        assert_eq!(first.next_cursor.as_deref(), Some("repeat"));
        let repeated = backend
            .list_issues_page(&filter, first.next_cursor.as_deref())
            .await;
        assert!(matches!(
            repeated,
            Err(IssueError::PartialList { issues, reason })
                if issues.len() == 1 && reason == super::LIST_REASONS.repeated_cursor
        ));
        let unsupported = IssueFilter {
            repo: Some("example/repo".into()),
            ..Default::default()
        };
        assert!(matches!(
            backend.list_issues_page(&unsupported, None).await,
            Err(IssueError::Unsupported("Linear repository issue filter"))
        ));
        assert_eq!(queries.lock().unwrap().len(), 2);
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn legacy_listing_keeps_linear_rows_when_repo_filter_is_present() {
        let response = json!({"data":{"issues":{"nodes":[list_item(1)],"pageInfo":{"hasNextPage":false,"endCursor":null}}}});
        let (result, queries) = run_list_with_filter(
            IssueFilter {
                repo: Some("example/repo".into()),
                ..Default::default()
            },
            vec![response],
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        assert_eq!(result.unwrap().len(), 1);
        assert_eq!(queries.len(), 1);
    }

    #[tokio::test]
    async fn paged_listing_returns_clamped_page_with_usable_cursor() {
        let response = json!({"data":{"issues":{"nodes":[list_item(1)],"pageInfo":{"hasNextPage":true,"endCursor":"next-page"}}}});
        let (result, queries) = run_list_page(
            IssueFilter {
                limit: 1000,
                ..Default::default()
            },
            None,
            vec![response],
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        let page = result.unwrap();
        assert_eq!(page.issues.len(), 1);
        assert_eq!(page.next_cursor.as_deref(), Some("next-page"));
        assert!(queries[0].contains("first: 100"));
    }

    #[tokio::test]
    async fn paged_listing_follows_attachment_cursors() {
        let mut issue = list_item(1);
        issue["attachments"] = json!({
            "nodes": [{"url": "https://github.com/acme/repo/pull/1"}],
            "pageInfo": {"hasNextPage": true, "endCursor": "attachment-1"}
        });
        let responses = vec![
            json!({"data":{"issues":{"nodes":[issue],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}),
            json!({"data":{"issue":{"attachments":{
                "nodes":[{"url":"https://github.com/acme/repo/pull/2"}],
                "pageInfo":{"hasNextPage":false,"endCursor":null}
            }}}}),
        ];
        let (result, queries) = run_list_page(
            IssueFilter::default(),
            None,
            responses,
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        let page = result.unwrap();
        assert_eq!(
            page.issues[0].integration_urls,
            [
                "https://github.com/acme/repo/pull/1",
                "https://github.com/acme/repo/pull/2"
            ]
        );
        assert_eq!(queries.len(), 2);
        assert!(
            queries[1].contains(r#"after: "attachment-1""#),
            "{}",
            queries[1]
        );
    }

    #[tokio::test]
    async fn paged_listing_attachment_page_without_metadata_is_never_a_complete_row() {
        let mut broken = list_item(2);
        broken["attachments"] = json!({"nodes": []});
        let alone = json!({"data":{"issues":{"nodes":[broken.clone()],"pageInfo":{"hasNextPage":false,"endCursor":null}}}});
        let (result, _) = run_list_page(
            IssueFilter::default(),
            None,
            vec![alone],
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        assert!(matches!(result, Err(IssueError::Parse(_))));

        let after_good_row = json!({"data":{"issues":{"nodes":[list_item(1),broken],"pageInfo":{"hasNextPage":false,"endCursor":null}}}});
        let (result, queries) = run_list_page(
            IssueFilter::default(),
            None,
            vec![after_good_row],
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        assert!(matches!(
            result,
            Err(IssueError::PartialList { issues, reason })
                if issues.len() == 1
                    && issues[0].number == "ABC-1"
                    && reason == "Linear attachment pagination incomplete"
        ));
        assert_eq!(queries.len(), 1);
    }

    #[tokio::test]
    async fn paged_listing_attachment_deadline_after_completed_row_keeps_partial() {
        let mut second = list_item(2);
        second["attachments"] = json!({
            "nodes": [],
            "pageInfo": {"hasNextPage": true, "endCursor": "attachment-1"}
        });
        let budget = Arc::new(TrackerHttpBudget::with_permits(1));
        budget.expire_after_responses_for_test(1);
        let response = json!({"data":{"issues":{"nodes":[list_item(1),second.clone()],"pageInfo":{"hasNextPage":false,"endCursor":null}}}});
        let (result, queries) = run_list_page(
            IssueFilter::default(),
            None,
            vec![response],
            budget,
        )
        .await;
        assert!(matches!(
            result,
            Err(IssueError::PartialList { issues, reason })
                if issues.len() == 1
                    && issues[0].number == "ABC-1"
                    && reason == LIST_REASONS.deadline
        ));
        assert_eq!(queries.len(), 1);

        let budget = Arc::new(TrackerHttpBudget::with_permits(1));
        budget.expire_after_responses_for_test(1);
        let (result, queries) = run_list_page(
            IssueFilter::default(),
            None,
            vec![json!({"data":{"issues":{"nodes":[second],"pageInfo":{"hasNextPage":false,"endCursor":null}}}})],
            budget,
        )
        .await;
        assert!(matches!(result, Err(IssueError::Timeout(_))));
        assert_eq!(queries.len(), 1);
    }

    #[tokio::test]
    async fn paged_listing_attachment_graphql_error_after_completed_row_keeps_partial() {
        let mut second = list_item(2);
        second["attachments"] = json!({
            "nodes": [],
            "pageInfo": {"hasNextPage": true, "endCursor": "attachment-1"}
        });
        let first = json!({"data":{"issues":{"nodes":[list_item(1),second.clone()],"pageInfo":{"hasNextPage":false,"endCursor":null}}}});
        let gql_error = json!({"errors":[{"message":"boom"}]});
        let (result, queries) = run_list_page(
            IssueFilter::default(),
            None,
            vec![first, gql_error.clone()],
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        assert!(matches!(
            result,
            Err(IssueError::PartialList { issues, reason })
                if issues.len() == 1
                    && issues[0].number == "ABC-1"
                    && reason == "Linear attachment follow-up failed"
        ));
        assert_eq!(queries.len(), 2);

        let (result, queries) = run_list_page(
            IssueFilter::default(),
            None,
            vec![
                json!({"data":{"issues":{"nodes":[second],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}),
                gql_error,
            ],
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        assert!(matches!(result, Err(IssueError::Api(_))));
        assert_eq!(queries.len(), 2);
    }

    #[tokio::test]
    async fn paged_listing_attachment_oversized_cursor_reports_request_limit() {
        let mut second = list_item(2);
        second["attachments"] = json!({
            "nodes": [],
            "pageInfo": {
                "hasNextPage": true,
                "endCursor": "x".repeat(crate::issue::http::MAX_REQUEST_BYTES)
            }
        });
        let response = json!({"data":{"issues":{"nodes":[list_item(1),second],"pageInfo":{"hasNextPage":false,"endCursor":null}}}});
        let (result, queries) = run_list_page(
            IssueFilter::default(),
            None,
            vec![response],
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        assert!(matches!(
            result,
            Err(IssueError::PartialList { issues, reason })
                if issues.len() == 1
                    && issues[0].number == "ABC-1"
                    && reason == "Linear attachment request exceeds tracker input limit"
        ));
        assert_eq!(queries.len(), 1);
    }

    #[tokio::test]
    async fn oversized_list_filter_text_is_refused_before_any_request() {
        let oversized = "x".repeat(MAX_DYNAMIC_INPUT_BYTES + 1);
        let filters = [
            IssueFilter {
                query: Some(oversized.clone()),
                ..Default::default()
            },
            IssueFilter {
                project_id: Some(oversized.clone()),
                ..Default::default()
            },
            IssueFilter {
                labels: vec!["Dogfood".into(), oversized],
                ..Default::default()
            },
        ];
        let response = json!({"data":{"issues":{"nodes":[list_item(1)],"pageInfo":{"hasNextPage":false,"endCursor":null}}}});
        for filter in filters {
            let (result, queries) = run_list_page(
                filter.clone(),
                None,
                vec![response.clone()],
                Arc::new(TrackerHttpBudget::with_permits(1)),
            )
            .await;
            assert!(matches!(result, Err(IssueError::BodyLimit(_))));
            assert!(queries.is_empty(), "{queries:?}");

            let (result, queries) = run_list_with_filter(
                filter,
                vec![response.clone()],
                Arc::new(TrackerHttpBudget::with_permits(1)),
            )
            .await;
            assert!(matches!(result, Err(IssueError::BodyLimit(_))));
            assert!(queries.is_empty(), "{queries:?}");
        }
    }

    #[tokio::test]
    async fn paged_listing_rejects_missing_and_oversized_provider_cursors_as_partial() {
        let missing = json!({"data":{"issues":{"nodes":[list_item(1)],"pageInfo":{"hasNextPage":true,"endCursor":null}}}});
        let (missing_result, _) = run_list_page(
            IssueFilter::default(),
            None,
            vec![missing],
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        assert!(matches!(
            missing_result,
            Err(IssueError::PartialList { issues, reason })
                if issues.len() == 1 && reason == LIST_REASONS.no_cursor
        ));

        let oversized_cursor = "x".repeat(MAX_DYNAMIC_INPUT_BYTES + 1);
        let oversized = json!({"data":{"issues":{"nodes":[list_item(2)],"pageInfo":{"hasNextPage":true,"endCursor":oversized_cursor}}}});
        let (oversized_result, _) = run_list_page(
            IssueFilter::default(),
            None,
            vec![oversized],
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        assert!(matches!(
            oversized_result,
            Err(IssueError::PartialList { issues, reason })
                if issues.len() == 1 && reason == "Linear continuation exceeds tracker input limit"
        ));
    }

    #[tokio::test]
    async fn paged_listing_response_cap_retains_only_completed_rows() {
        let mut second = list_item(2);
        second["inverseRelations"]["pageInfo"] =
            json!({"hasNextPage":true,"endCursor":"blocker-next"});
        let response = json!({"data":{"issues":{"nodes":[list_item(1),second],"pageInfo":{"hasNextPage":false,"endCursor":null}}}});
        let byte_cap = response.to_string().len() + 1;
        let budget = Arc::new(TrackerHttpBudget::with_permits(1));
        budget.response_byte_cap_for_test(byte_cap);
        let (result, queries) = run_list_page(
            IssueFilter::default(),
            None,
            vec![response, json!({"data":{"issue":{"inverseRelations":{"nodes":[],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}})],
            budget,
        )
        .await;
        assert!(matches!(
            result,
            Err(IssueError::PartialList { issues, reason })
                if issues.len() == 1 && issues[0].number == "ABC-1" && reason == LIST_REASONS.byte_cap
        ));
        assert_eq!(queries.len(), 2);
    }

    #[tokio::test]
    async fn paged_listing_blocker_page_cap_retains_completed_rows() {
        let mut second = list_item(2);
        second["inverseRelations"]["pageInfo"] =
            json!({"hasNextPage":true,"endCursor":"blocker-0"});
        let first_response = json!({"data":{"issues":{"nodes":[list_item(1),second],"pageInfo":{"hasNextPage":false,"endCursor":null}}}});
        let mut responses = vec![first_response];
        for page in 1..MAX_LIST_PAGES {
            responses.push(json!({"data":{"issue":{"inverseRelations":{
                "nodes":[],
                "pageInfo":{"hasNextPage":true,"endCursor":format!("blocker-{page}")}
            }}}}));
        }
        let (result, queries) = run_list_page(
            IssueFilter::default(),
            None,
            responses,
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        assert!(matches!(
            result,
            Err(IssueError::PartialList { issues, reason })
                if issues.len() == 1
                    && issues[0].number == "ABC-1"
                    && reason == "Linear blocker pagination incomplete"
        ));
        assert_eq!(queries.len(), MAX_LIST_PAGES);
    }

    #[tokio::test]
    async fn paged_listing_cap_before_first_usable_row_remains_typed_body_limit() {
        let mut first = list_item(1);
        first["inverseRelations"]["pageInfo"] =
            json!({"hasNextPage":true,"endCursor":"blocker-next"});
        let response = json!({"data":{"issues":{"nodes":[first],"pageInfo":{"hasNextPage":false,"endCursor":null}}}});
        let byte_cap = response.to_string().len() + 1;
        let budget = Arc::new(TrackerHttpBudget::with_permits(1));
        budget.response_byte_cap_for_test(byte_cap);
        let (result, queries) = run_list_page(
            IssueFilter::default(),
            None,
            vec![response, json!({"data":{"issue":{"inverseRelations":{"nodes":[],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}})],
            budget,
        )
        .await;
        assert!(matches!(result, Err(IssueError::BodyLimit(_))));
        assert_eq!(queries.len(), 2);
    }

    #[tokio::test]
    async fn list_issues_maps_linear_blockers() {
        let mut item = list_item(1);
        item["inverseRelations"] = json!({"nodes": [
            {"type": "blocks", "issue": {"identifier": "THE-2874"}},
            {"type": "related", "issue": {"identifier": "THE-3000"}}
        ], "pageInfo": {"hasNextPage": false, "endCursor": null}});
        let (result, queries) = run_list(
            1,
            vec![json!({"data": {"issues": {
                "nodes": [item],
                "pageInfo": {"hasNextPage": false, "endCursor": null}
            }}})],
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        let issues = result.unwrap();
        assert_eq!(issues[0].blocked_by, ["linear:THE-2874"]);
        assert!(queries[0].contains("inverseRelations(first: 10)"));
        assert!(queries[0].contains("issue { identifier }"));
    }

    #[tokio::test]
    async fn list_issues_reads_blocker_on_second_relation_page() {
        let mut item = list_item(1);
        item["inverseRelations"] = json!({
            "nodes": [{"type": "related", "issue": {"identifier": "THE-3000"}}],
            "pageInfo": {"hasNextPage": true, "endCursor": "r-1"}
        });
        let (result, queries) = run_list(
            1,
            vec![
                json!({"data": {"issues": {
                    "nodes": [item],
                    "pageInfo": {"hasNextPage": false, "endCursor": null}
                }}}),
                json!({"data": {"issue": {"inverseRelations": {
                    "nodes": [{"type": "blocks", "issue": {"identifier": "THE-2874"}}],
                    "pageInfo": {"hasNextPage": false, "endCursor": null}
                }}}}),
            ],
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        let issues = result.unwrap();
        assert_eq!(issues[0].blocked_by, ["linear:THE-2874"]);
        assert_eq!(queries.len(), 2);
        assert!(queries[1].contains(r#"inverseRelations(first: 250, after: "r-1")"#));
    }

    /// An empty, complete blocker page: the read-back after a verified update.
    fn empty_relations_page() -> serde_json::Value {
        json!({"data": {"issue": {"inverseRelations": {
            "nodes": [],
            "pageInfo": {"hasNextPage": false, "endCursor": null}
        }}}})
    }

    async fn update_with_echoed_issue(issue: serde_json::Value) -> Result<Issue, IssueError> {
        let echo = json!({"data": {"issueUpdate": {"issue": issue}}});
        update_with_responses(vec![echo, empty_relations_page()])
            .await
            .0
    }

    /// Runs a title + priority update against `responses`, served in order
    /// (the last repeats), and returns the result with every query sent.
    async fn update_with_responses(
        responses: Vec<serde_json::Value>,
    ) -> (Result<Issue, IssueError>, Vec<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let queries = Arc::new(std::sync::Mutex::new(Vec::new()));
        let route_queries = Arc::clone(&queries);
        let responses = Arc::new(responses);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |request: Request| {
                let route_queries = Arc::clone(&route_queries);
                let responses = Arc::clone(&responses);
                async move {
                    let body = axum::body::to_bytes(request.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let mut queries = route_queries.lock().unwrap();
                    let index = queries.len();
                    queries.push(request["query"].as_str().unwrap().to_string());
                    drop(queries);
                    let response = responses
                        .get(index)
                        .or_else(|| responses.last())
                        .expect("at least one Linear fixture response");
                    let mut result =
                        (StatusCode::OK, Body::from(response.to_string())).into_response();
                    result.headers_mut().insert(
                        reqwest::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    result
                }
            }));
            axum::serve(listener, app).await.unwrap();
        });
        let backend = LinearBackend::new_for_test(
            "linear-secret".into(),
            Some("team-1".into()),
            Arc::new(TrackerHttpBudget::with_permits(1)),
            &format!("http://{address}"),
        );
        let result = backend
            .update_issue(
                "linear:ABC-1",
                &IssuePatch {
                    title: Some("Renamed".into()),
                    priority: Some(IssuePriority::Urgent),
                    ..Default::default()
                },
            )
            .await;
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        let queries = queries.lock().unwrap().clone();
        (result, queries)
    }

    fn applied_echo() -> serde_json::Value {
        let mut issue = list_item(1);
        issue["title"] = json!("Renamed");
        issue["priority"] = json!(1);
        json!({"data": {"issueUpdate": {"issue": issue}}})
    }

    #[tokio::test]
    async fn update_result_reports_the_issues_blockers() {
        // HUNT-svc-28: the issueUpdate echo selects no inverseRelations, so a
        // blocked issue came back with `blocked_by: []`.
        let (result, queries) = update_with_responses(vec![
            applied_echo(),
            json!({"data": {"issue": {"inverseRelations": {
                "nodes": [{"type": "blocks", "issue": {"identifier": "ABC-9"}}],
                "pageInfo": {"hasNextPage": true, "endCursor": "r-1"}
            }}}}),
            json!({"data": {"issue": {"inverseRelations": {
                "nodes": [{"type": "blocks", "issue": {"identifier": "ABC-10"}}],
                "pageInfo": {"hasNextPage": false, "endCursor": null}
            }}}}),
        ])
        .await;
        let issue = result.unwrap();
        assert_eq!(issue.blocked_by, ["linear:ABC-9", "linear:ABC-10"]);
        assert_eq!(queries.len(), 3);
        assert!(queries[0].contains("issueUpdate"));
        assert!(queries[1].contains("inverseRelations(first: 250)"));
        assert!(queries[2].contains(r#"inverseRelations(first: 250, after: "r-1")"#));
    }

    #[tokio::test]
    async fn update_blocker_readback_failure_reports_the_write_as_applied() {
        let (result, _) = update_with_responses(vec![
            applied_echo(),
            json!({"data": {"issue": {"inverseRelations": {"nodes": []}}}}),
        ])
        .await;
        assert!(matches!(
            result,
            Err(IssueError::PartialUpdate {
                applied,
                unapplied,
                unverified,
                source,
            }) if applied == ["title", "priority"]
                && unapplied.is_empty()
                && unverified.is_empty()
                && matches!(*source, IssueError::Parse(ref message)
                    if message == "Linear blocker pagination incomplete: missing metadata")
        ));
    }

    #[tokio::test]
    async fn update_reports_fields_linear_did_not_apply() {
        let result = update_with_echoed_issue(list_item(1)).await;
        assert!(matches!(
            result,
            Err(IssueError::PartialUpdate {
                applied,
                unapplied,
                unverified,
                source,
            }) if applied.is_empty()
                && unapplied.is_empty()
                && unverified == ["title", "priority"]
                && matches!(*source, IssueError::Api(ref message)
                    if message == "Linear did not apply the requested fields")
        ));
    }

    #[tokio::test]
    async fn update_accepts_matching_linear_postconditions() {
        let mut issue = list_item(1);
        issue["title"] = json!("Renamed");
        issue["priority"] = json!(1);
        let result = update_with_echoed_issue(issue).await.unwrap();
        assert_eq!(result.title, "Renamed");
        assert_eq!(result.priority, IssuePriority::Urgent);
    }

    #[tokio::test]
    async fn list_follows_cursors_without_fetching_past_exact_limit() {
        use std::sync::Mutex;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let queries = Arc::new(Mutex::new(Vec::new()));
        let route_queries = Arc::clone(&queries);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let route_calls = Arc::clone(&calls);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |request: Request| {
                let route_queries = Arc::clone(&route_queries);
                let route_calls = Arc::clone(&route_calls);
                async move {
                    let body = axum::body::to_bytes(request.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    route_queries
                        .lock()
                        .unwrap()
                        .push(request["query"].as_str().unwrap().to_string());
                    let call = route_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let (nodes, end_cursor, has_next) = if call == 0 {
                        (vec![list_item(1), list_item(2)], "cursor-1", true)
                    } else {
                        (vec![list_item(3)], "cursor-2", false)
                    };
                    let payload = json!({"data": {"issues": {
                        "nodes": nodes,
                        "pageInfo": {"hasNextPage": has_next, "endCursor": end_cursor}
                    }}});
                    let mut response =
                        (StatusCode::OK, Body::from(payload.to_string())).into_response();
                    response.headers_mut().insert(
                        reqwest::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    response
                }
            }));
            axum::serve(listener, app).await.unwrap();
        });
        let backend = LinearBackend::new_for_test(
            "linear-secret".into(),
            None,
            Arc::new(TrackerHttpBudget::with_permits(1)),
            &format!("http://{address}"),
        );
        let issues = backend
            .list_issues(&IssueFilter {
                limit: 3,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(issues.len(), 3);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        {
            let queries = queries.lock().unwrap();
            assert!(queries[0].contains("first: 3"), "{}", queries[0]);
            assert!(queries[0].contains("pageInfo { hasNextPage endCursor }"));
            assert!(queries[1].contains("after: \"cursor-1\""), "{}", queries[1]);
        }
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn search_follows_cursors_without_fetching_past_exact_limit() {
        let responses = vec![
            json!({"data":{"issues":{"nodes":[list_item(1),list_item(2)],"pageInfo":{"hasNextPage":true,"endCursor":"cursor-1"}}}}),
            json!({"data":{"issues":{"nodes":[list_item(3),list_item(4)],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}),
        ];
        let (result, queries) =
            run_search(3, responses, Arc::new(TrackerHttpBudget::with_permits(1))).await;
        assert_eq!(result.unwrap().len(), 3);
        assert_eq!(queries.len(), 2);
        assert!(queries[0].contains("first: 3"), "{}", queries[0]);
        assert!(queries[0].contains("pageInfo { hasNextPage endCursor }"));
        assert!(queries[1].contains("after: \"cursor-1\""), "{}", queries[1]);
        assert!(queries[1].contains("first: 1"), "{}", queries[1]);
    }

    /// The team pin is a ceiling for search as well as list: every page of a
    /// pinned account's search carries the team filter, by id for a UUID pin
    /// and by key otherwise, and an unpinned account stays workspace-wide.
    #[tokio::test]
    async fn search_stays_within_the_configured_team_pin_on_every_page() {
        let pages = || {
            vec![
                json!({"data":{"issues":{"nodes":[list_item(1)],"pageInfo":{"hasNextPage":true,"endCursor":"cursor-1"}}}}),
                json!({"data":{"issues":{"nodes":[list_item(2)],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}),
            ]
        };
        let uuid = "0a1b2c3d-0000-4000-8000-000000000001";
        let (result, queries) = run_search_with_team(
            Some(uuid),
            0,
            pages(),
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        assert_eq!(result.unwrap().len(), 2);
        assert_eq!(queries.len(), 2);
        let pinned = format!(r#"team: {{ id: {{ eq: "{uuid}" }} }}"#);
        for query in &queries {
            assert!(query.contains(&pinned), "{query}");
            assert!(
                query.contains(r#"title: { containsIgnoreCase: "needle" }"#),
                "{query}"
            );
        }

        let (_, queries) = run_search_with_team(
            Some("THE"),
            0,
            pages(),
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        assert!(
            queries[0].contains(r#"team: { key: { eqIgnoreCase: "THE" } }"#),
            "{}",
            queries[0]
        );

        let (_, queries) =
            run_search(0, pages(), Arc::new(TrackerHttpBudget::with_permits(1))).await;
        assert!(!queries[0].contains("team:"), "{}", queries[0]);
    }

    #[test]
    fn search_query_escapes_the_team_pin() {
        let query = build_search_page_query("needle", Some("T\"} }) { x"), None, 5);
        assert!(
            query.contains(r#"team: { key: { eqIgnoreCase: "T\"} }) { x" } }"#),
            "{query}"
        );
    }

    #[tokio::test]
    async fn search_page_cap_returns_typed_partial_result() {
        let responses = (0..MAX_LIST_PAGES)
            .map(|page| {
                json!({"data":{"issues":{"nodes":[],"pageInfo":{"hasNextPage":true,"endCursor":format!("cursor-{page}")}}}})
            })
            .collect();
        let (result, queries) =
            run_search(0, responses, Arc::new(TrackerHttpBudget::with_permits(1))).await;
        match result {
            Err(IssueError::PartialList { issues, reason }) => {
                assert!(issues.is_empty());
                assert_eq!(reason, "Linear search page cap reached");
            }
            other => panic!("expected capped partial search, got {other:?}"),
        }
        assert_eq!(queries.len(), MAX_LIST_PAGES);
    }

    #[tokio::test]
    async fn search_deadline_after_first_page_returns_partial_rows() {
        let budget = Arc::new(TrackerHttpBudget::with_permits(1));
        budget.expire_after_responses_for_test(1);
        let responses = vec![
            json!({"data":{"issues":{"nodes":[list_item(1)],"pageInfo":{"hasNextPage":true,"endCursor":"cursor-1"}}}}),
        ];
        let (result, queries) = run_search(0, responses, budget).await;
        match result {
            Err(IssueError::PartialList { issues, reason }) => {
                assert_eq!(issues.len(), 1);
                assert_eq!(reason, "Linear search deadline reached");
            }
            other => panic!("expected deadline partial search, got {other:?}"),
        }
        assert_eq!(queries.len(), 1);
    }

    #[tokio::test]
    async fn search_response_byte_cap_after_first_page_returns_partial_rows() {
        let responses = vec![
            json!({"data":{"issues":{"nodes":[list_item(1)],"pageInfo":{"hasNextPage":true,"endCursor":"cursor-1"}}}}),
            json!({"data":{"issues":{"nodes":[list_item(2)],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}),
        ];
        let first_page_bytes = responses[0].to_string().len();
        let budget = Arc::new(TrackerHttpBudget::with_permits(1));
        budget.response_byte_cap_for_test(first_page_bytes + 1);
        let (result, queries) = run_search(0, responses, budget).await;
        match result {
            Err(IssueError::PartialList { issues, reason }) => {
                assert_eq!(issues.len(), 1);
                assert_eq!(reason, "Linear search response byte cap reached");
            }
            other => panic!("expected byte-capped partial search, got {other:?}"),
        }
        assert_eq!(queries.len(), 2);
    }

    #[tokio::test]
    async fn search_response_byte_cap_on_the_first_page_is_a_typed_error_not_a_partial() {
        let budget = Arc::new(TrackerHttpBudget::with_permits(1));
        budget.response_byte_cap_for_test(1);
        let response = json!({"data":{"issues":{"nodes":[list_item(1)],"pageInfo":{"hasNextPage":false,"endCursor":null}}}});
        let (result, queries) = run_search(0, vec![response], budget).await;
        assert!(matches!(result, Err(IssueError::BodyLimit(_))));
        assert_eq!(queries.len(), 1);
    }

    #[tokio::test]
    async fn search_limit_zero_requests_a_bounded_page() {
        let response = json!({"data":{"issues":{"nodes":[list_item(1)],"pageInfo":{"hasNextPage":false,"endCursor":null}}}});
        let (result, queries) = run_search(
            0,
            vec![response],
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        assert_eq!(result.unwrap().len(), 1);
        assert_eq!(queries.len(), 1);
        assert!(queries[0].contains("first: 100"), "{}", queries[0]);
    }

    #[tokio::test]
    async fn search_dedupes_an_issue_repeated_on_a_later_page() {
        let responses = vec![
            json!({"data":{"issues":{"nodes":[list_item(1),list_item(2)],"pageInfo":{"hasNextPage":true,"endCursor":"cursor-1"}}}}),
            json!({"data":{"issues":{"nodes":[list_item(2),list_item(3)],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}),
        ];
        let (result, _) =
            run_search(0, responses, Arc::new(TrackerHttpBudget::with_permits(1))).await;
        let numbers = result
            .unwrap()
            .into_iter()
            .map(|issue| issue.number)
            .collect::<Vec<_>>();
        assert_eq!(numbers, ["ABC-1", "ABC-2", "ABC-3"]);
    }

    #[tokio::test]
    async fn search_dedupes_before_counting_the_limit() {
        let responses = vec![
            json!({"data":{"issues":{"nodes":[list_item(1),list_item(2)],"pageInfo":{"hasNextPage":true,"endCursor":"cursor-1"}}}}),
            json!({"data":{"issues":{"nodes":[list_item(2),list_item(3)],"pageInfo":{"hasNextPage":true,"endCursor":"cursor-2"}}}}),
            json!({"data":{"issues":{"nodes":[list_item(4)],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}),
        ];
        let (result, queries) =
            run_search(3, responses, Arc::new(TrackerHttpBudget::with_permits(1))).await;
        let numbers = result
            .unwrap()
            .into_iter()
            .map(|issue| issue.number)
            .collect::<Vec<_>>();
        assert_eq!(numbers, ["ABC-1", "ABC-2", "ABC-3"]);
        assert_eq!(queries.len(), 2);
        assert!(queries[1].contains("first: 1,"), "{}", queries[1]);
    }

    #[tokio::test]
    async fn list_dedupes_before_counting_the_limit() {
        let responses = vec![
            json!({"data":{"issues":{"nodes":[list_item(1),list_item(2)],"pageInfo":{"hasNextPage":true,"endCursor":"cursor-1"}}}}),
            json!({"data":{"issues":{"nodes":[list_item(2),list_item(3)],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}),
            json!({"data":{"issues":{"nodes":[list_item(4)],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}),
        ];
        let (result, queries) =
            run_list(3, responses, Arc::new(TrackerHttpBudget::with_permits(1))).await;
        let numbers = result
            .unwrap()
            .into_iter()
            .map(|issue| issue.number)
            .collect::<Vec<_>>();
        assert_eq!(numbers, ["ABC-1", "ABC-2", "ABC-3"]);
        assert_eq!(queries.len(), 2);
        assert!(queries[1].contains("first: 1,"), "{}", queries[1]);
    }

    #[tokio::test]
    async fn list_reports_partial_when_caller_limit_hides_another_page() {
        let response = json!({"data":{"issues":{"nodes":[list_item(1),list_item(2)],"pageInfo":{"hasNextPage":true,"endCursor":"cursor-1"}}}});
        let (result, queries) = run_list(
            2,
            vec![response],
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        match result {
            Err(IssueError::PartialList { issues, reason }) => {
                assert_eq!(issues.len(), 2);
                assert_eq!(reason, super::LIST_LIMIT_REASON);
            }
            other => panic!("expected a partial listing at the caller limit, got {other:?}"),
        }
        assert_eq!(queries.len(), 1);
    }

    #[tokio::test]
    async fn list_at_limit_is_complete_when_provider_has_no_more_pages() {
        let response = json!({"data":{"issues":{"nodes":[list_item(1),list_item(2)],"pageInfo":{"hasNextPage":false,"endCursor":null}}}});
        let (result, _) = run_list(
            2,
            vec![response],
            Arc::new(TrackerHttpBudget::with_permits(1)),
        )
        .await;
        assert_eq!(result.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn search_deduping_keeps_distinct_pages_in_order() {
        let responses = vec![
            json!({"data":{"issues":{"nodes":[list_item(1),list_item(2)],"pageInfo":{"hasNextPage":true,"endCursor":"cursor-1"}}}}),
            json!({"data":{"issues":{"nodes":[list_item(3),list_item(4)],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}),
        ];
        let (result, _) =
            run_search(0, responses, Arc::new(TrackerHttpBudget::with_permits(1))).await;
        let numbers = result
            .unwrap()
            .into_iter()
            .map(|issue| issue.number)
            .collect::<Vec<_>>();
        assert_eq!(numbers, ["ABC-1", "ABC-2", "ABC-3", "ABC-4"]);
    }

    #[tokio::test]
    async fn get_issue_follows_comment_cursors_in_order() {
        use std::sync::Mutex;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let queries = Arc::new(Mutex::new(Vec::new()));
        let route_queries = Arc::clone(&queries);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let route_calls = Arc::clone(&calls);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |request: Request| {
                let route_queries = Arc::clone(&route_queries);
                let route_calls = Arc::clone(&route_calls);
                async move {
                    let body = axum::body::to_bytes(request.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    route_queries
                        .lock()
                        .unwrap()
                        .push(request["query"].as_str().unwrap().to_string());
                    let call = route_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let payload = if call == 0 {
                        let mut issue = list_item(1);
                        issue["comments"] = json!({
                            "nodes": [
                                {"id": "comment-1", "body": "first", "user": {"name": "Ada"}, "createdAt": "2026-09-01T00:00:00Z"},
                                {"id": "comment-2", "body": "second", "user": {"name": "Lin"}, "createdAt": "2026-09-02T00:00:00Z"}
                            ],
                            "pageInfo": {"hasNextPage": true, "endCursor": "c-1"}
                        });
                        json!({"data": {"issue": issue}})
                    } else {
                        json!({"data": {"issue": {"comments": {
                            "nodes": [
                                {"id": "comment-2", "body": "second duplicate", "user": {"name": "Lin"}, "createdAt": "2026-09-02T00:00:00Z"},
                                {"id": "comment-3", "body": "third", "user": {"name": "Grace"}, "createdAt": "2026-09-03T00:00:00Z"}
                            ],
                            "pageInfo": {"hasNextPage": false, "endCursor": null}
                        }}}})
                    };
                    let mut response =
                        (StatusCode::OK, Body::from(payload.to_string())).into_response();
                    response.headers_mut().insert(
                        reqwest::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    response
                }
            }));
            axum::serve(listener, app).await.unwrap();
        });
        let backend = LinearBackend::new_for_test(
            "linear-secret".into(),
            None,
            Arc::new(TrackerHttpBudget::with_permits(1)),
            &format!("http://{address}"),
        );

        let detail = backend.get_issue("linear:ABC-1").await.unwrap();
        assert_eq!(
            detail
                .comments
                .iter()
                .map(|comment| comment.body.as_str())
                .collect::<Vec<_>>(),
            ["first", "second", "third"]
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        {
            let queries = queries.lock().unwrap();
            assert!(
                queries[0].contains("comments(first: 250)"),
                "{}",
                queries[0]
            );
            assert!(queries[1].contains("after: \"c-1\""), "{}", queries[1]);
        }
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn get_issue_rejects_repeated_comment_cursor() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let route_calls = Arc::clone(&calls);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |request: Request| {
                let route_calls = Arc::clone(&route_calls);
                async move {
                    let body = axum::body::to_bytes(request.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let call = route_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let page = json!({
                        "nodes": [],
                        "pageInfo": {"hasNextPage": true, "endCursor": "same-cursor"}
                    });
                    let payload = if call == 0 {
                        let mut issue = list_item(1);
                        issue["comments"] = page;
                        json!({"data": {"issue": issue}})
                    } else {
                        json!({"data": {"issue": {"comments": page}}})
                    };
                    assert!(request["query"].as_str().unwrap().contains("comments"));
                    let mut response =
                        (StatusCode::OK, Body::from(payload.to_string())).into_response();
                    response.headers_mut().insert(
                        reqwest::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    response
                }
            }));
            axum::serve(listener, app).await.unwrap();
        });
        let backend = LinearBackend::new_for_test(
            "linear-secret".into(),
            None,
            Arc::new(TrackerHttpBudget::with_permits(1)),
            &format!("http://{address}"),
        );

        let result = backend.get_issue("linear:ABC-1").await;
        assert!(matches!(
            result,
            Err(IssueError::Parse(message))
                if message == "Linear comment pagination incomplete: repeated cursor"
        ));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn list_page_cap_returns_typed_partial_result() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let route_calls = Arc::clone(&calls);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |_: Request| {
                let route_calls = Arc::clone(&route_calls);
                async move {
                    let call = route_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let payload = json!({"data": {"issues": {
                        "nodes": [],
                        "pageInfo": {"hasNextPage": true, "endCursor": format!("cursor-{call}")}
                    }}});
                    let mut response =
                        (StatusCode::OK, Body::from(payload.to_string())).into_response();
                    response.headers_mut().insert(
                        reqwest::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    response
                }
            }));
            axum::serve(listener, app).await.unwrap();
        });
        let backend = LinearBackend::new_for_test(
            "linear-secret".into(),
            None,
            Arc::new(TrackerHttpBudget::with_permits(1)),
            &format!("http://{address}"),
        );
        let result = backend.list_issues(&IssueFilter::default()).await;
        assert!(matches!(
            result,
            Err(IssueError::PartialList { issues, reason })
                if issues.is_empty() && reason.contains("page cap")
        ));
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            MAX_LIST_PAGES
        );
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn listing_deadline_after_first_page_returns_partial_rows() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let route_calls = Arc::clone(&calls);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |_: Request| {
                let route_calls = Arc::clone(&route_calls);
                async move {
                    route_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let payload = json!({"data": {"issues": {
                        "nodes": [list_item(1)],
                        "pageInfo": {"hasNextPage": true, "endCursor": "cursor-1"}
                    }}});
                    let mut response =
                        (StatusCode::OK, Body::from(payload.to_string())).into_response();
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
        let backend = LinearBackend::new_for_test(
            "linear-secret".into(),
            None,
            budget,
            &format!("http://{address}"),
        );
        let result = backend.list_issues(&IssueFilter::default()).await;
        assert!(matches!(
            result,
            Err(IssueError::PartialList { issues, reason })
                if issues.len() == 1 && reason == "Linear listing deadline reached"
        ));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn listing_deadline_on_a_blocker_page_keeps_earlier_pages_as_partial() {
        let mut second = list_item(2);
        second["inverseRelations"] = json!({
            "nodes": [],
            "pageInfo": {"hasNextPage": true, "endCursor": "r-1"}
        });
        let budget = Arc::new(TrackerHttpBudget::with_permits(1));
        // Page 1 and page 2 are read; the blocker page for ABC-2 times out.
        budget.expire_after_responses_for_test(2);
        let (result, queries) = run_list(
            0,
            vec![
                json!({"data": {"issues": {
                    "nodes": [list_item(1)],
                    "pageInfo": {"hasNextPage": true, "endCursor": "c-1"}
                }}}),
                json!({"data": {"issues": {
                    "nodes": [second],
                    "pageInfo": {"hasNextPage": false, "endCursor": null}
                }}}),
            ],
            budget,
        )
        .await;
        match result {
            Err(IssueError::PartialList { issues, reason }) => {
                assert_eq!(reason, "Linear listing deadline reached");
                let ids: Vec<_> = issues.iter().map(|issue| issue.id.as_str()).collect();
                assert_eq!(ids, ["linear:ABC-1"]);
            }
            other => panic!("expected a partial listing, got {other:?}"),
        }
        assert_eq!(queries.len(), 2);
    }

    #[tokio::test]
    async fn listing_deadline_on_later_issue_blockers_keeps_valid_rows_from_same_page() {
        let mut second = list_item(2);
        second["inverseRelations"] = json!({
            "nodes": [],
            "pageInfo": {"hasNextPage": true, "endCursor": "r-1"}
        });
        let budget = Arc::new(TrackerHttpBudget::with_permits(1));
        budget.expire_after_responses_for_test(1);
        let (result, queries) = run_list(
            0,
            vec![json!({"data": {"issues": {
                "nodes": [list_item(1), second],
                "pageInfo": {"hasNextPage": false, "endCursor": null}
            }}})],
            budget,
        )
        .await;
        match result {
            Err(IssueError::PartialList { issues, reason }) => {
                assert_eq!(reason, "Linear listing deadline reached");
                let ids: Vec<_> = issues.iter().map(|issue| issue.id.as_str()).collect();
                assert_eq!(ids, ["linear:ABC-1"]);
            }
            other => panic!("expected a partial listing, got {other:?}"),
        }
        assert_eq!(queries.len(), 1);
    }

    #[tokio::test]
    async fn listing_byte_cap_on_later_issue_blockers_keeps_valid_rows_from_same_page() {
        let mut second = list_item(2);
        second["inverseRelations"] = json!({
            "nodes": [],
            "pageInfo": {"hasNextPage": true, "endCursor": "r-1"}
        });
        let first_page = json!({"data": {"issues": {
            "nodes": [list_item(1), second],
            "pageInfo": {"hasNextPage": false, "endCursor": null}
        }}});
        let byte_cap = first_page.to_string().len() + 1;
        let budget = Arc::new(TrackerHttpBudget::with_permits(1));
        budget.response_byte_cap_for_test(byte_cap);
        let (result, queries) = run_list(
            0,
            vec![
                first_page,
                json!({"data": {"issue": {"inverseRelations": {
                    "nodes": [{"type": "blocks", "issue": {"identifier": "ABC-3"}}],
                    "pageInfo": {"hasNextPage": false, "endCursor": null}
                }}}}),
            ],
            budget,
        )
        .await;
        match result {
            Err(IssueError::PartialList { issues, reason }) => {
                assert_eq!(reason, "Linear listing response byte cap reached");
                let ids: Vec<_> = issues.iter().map(|issue| issue.id.as_str()).collect();
                assert_eq!(ids, ["linear:ABC-1"]);
            }
            other => panic!("expected a partial listing, got {other:?}"),
        }
        assert_eq!(queries.len(), 2);
    }

    #[test]
    fn team_key_lookup_filters_case_insensitively() {
        assert!(
            TEAM_KEY_QUERY.contains("key: { eqIgnoreCase: $key }"),
            "{TEAM_KEY_QUERY}"
        );
        assert!(!TEAM_KEY_QUERY.contains("eq: $key"), "{TEAM_KEY_QUERY}");
    }

    #[test]
    fn escape_graphql_str_escapes_every_c0_control() {
        let escaped = escape_graphql_str("a\u{0}b\u{8}c\u{1b}[0md\u{1f}e\u{7f}");
        assert_eq!(escaped, "a\\u0000b\\u0008c\\u001B[0md\\u001Fe\u{7f}");
        assert!(
            escaped.chars().all(|c| c == '\t' || (c as u32) >= 0x20),
            "{escaped:?}"
        );
        let query = build_search_query("bell\u{7}", 1);
        assert!(
            query.contains(r#"containsIgnoreCase: "bell\u0007""#),
            "{query}"
        );
    }

    #[tokio::test]
    async fn attachment_deadline_on_later_issue_page_keeps_completed_rows() {
        let budget = Arc::new(TrackerHttpBudget::with_permits(1));
        budget.expire_after_responses_for_test(2);
        let mut second_issue = list_item(2);
        second_issue["attachments"] = json!({
            "nodes": [{"url": "https://github.com/acme/repo/pull/2"}],
            "pageInfo": {"hasNextPage": true, "endCursor": "attachment-1"}
        });
        let responses = vec![
            json!({"data":{"issues":{"nodes":[list_item(1)],"pageInfo":{"hasNextPage":true,"endCursor":"cursor-1"}}}}),
            json!({"data":{"issues":{"nodes":[second_issue],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}),
        ];
        let (result, queries) = run_list(0, responses, budget).await;
        assert!(matches!(
            result,
            Err(IssueError::PartialList { issues, reason })
                if issues.len() == 1
                    && issues[0].number == "ABC-1"
                    && reason == "Linear listing deadline reached"
        ));
        assert_eq!(queries.len(), 2);
    }

    #[test]
    fn map_state_covers_all_types_and_fallback() {
        assert_eq!(map_state(state("triage").as_ref()), IssueStatus::Backlog);
        assert_eq!(map_state(state("backlog").as_ref()), IssueStatus::Backlog);
        assert_eq!(map_state(state("unstarted").as_ref()), IssueStatus::Todo);
        assert_eq!(
            map_state(state("started").as_ref()),
            IssueStatus::InProgress
        );
        assert_eq!(map_state(state("completed").as_ref()), IssueStatus::Done);
        // Linear spells it with one `l`; "cancelled" is not a Linear type.
        assert_eq!(
            map_state(state("canceled").as_ref()),
            IssueStatus::Cancelled
        );
        assert_eq!(map_state(state("weird").as_ref()), IssueStatus::Backlog);
        assert_eq!(map_state(None), IssueStatus::Backlog);
    }

    #[test]
    fn priority_maps_and_round_trips() {
        // int → domain
        assert_eq!(map_priority(1), IssuePriority::Urgent);
        assert_eq!(map_priority(2), IssuePriority::High);
        assert_eq!(map_priority(3), IssuePriority::Medium);
        assert_eq!(map_priority(4), IssuePriority::Low);
        assert_eq!(map_priority(0), IssuePriority::None);
        assert_eq!(map_priority(99), IssuePriority::None);
        // Every named priority survives a domain→int→domain round-trip.
        for p in [
            IssuePriority::Urgent,
            IssuePriority::High,
            IssuePriority::Medium,
            IssuePriority::Low,
            IssuePriority::None,
        ] {
            assert_eq!(map_priority(priority_to_int(p)), p, "round-trip {p:?}");
        }
    }

    #[test]
    fn parse_updated_at_valid_and_invalid() {
        assert_eq!(parse_updated_at("1970-01-01T00:00:03Z"), 3000);
        assert_eq!(parse_updated_at(""), 0);
        assert_eq!(parse_updated_at("garbage"), 0);
    }

    #[test]
    fn escape_graphql_str_neutralizes_quote_backslash_newline_tab() {
        // A bare quote must be escaped so it can't terminate the literal.
        assert_eq!(escape_graphql_str(r#"a "b" c"#), r#"a \"b\" c"#);
        // A trailing backslash must double, not escape our closing quote.
        assert_eq!(escape_graphql_str(r"path\"), r"path\\");
        // Raw line terminators (illegal in a GraphQL literal) become escapes.
        assert_eq!(
            escape_graphql_str("line1\nline2\r\tx"),
            "line1\\nline2\\r\\tx"
        );
        // Backslash is handled before quote so we don't double-escape output.
        assert_eq!(escape_graphql_str(r#"\""#), r#"\\\""#);
        assert_eq!(escape_graphql_str("plain"), "plain");
    }

    #[test]
    fn workflow_state_id_is_admitted_and_escaped_before_mutation() {
        assert_eq!(
            checked_workflow_state_id(r##"state";title:"injected""##).unwrap(),
            r##"state\";title:\"injected\""##
        );
        assert!(checked_workflow_state_id("state/child").is_err());
        assert!(checked_workflow_state_id("state\nchild").is_err());
        assert!(checked_workflow_state_id(&"x".repeat(129)).is_err());
    }

    #[test]
    fn issue_to_domain_maps_all_fields() {
        let li: LinearIssue = serde_json::from_value(json!({
            "id": "uuid-1",
            "identifier": "ABC-123",
            "title": "Ship it",
            "description": "the body",
            "state": { "type": "started" },
            "priority": 2,
            "assignee": { "name": "Fox Mulder" },
            "labels": { "nodes": [{ "name": "feature" }] },
            "attachments": {
                "nodes": [{ "url": "https://github.com/acme/repo/pull/42" }],
                "pageInfo": {"hasNextPage": false, "endCursor": null}
            },
            "branchName": "abc-123-ship-it",
            "url": "https://linear.app/x/issue/ABC-123",
            "updatedAt": "1970-01-01T00:00:04Z"
        }))
        .unwrap();
        let issue = linear_issue_to_domain(li).unwrap();
        assert_eq!(issue.id, "linear:ABC-123");
        assert_eq!(issue.number, "ABC-123");
        assert_eq!(issue.provider, "linear");
        assert_eq!(issue.title, "Ship it");
        assert_eq!(issue.body.as_deref(), Some("the body"));
        assert_eq!(issue.status, IssueStatus::InProgress);
        assert_eq!(issue.priority, IssuePriority::High);
        assert_eq!(issue.assignees, vec!["Fox Mulder".to_string()]);
        assert_eq!(issue.labels, vec!["feature".to_string()]);
        assert_eq!(
            issue.integration_urls,
            vec!["https://github.com/acme/repo/pull/42".to_string()]
        );
        assert_eq!(issue.branch_hint.as_deref(), Some("abc-123-ship-it"));
        assert_eq!(issue.updated_at_ms, 4000);
    }

    #[test]
    fn issue_to_domain_tolerates_missing_optionals() {
        let li: LinearIssue = serde_json::from_value(json!({
            "id": "uuid-2",
            "identifier": "ABC-9",
            "title": "Bare",
            "url": "https://linear.app/x/issue/ABC-9",
            "updatedAt": "not-a-date"
        }))
        .unwrap();
        let issue = linear_issue_to_domain(li).unwrap();
        assert_eq!(issue.body, None);
        assert_eq!(issue.status, IssueStatus::Backlog, "no state ⇒ backlog");
        assert_eq!(issue.priority, IssuePriority::None, "default priority 0");
        assert!(issue.assignees.is_empty());
        assert!(issue.labels.is_empty());
        assert_eq!(issue.branch_hint, None);
        assert_eq!(issue.updated_at_ms, 0);
    }

    #[test]
    fn issue_to_domain_rejects_provider_identity_or_url_before_returning() {
        let mut li: LinearIssue = serde_json::from_value(json!({
            "id": "uuid-3",
            "identifier": "ABC-9",
            "title": "Bounded",
            "url": "https://linear.app/x/issue/ABC-9",
            "updatedAt": "not-a-date"
        }))
        .unwrap();
        li.identifier = "ABC/9".into();
        assert!(linear_issue_to_domain(li).is_err());

        let mut li: LinearIssue = serde_json::from_value(json!({
            "id": "uuid-4",
            "identifier": "ABC-9",
            "title": "Bounded",
            "url": "https://linear.app/x/issue/ABC-9",
            "updatedAt": "not-a-date"
        }))
        .unwrap();
        li.url = "file:///tmp/issue".into();
        assert!(linear_issue_to_domain(li).is_err());
    }

    #[test]
    fn constructor_admits_official_linear_endpoint() {
        let backend = LinearBackend::new_with_budget(
            "linear-test-key".into(),
            None,
            std::sync::Arc::new(TrackerHttpBudget::with_permits(1)),
        );
        assert!(backend.http().is_ok());
    }

    fn team_states(states: &[(&str, &str, &str)]) -> serde_json::Value {
        let nodes: Vec<_> = states
            .iter()
            .enumerate()
            .map(|(i, (id, name, ty))| json!({"id": id, "name": name, "type": ty, "position": i}))
            .collect();
        json!({"data": {"issue": {"team": {"id": "team-a", "states": {
            "nodes": nodes,
            "pageInfo": {"hasNextPage": false}
        }}}}})
    }

    fn parse_states(v: serde_json::Value) -> TeamStatesData {
        serde_json::from_value(v["data"].clone()).unwrap()
    }

    #[test]
    fn pick_team_state_ignores_other_teams_and_api_order() {
        // The catalog is the issue's own team; a same-type state elsewhere is
        // never in it, so the single own-team match wins.
        let d = parse_states(team_states(&[
            ("a-todo", "Todo", "unstarted"),
            ("a-done", "Done", "completed"),
        ]));
        assert_eq!(pick_team_state(&d, "completed").unwrap(), "a-done");
    }

    #[test]
    fn pick_team_state_missing_type_is_a_clear_error_not_a_fallback() {
        let d = parse_states(team_states(&[("a-todo", "Todo", "unstarted")]));
        let err = pick_team_state(&d, "completed").unwrap_err().to_string();
        assert_eq!(
            err,
            "api: Linear update failed: requested workflow state is unavailable"
        );
    }

    fn positioned(states: &[(&str, &str, f64)]) -> TeamStatesData {
        let nodes: Vec<_> = states
            .iter()
            .map(|(id, name, pos)| json!({"id": id, "name": name, "type": "started", "position": pos}))
            .collect();
        parse_states(json!({"data": {"issue": {"team": {"id": "t", "states": {
            "nodes": nodes,
            "pageInfo": {"hasNextPage": false}
        }}}}}))
    }

    #[test]
    fn pick_team_state_lowest_position_wins_in_either_order() {
        let ip = ("ip", "In Progress", 1.0);
        let ir = ("ir", "In Review", 2.0);
        for d in [positioned(&[ip, ir]), positioned(&[ir, ip])] {
            assert_eq!(pick_team_state(&d, "started").unwrap(), "ip");
        }
    }

    #[test]
    fn pick_team_state_position_ties_break_by_name_then_id() {
        let d = positioned(&[("z", "B", 1.0), ("y", "A", 1.0)]);
        assert_eq!(pick_team_state(&d, "started").unwrap(), "y");
        let d = positioned(&[("z", "A", 1.0), ("y", "A", 1.0)]);
        assert_eq!(pick_team_state(&d, "started").unwrap(), "y");
    }

    #[test]
    fn pick_team_state_missing_issue_or_team_fails() {
        let d: TeamStatesData = serde_json::from_value(json!({"issue": null})).unwrap();
        assert!(pick_team_state(&d, "completed").is_err());
        let d: TeamStatesData = serde_json::from_value(json!({"issue": {"team": null}})).unwrap();
        assert!(pick_team_state(&d, "completed").is_err());
    }

    #[test]
    fn team_states_query_uses_variables_not_interpolation() {
        assert!(TEAM_STATES_QUERY.contains("$id"));
        assert!(!TEAM_STATES_QUERY.contains("workflowStates"));
    }

    #[test]
    fn team_states_query_requests_the_page_maximum_with_page_info() {
        // HUNT-svc-28: `states { nodes }` took Linear's default page of 50.
        assert!(
            TEAM_STATES_QUERY.contains(&format!("states(first: {TEAM_STATES_PAGE_SIZE})")),
            "{TEAM_STATES_QUERY}"
        );
        assert!(TEAM_STATES_QUERY.contains("pageInfo { hasNextPage }"));
    }

    #[test]
    fn pick_team_state_incomplete_catalog_is_a_clear_error() {
        // The wanted type exists on the page read, but a lower-position state
        // of that type could be on the unread page: never resolve a prefix.
        let more = parse_states(json!({"data": {"issue": {"team": {"id": "t", "states": {
            "nodes": [{"id": "a-done", "name": "Done", "type": "completed", "position": 9.0}],
            "pageInfo": {"hasNextPage": true}
        }}}}}));
        let err = pick_team_state(&more, "completed").unwrap_err().to_string();
        assert!(err.contains("more than 250 workflow states"), "{err}");

        let missing = parse_states(json!({"data": {"issue": {"team": {"id": "t", "states": {
            "nodes": [{"id": "a-done", "name": "Done", "type": "completed", "position": 0.0}]
        }}}}}));
        let err = pick_team_state(&missing, "completed")
            .unwrap_err()
            .to_string();
        assert!(err.contains("missing pagination metadata"), "{err}");
    }

    /// Posts `body` on `linear:ABC-1` against a server that always answers
    /// `response`, and returns the result with every request payload sent.
    async fn comment_with_response(
        body: &str,
        response: serde_json::Value,
    ) -> (Result<(), IssueError>, Vec<serde_json::Value>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let route_requests = Arc::clone(&requests);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |request: Request| {
                let route_requests = Arc::clone(&route_requests);
                let response = response.to_string();
                async move {
                    let bytes = axum::body::to_bytes(request.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    let payload: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                    route_requests.lock().unwrap().push(payload);
                    let mut result = (StatusCode::OK, Body::from(response)).into_response();
                    result.headers_mut().insert(
                        reqwest::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    result
                }
            }));
            axum::serve(listener, app).await.unwrap();
        });
        let backend = LinearBackend::new_for_test(
            "linear-secret".into(),
            Some("team-1".into()),
            Arc::new(TrackerHttpBudget::with_permits(1)),
            &format!("http://{address}"),
        );
        let result = backend.add_comment("linear:ABC-1", body).await;
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        let requests = requests.lock().unwrap().clone();
        (result, requests)
    }

    #[tokio::test]
    async fn add_comment_sends_the_bare_identifier_and_body_as_variables() {
        // THE-4597: Linear inherited the unsupported default.
        let body = "merged \"x\" \\ y\n\n- done }) { id }";
        let (result, requests) =
            comment_with_response(body, json!({"data": {"commentCreate": {"success": true}}}))
                .await;
        result.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["query"], COMMENT_CREATE_MUTATION);
        assert_eq!(
            requests[0]["variables"],
            json!({"issueId": "ABC-1", "body": body})
        );
    }

    #[tokio::test]
    async fn add_comment_reports_a_write_linear_did_not_accept() {
        let (result, _) = comment_with_response(
            "note",
            json!({"data": {"commentCreate": {"success": false}}}),
        )
        .await;
        assert!(matches!(
            result,
            Err(IssueError::Api(ref message))
                if message == "Linear update failed: comment was not created"
        ));

        let (result, _) = comment_with_response(
            "note",
            json!({"data": null, "errors": [{"message": "Entity not found: Issue secret-text"}]}),
        )
        .await;
        assert!(matches!(
            result,
            Err(IssueError::Api(ref message))
                if message == "Linear update failed: issue not found"
        ));
    }

    #[tokio::test]
    async fn add_comment_refuses_an_oversized_body_before_any_request() {
        let (result, requests) = comment_with_response(
            &"x".repeat(MAX_DYNAMIC_INPUT_BYTES + 1),
            json!({"data": {"commentCreate": {"success": true}}}),
        )
        .await;
        assert!(matches!(result, Err(IssueError::BodyLimit(_))));
        assert!(requests.is_empty());
    }

    #[tokio::test]
    async fn update_status_escapes_provider_state_id_before_write() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let queries = Arc::new(Mutex::new(Vec::new()));
        let route_calls = Arc::clone(&calls);
        let route_queries = Arc::clone(&queries);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |request: Request| {
                let route_calls = Arc::clone(&route_calls);
                let route_queries = Arc::clone(&route_queries);
                async move {
                    let bytes = axum::body::to_bytes(request.into_body(), 64 * 1024)
                        .await
                        .unwrap();
                    let payload: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                    let call = route_calls.fetch_add(1, Ordering::SeqCst);
                    if call == 1 {
                        route_queries
                            .lock()
                            .unwrap()
                            .push(payload["query"].as_str().unwrap().to_owned());
                    }
                    let body = if call == 0 {
                        team_states(&[("state\";title:\"injected", "Done", "completed")])
                    } else {
                        json!({"data": {"issueUpdate": {"issue": null}}})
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
        let backend = LinearBackend::new_for_test(
            "linear-secret".into(),
            Some("team-1".into()),
            budget,
            &format!("http://{address}"),
        );
        let result = backend
            .update_issue(
                "linear:ABC-1",
                &IssuePatch {
                    status: Some(IssueStatus::Done),
                    ..Default::default()
                },
            )
            .await;
        assert!(matches!(result, Err(IssueError::Api(_))));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let query = queries.lock().unwrap().first().cloned().unwrap();
        assert!(query.contains(r##"stateId: "state\";title:\"injected""##));
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn update_status_uses_one_budget_across_linear_requests() {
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
                        team_states(&[("state-1", "Done", "completed")])
                    } else {
                        json!({"data": {"issueUpdate": {"issue": null}}})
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
        // The first helper request is admitted; the second helper request is
        // refused by the same operation before the fake server can see it.
        budget.expire_after_responses_for_test(1);
        let backend = LinearBackend::new_for_test(
            "linear-secret".into(),
            Some("team-1".into()),
            Arc::clone(&budget),
            &format!("http://{address}"),
        );
        let result = backend
            .update_issue(
                "linear:ABC-1",
                &IssuePatch {
                    status: Some(IssueStatus::Done),
                    ..Default::default()
                },
            )
            .await;
        assert!(matches!(
            result,
            Err(IssueError::Timeout("operation deadline exceeded"))
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[test]
    fn consecutive_polls_reuse_one_connection() {
        use axum::extract::ConnectInfo;
        use std::collections::HashSet;
        use std::net::{SocketAddr, TcpListener};
        use std::sync::Mutex;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let peers = Arc::new(Mutex::new(HashSet::<SocketAddr>::new()));
        let route_peers = Arc::clone(&peers);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let server_thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                let app = Router::new().fallback(any(
                    move |ConnectInfo(peer): ConnectInfo<SocketAddr>| {
                        let route_peers = Arc::clone(&route_peers);
                        async move {
                            route_peers.lock().unwrap().insert(peer);
                            let payload = json!({"data": {"issues": {
                                "nodes": [list_item(1)],
                                "pageInfo": {"hasNextPage": false, "endCursor": null}
                            }}});
                            let mut response =
                                (StatusCode::OK, Body::from(payload.to_string())).into_response();
                            response.headers_mut().insert(
                                reqwest::header::CONTENT_TYPE,
                                HeaderValue::from_static("application/json"),
                            );
                            response
                        }
                    },
                ));
                axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .with_graceful_shutdown(async move {
                    shutdown_rx.await.unwrap();
                })
                .await
                .unwrap();
            });
        });

        for _ in 0..2 {
            let backend = LinearBackend::new_for_test(
                "linear-secret".into(),
                Some("team-1".into()),
                Arc::new(TrackerHttpBudget::with_permits(1)),
                &format!("http://{address}"),
            );
            let result =
                super::super::block_on_tracker(backend.list_issues(&IssueFilter::default()));
            assert!(matches!(result, Ok(Ok(issues)) if issues.len() == 1));
        }

        shutdown_tx.send(()).unwrap();
        server_thread.join().unwrap();
        assert_eq!(peers.lock().unwrap().len(), 1);
    }
}

#[cfg(test)]
#[path = "linear_schema_tests.rs"]
mod schema_contract;
