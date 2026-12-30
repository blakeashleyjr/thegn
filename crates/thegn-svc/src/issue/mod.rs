//! Generic issue tracker trait + provider router.
//!
//! The `IssueBackend` trait is the single seam that all providers implement.
//! `IssueRouter` is the host-facing entry point: it reads `IssuesConfig`,
//! constructs the right backend, and forwards calls — returning empty
//! collections when no provider is configured rather than erroring, so the
//! panel always has something to render.

pub mod capabilities;
pub(crate) mod gh_run;
pub mod github;
pub(crate) mod http;
pub(crate) mod identity;
pub mod jira;
pub mod kaneo;
pub mod kaneo_auth;
pub mod linear;
pub mod secret;

use futures_util::future::BoxFuture;
use futures_util::stream::{self, StreamExt};
use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use thegn_core::config::{IssueAccount, IssueProviderKind, IssuesConfig};
use thegn_core::issue::{Issue, IssueDetail, IssueDraft, IssueFilter, IssuePatch, IssueRef};
use thegn_core::seam::{ErrorClass, SeamError};

/// `IssueError::PartialList` reason for a listing cut only by the caller's own
/// `IssueFilter::limit`: the rows are the full window the caller asked for.
/// Every other reason means the provider or the transport stopped the read.
pub const LIST_LIMIT_REASON: &str =
    "Linear listing caller limit reached before the result was complete";

const IDENTITY_REASON: &str = "tracker rows failed identity validation";

/// Four account reads bound network fan-out without serializing normal configs.
/// `buffered` is load-bearing: unlike `buffer_unordered`, it preserves config
/// order while reads overlap. Every backend, including the plugin bridge,
/// awaits without blocking the executor, so reads overlap up to this bound.
const MAX_CONCURRENT_ACCOUNTS: usize = 4;
/// One total budget for an issue read across every configured account.
const FANOUT_DEADLINE: Duration = Duration::from_secs(30);

pub use capabilities::IssueCaps;
pub use http::block_on_tracker;

/// Errors from any issue backend.
pub enum IssueError {
    NotConfigured,
    AmbiguousAccount {
        provider: String,
        accounts: Vec<String>,
    },
    UnknownAccount {
        provider: String,
        account: String,
    },
    NoCreateTarget {
        provider: String,
        account: Option<String>,
    },
    Unsupported(&'static str),
    UnsupportedPatchFields(Vec<&'static str>),
    EmptyPatch,
    Network(reqwest::Error),
    Auth(String),
    PermissionDenied(String),
    Api(String),
    PartialUpdate {
        applied: Vec<&'static str>,
        unapplied: Vec<&'static str>,
        unverified: Vec<&'static str>,
        source: Box<IssueError>,
    },
    /// A bounded listing stopped before Linear reported its final page.
    PartialList {
        issues: Vec<Issue>,
        reason: &'static str,
    },
    Subprocess(String),
    Parse(String),
    Policy(&'static str),
    Timeout(&'static str),
    BodyLimit(&'static str),
}

impl std::fmt::Debug for IssueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotConfigured => f.write_str("IssueError::NotConfigured"),
            Self::AmbiguousAccount { provider, accounts } => f
                .debug_struct("IssueError::AmbiguousAccount")
                .field("provider", provider)
                .field("accounts", accounts)
                .finish(),
            Self::NoCreateTarget { provider, account } => f
                .debug_struct("IssueError::NoCreateTarget")
                .field("provider", provider)
                .field("account", account)
                .finish(),
            Self::UnknownAccount { provider, account } => f
                .debug_struct("IssueError::UnknownAccount")
                .field("provider", provider)
                .field("account", account)
                .finish(),
            Self::Unsupported(op) => f.debug_tuple("IssueError::Unsupported").field(op).finish(),
            Self::UnsupportedPatchFields(fields) => f
                .debug_tuple("IssueError::UnsupportedPatchFields")
                .field(fields)
                .finish(),
            Self::EmptyPatch => f.write_str("IssueError::EmptyPatch"),
            Self::Network(_) => f.write_str("IssueError::Network(<redacted>)"),
            Self::Auth(message) => f.debug_tuple("IssueError::Auth").field(message).finish(),
            Self::PermissionDenied(message) => f
                .debug_tuple("IssueError::PermissionDenied")
                .field(message)
                .finish(),
            Self::Api(message) => f.debug_tuple("IssueError::Api").field(message).finish(),
            Self::PartialUpdate {
                applied,
                unapplied,
                unverified,
                source,
            } => f
                .debug_struct("IssueError::PartialUpdate")
                .field("applied", applied)
                .field("unapplied", unapplied)
                .field("unverified", unverified)
                .field("source", source)
                .finish(),
            Self::PartialList { issues, reason } => f
                .debug_struct("IssueError::PartialList")
                .field("issue_count", &issues.len())
                .field("reason", reason)
                .finish(),
            Self::Subprocess(message) => f
                .debug_tuple("IssueError::Subprocess")
                .field(message)
                .finish(),
            Self::Parse(message) => f.debug_tuple("IssueError::Parse").field(message).finish(),
            Self::Policy(message) => f.debug_tuple("IssueError::Policy").field(message).finish(),
            Self::Timeout(message) => f.debug_tuple("IssueError::Timeout").field(message).finish(),
            Self::BodyLimit(message) => f
                .debug_tuple("IssueError::BodyLimit")
                .field(message)
                .finish(),
        }
    }
}

impl std::fmt::Display for IssueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IssueError::NotConfigured => write!(f, "no issue provider configured"),
            IssueError::AmbiguousAccount { provider, accounts } => write!(
                f,
                "{provider} issue id is ambiguous across accounts: {}; set enabled = false on all but one [[issues.issue_accounts]] entry for {provider}, or restrict this repo with accounts = [\"<name>\"]",
                accounts.join(", ")
            ),
            IssueError::NoCreateTarget { provider, account } => {
                write!(f, "no configured {provider} issue account")?;
                if let Some(account) = account {
                    write!(f, " named {account}")?;
                }
                write!(f, " to create on")
            }
            IssueError::UnknownAccount { provider, account } => {
                write!(f, "no configured {provider} issue account named {account}")
            }
            IssueError::Unsupported(op) => write!(f, "{op} is not supported by this provider"),
            IssueError::UnsupportedPatchFields(fields) => write!(
                f,
                "patch fields are not supported by this provider: {}",
                fields.join(", ")
            ),
            IssueError::EmptyPatch => write!(f, "issue patch contains no fields"),
            // Reqwest errors may carry the full request URL, including query
            // material. Keep tracker diagnostics static and redacted.
            IssueError::Network(_) => write!(f, "network: tracker request failed"),
            IssueError::Auth(s) => write!(f, "auth: {s}"),
            IssueError::PermissionDenied(s) => write!(f, "permission denied: {s}"),
            IssueError::Api(s) => write!(f, "api: {s}"),
            IssueError::PartialUpdate {
                applied,
                unapplied,
                unverified,
                source,
            } => {
                write!(
                    f,
                    "partial update (applied: {}; unapplied: {}; unverified: {})",
                    applied.join(", "),
                    unapplied.join(", "),
                    unverified.join(", "),
                )?;
                if !unverified.is_empty() {
                    write!(f, " — verify before retrying")?;
                }
                write!(f, ": {source}")
            }
            IssueError::PartialList { issues, reason } => {
                write!(f, "partial issue list ({} issues): {reason}", issues.len())
            }
            IssueError::Subprocess(s) => write!(f, "subprocess: {s}"),
            IssueError::Parse(s) => write!(f, "parse: {s}"),
            IssueError::Policy(s) => write!(f, "tracker policy: {s}"),
            IssueError::Timeout(s) => write!(f, "tracker timeout: {s}"),
            IssueError::BodyLimit(s) => write!(f, "tracker body limit: {s}"),
        }
    }
}

impl std::error::Error for IssueError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            IssueError::PartialUpdate { source, .. } => Some(source.as_ref()),
            _ => None,
        }
    }
}

/// One provider page of issues and the opaque continuation for the next page.
/// A missing continuation means the provider reported that the listing is complete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssuePage {
    pub issues: Vec<Issue>,
    pub next_cursor: Option<String>,
}

/// A resolved account that can be addressed without relying on a provider's
/// display label. `provider` and `account` are the router's canonical routing
/// keys; `display_account` is the label shown to users and cache consumers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueAccountIdentity {
    pub provider: String,
    pub account: String,
    pub display_account: String,
}

impl IssueError {
    /// Construct the typed error returned by an absent optional operation.
    pub fn unsupported(op: &'static str) -> Self {
        IssueError::Unsupported(op)
    }

    /// Whether this is a transient connectivity failure (connect/timeout) — as
    /// opposed to auth/parse/not-configured. Feeds the connectivity holder so a
    /// dropped link (not a bad token) is what flips the app offline.
    pub fn is_transient(&self) -> bool {
        <Self as SeamError>::is_transient(self)
    }
}

impl SeamError for IssueError {
    fn class(&self) -> ErrorClass {
        match self {
            IssueError::Unsupported(_) => ErrorClass::Unsupported,
            IssueError::UnsupportedPatchFields(_) | IssueError::EmptyPatch => {
                ErrorClass::Unsupported
            }
            IssueError::NotConfigured => ErrorClass::NotConfigured,
            IssueError::AmbiguousAccount { .. } => ErrorClass::Other,
            IssueError::UnknownAccount { .. } => ErrorClass::Other,
            IssueError::Auth(_) => ErrorClass::Auth,
            IssueError::PermissionDenied(_) => ErrorClass::Auth,
            IssueError::Network(e) if e.is_connect() || e.is_timeout() => ErrorClass::Transient,
            IssueError::Timeout(_) => ErrorClass::Transient,
            IssueError::Network(_) => ErrorClass::Other,
            IssueError::PartialUpdate { source, .. } => source.class(),
            IssueError::PartialList { .. } => ErrorClass::Other,
            IssueError::Subprocess(message)
                if message
                    .to_ascii_lowercase()
                    .contains("no such file or directory")
                    || message.to_ascii_lowercase().contains("program not found") =>
            {
                ErrorClass::NotInstalled
            }
            IssueError::Api(_)
            | IssueError::Subprocess(_)
            | IssueError::Parse(_)
            | IssueError::NoCreateTarget { .. }
            | IssueError::Policy(_)
            | IssueError::BodyLimit(_) => ErrorClass::Other,
        }
    }

    fn unsupported(op: &'static str) -> Self {
        Self::unsupported(op)
    }
}

impl From<reqwest::Error> for IssueError {
    fn from(e: reqwest::Error) -> Self {
        IssueError::Network(e)
    }
}

/// Parse a provider due date into unix milliseconds: date-only `YYYY-MM-DD`
/// (Linear `dueDate`, Jira `duedate`) resolves to midnight UTC of that day;
/// full RFC3339 timestamps (Kaneo) pass through. `None` on anything else.
pub(crate) fn parse_due_date_ms(s: &str) -> Option<i64> {
    if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Some(d.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis());
    }
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

/// Validate one provider-scoped issue id at an input or response boundary.
/// This is syntax-only; account ownership remains THE-324.
pub fn validate_issue_id(id: &str) -> Result<(), IssueError> {
    identity::complete_identity(id).map_err(IssueError::Parse)?;
    if let Some(rest) = id.strip_prefix("plugin:") {
        let (plugin_id, key) = rest.split_once(':').ok_or_else(|| {
            IssueError::Parse("plugin issue id must use plugin:<namespace>:<key>".into())
        })?;
        identity::plugin_namespace(plugin_id).map_err(IssueError::Parse)?;
        identity::plugin_key(key).map_err(IssueError::Parse)?;
        return Ok(());
    }
    let (provider, key) = id
        .split_once(':')
        .ok_or_else(|| IssueError::Parse("issue id must use provider:key syntax".into()))?;
    if provider.is_empty() || key.is_empty() {
        return Err(IssueError::Parse(
            "issue id has an empty provider or key".into(),
        ));
    }
    match provider {
        "github" => {
            if let Some((repo, number)) = key.rsplit_once('#') {
                identity::github_repo(repo).map_err(IssueError::Parse)?;
                identity::github_number(number).map_err(IssueError::Parse)?;
            } else {
                identity::github_number(key).map_err(IssueError::Parse)?;
            }
        }
        "jira" => {
            identity::jira_key(key).map_err(IssueError::Parse)?;
        }
        "kaneo" => {
            identity::kaneo_id(key, "Kaneo task id").map_err(IssueError::Parse)?;
        }
        "linear" => {
            identity::builtin_identity(key).map_err(IssueError::Parse)?;
        }
        _ => return Err(IssueError::Parse("unknown issue provider namespace".into())),
    }
    Ok(())
}

fn validate_public_url(url: &str) -> Result<(), IssueError> {
    if url.is_empty() {
        return Ok(()); // legacy/fake providers may omit a browse URL
    }
    let parsed = reqwest::Url::parse(url)
        .map_err(|e| IssueError::Parse(format!("invalid issue URL: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(IssueError::Parse(
            "issue URL has an invalid public authority".into(),
        ));
    }
    Ok(())
}

/// Validate an issue row before it enters a router, cache, or panel.
pub fn validate_control_issue_id(id: &str) -> Result<(), IssueError> {
    if id.contains(':') {
        validate_issue_id(id)
    } else {
        identity::builtin_identity(id)
            .map_err(IssueError::Parse)
            .map(|_| ())
    }
}

pub fn validate_issue_identity(issue: &Issue) -> Result<(), IssueError> {
    if let Some(plugin_namespace) = issue.provider.strip_prefix("plugin:") {
        identity::plugin_namespace(plugin_namespace).map_err(IssueError::Parse)?;
    }
    let expected = format!("{}:", issue.provider);
    if !issue.id.starts_with(&expected) {
        return Err(IssueError::Parse(
            "issue id/provider namespace mismatch".into(),
        ));
    }
    validate_issue_id(&issue.id)?;
    let (_, key) = issue.id.split_once(':').expect("validate_issue_id checked");
    match issue.provider.as_str() {
        "github" => {
            let number = key.rsplit_once('#').map(|(_, n)| n).unwrap_or(key);
            identity::github_number(number).map_err(IssueError::Parse)?;
            identity::github_number(&issue.number).map_err(IssueError::Parse)?;
        }
        "jira" => {
            identity::jira_key(key).map_err(IssueError::Parse)?;
            identity::jira_key(&issue.number).map_err(IssueError::Parse)?;
        }
        "kaneo" => {
            identity::kaneo_id(key, "Kaneo task id").map_err(IssueError::Parse)?;
            identity::kaneo_id(&issue.number, "Kaneo issue number").map_err(IssueError::Parse)?;
        }
        _ if issue.provider.starts_with("plugin:") => {
            let prefix = format!("{}:", issue.provider);
            let native = issue
                .id
                .strip_prefix(&prefix)
                .ok_or_else(|| IssueError::Parse("issue id/provider namespace mismatch".into()))?;
            identity::plugin_key(native).map_err(IssueError::Parse)?;
            identity::plugin_key(&issue.number).map_err(IssueError::Parse)?;
        }
        "linear" => {
            identity::builtin_identity(&issue.number).map_err(IssueError::Parse)?;
        }
        _ => return Err(IssueError::Parse("unknown issue provider namespace".into())),
    }
    for project in &issue.project_ids {
        if issue.provider.starts_with("plugin:") {
            identity::plugin_key(project).map_err(IssueError::Parse)?;
        } else {
            identity::builtin_identity(project).map_err(IssueError::Parse)?;
        }
    }
    for blocked in &issue.blocked_by {
        validate_issue_id(blocked)?;
    }
    validate_public_url(&issue.url)
}

/// Provider-agnostic issue tracker seam.
///
/// Methods return [`BoxFuture`]s (not native `async fn`) so the trait stays
/// object-safe — the router dispatches over `Box<dyn IssueBackend>`.
pub trait IssueBackend: Send + Sync {
    fn provider_id(&self) -> &str;
    fn caps(&self) -> IssueCaps;

    fn list_issues<'a>(
        &'a self,
        filter: &'a IssueFilter,
    ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>>;
    /// Fetch one provider page. For this operation, a positive `filter.limit`
    /// bounds rows in each page; callers continuing through pages should set it
    /// to zero or their desired page size. Linear detects an immediate cursor
    /// repeat; callers draining multiple pages own detection of longer cycles.
    /// Providers must opt in when they can guarantee that the legacy list result
    /// is a complete page.
    fn list_issues_page<'a>(
        &'a self,
        _filter: &'a IssueFilter,
        _continuation: Option<&'a str>,
    ) -> BoxFuture<'a, Result<IssuePage, IssueError>> {
        Box::pin(async { Err(IssueError::unsupported("issue list pagination")) })
    }
    fn get_issue<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<IssueDetail, IssueError>>;
    fn create_issue<'a>(
        &'a self,
        draft: &'a IssueDraft,
    ) -> BoxFuture<'a, Result<Issue, IssueError>>;
    fn update_issue<'a>(
        &'a self,
        id: &'a str,
        patch: &'a IssuePatch,
    ) -> BoxFuture<'a, Result<Issue, IssueError>>;
    /// `limit == 0` means one bounded default page per provider; a bounded search
    /// that stops early returns `IssueError::PartialList` with the rows so far.
    fn search<'a>(
        &'a self,
        query: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>>;

    /// Whether this account contains the named provider team key. Backends
    /// without team-key lookup fail closed rather than implying absence.
    fn has_team_key<'a>(&'a self, _key: &'a str) -> BoxFuture<'a, Result<bool, IssueError>> {
        Box::pin(async { Err(IssueError::unsupported("team key lookup")) })
    }

    /// Check credentials with a bounded, read-only provider request.
    fn verify_credentials<'a>(&'a self) -> BoxFuture<'a, Result<(), IssueError>> {
        Box::pin(async { Err(IssueError::unsupported("credential verification")) })
    }

    // ---- optional project-management extras (default: unsupported) ----------
    // Providers that can write comments / manage labels override these; the rest
    // inherit the default and the panel/CLI reports the capability as absent.

    /// Post a comment on an issue.
    fn add_comment<'a>(
        &'a self,
        _id: &'a str,
        _body: &'a str,
    ) -> BoxFuture<'a, Result<(), IssueError>> {
        Box::pin(async move { Err(IssueError::unsupported("add_comment")) })
    }
    /// Attach a label (by name) to an issue, creating it if the provider allows.
    fn attach_label<'a>(
        &'a self,
        _id: &'a str,
        _label: &'a str,
    ) -> BoxFuture<'a, Result<(), IssueError>> {
        Box::pin(async move { Err(IssueError::unsupported("attach_label")) })
    }
    /// Remove a label (by name) from an issue.
    fn detach_label<'a>(
        &'a self,
        _id: &'a str,
        _label: &'a str,
    ) -> BoxFuture<'a, Result<(), IssueError>> {
        Box::pin(async move { Err(IssueError::unsupported("detach_label")) })
    }

    /// Downcast to the concrete Kaneo backend for board/project browsing, which
    /// is Kaneo-shaped (columns per project) rather than provider-agnostic.
    fn as_kaneo(&self) -> Option<&kaneo::KaneoBackend> {
        None
    }
}

/// Build a backend from one named account's token + scope. Returns `None` for
/// a `None`-provider account. Subprocess-backed providers (GitHub's `gh`) are
/// anchored to `dir` so calls without an explicit `--repo` resolve against
/// that worktree instead of the process cwd.
///
/// Tokens go through [`secret::resolve_account_token`], so `keyring:` refs
/// reach the host's credential broker instead of being sent to the provider as
/// a literal API key.
pub(crate) fn backend_from_account(
    a: &IssueAccount,
    dir: Option<&std::path::Path>,
    http_budget: Arc<http::TrackerHttpBudget>,
) -> Option<Box<dyn IssueBackend>> {
    match a.provider {
        IssueProviderKind::Linear => {
            let api_key = secret::resolve_account_token(&a.token, "linear").unwrap_or_default();
            let team_id = (!a.team_id.is_empty()).then(|| a.team_id.clone());
            Some(Box::new(linear::LinearBackend::new_with_budget(
                api_key,
                team_id,
                http_budget,
            )))
        }
        IssueProviderKind::Github => {
            let mut b = github::GitHubIssuesBackend::new(a.extra_flags.clone());
            b.set_dir(dir.map(std::path::Path::to_path_buf));
            Some(Box::new(b))
        }
        IssueProviderKind::Jira => {
            let api_token = secret::resolve_account_token(&a.token, "jira").unwrap_or_default();
            Some(Box::new(jira::JiraBackend::new_with_options_and_budget(
                a.base_url.clone(),
                a.email.clone(),
                api_token,
                (!a.project_key.is_empty()).then(|| a.project_key.clone()),
                a.api_version.as_str().to_owned(),
                a.issue_type.clone(),
                http_budget,
            )))
        }
        IssueProviderKind::Kaneo => {
            let api_key = secret::resolve_account_token(&a.token, "kaneo").unwrap_or_default();
            let no_key = api_key.is_empty();
            let backend = kaneo::KaneoBackend::new_with_budget(
                a.base_url.clone(),
                api_key,
                (!a.workspace_id.is_empty()).then(|| a.workspace_id.clone()),
                (!a.project_id.is_empty()).then(|| a.project_id.clone()),
                http_budget,
            );
            // No configured key ⇒ fall back to the stored device-flow token
            // for this instance. The stored-token lookup opens SQLite, so the
            // backend defers that lookup to the blocking pool on its first
            // request; building a router stays free of token-store I/O.
            Some(Box::new(if no_key {
                backend.with_stored_token_fallback(kaneo_stored_token)
            } else {
                backend
            }))
        }
        IssueProviderKind::None => None,
    }
}

/// Read the device-flow access token stored by `thegn kaneo login` for a Kaneo
/// instance. Best-effort: a missing DB / no login yields `None`, and the
/// backend then runs unauthenticated (and the panel shows it empty).
///
/// The DB no longer holds the raw token (THE-66): `thegn kaneo login` stores it
/// in the broker and records a SecretRef in `kaneo_auth`. Resolve that ref the
/// same way configured tokens are, so a `keyring:` ref reaches the broker (or
/// fails closed) instead of being sent as a literal bearer. A legacy row that
/// still holds a bare raw token resolves as itself (read-through fallback).
///
/// Blocking (opens SQLite): the Kaneo backend calls this on the blocking pool.
fn kaneo_stored_token(base_url: &str) -> Option<String> {
    #[cfg(test)]
    {
        KANEO_STORED_TOKEN_LOOKUPS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *KANEO_STORED_TOKEN_LOOKUP_THREAD
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(std::thread::current().id());
    }
    use thegn_core::store::CacheStore;
    let base = base_url.trim_end_matches('/');
    let (stored, _) = thegn_core::db::Db::open()
        .ok()?
        .get_kaneo_token(base)
        .ok()
        .flatten()?;
    resolve_kaneo_stored_ref(&stored)
}

#[cfg(test)]
static KANEO_STORED_TOKEN_LOOKUPS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static KANEO_STORED_TOKEN_LOOKUP_THREAD: std::sync::Mutex<Option<std::thread::ThreadId>> =
    std::sync::Mutex::new(None);

fn resolve_kaneo_stored_ref(stored: &str) -> Option<String> {
    secret::resolve_account_token(stored, "kaneo").filter(|s| !s.trim().is_empty())
}

/// A configured backend tagged with the account name it was built from, so the
/// cache and "My Work" feed can key each provider's issues by `(provider,
/// account)` — supporting multiple accounts of the same provider.
struct AccountBackend {
    account: String,
    display_account: String,
    inner: Box<dyn IssueBackend>,
}

/// The explicit provider and optional account that may receive an issue
/// creation request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateTarget {
    pub provider: String,
    pub account: Option<String>,
}

pub fn prepare_issue_draft(draft: &IssueDraft) -> Result<IssueDraft, IssueError> {
    const MAX_BODY_BYTES: usize = 64 * 1024;
    if draft.title.trim().is_empty() {
        return Err(IssueError::Parse("issue title may not be empty".into()));
    }
    let title = thegn_core::pipeline_report::report_text(&draft.title)
        .map_err(|error| IssueError::Parse(format!("invalid issue title: {error}")))?;
    let body = match draft.body.as_deref() {
        Some(body) if body.len() > MAX_BODY_BYTES => {
            return Err(IssueError::BodyLimit("issue body exceeds 65536 bytes"));
        }
        Some(body) if body.trim().is_empty() => Some(String::new()),
        Some(body) => Some(
            thegn_core::pipeline_report::report_text(body)
                .map_err(|error| IssueError::Parse(format!("invalid issue body: {error}")))?,
        ),
        None => None,
    };
    Ok(IssueDraft {
        title,
        body,
        ..draft.clone()
    })
}

/// Routes issue requests across every configured provider. `list`/`search` fan
/// out and merge; by-id routing refuses ambiguity, while by-ref routing is exact.
/// Returns empty results (not errors) when nothing is configured — the panel
/// renders gracefully regardless. A single provider failing never breaks the
/// others: it logs and contributes nothing to the merged result.
pub struct IssueRouter {
    inner: Vec<AccountBackend>,
}

impl IssueRouter {
    /// Append a dynamically-provided backend (provider-as-plugin): `account`
    /// labels its rows like a configured account's name would.
    pub fn push_backend(
        &mut self,
        account: String,
        inner: Box<dyn IssueBackend>,
    ) -> Result<(), IssueError> {
        self.push_backend_with_display_account(account.clone(), account, inner)
    }

    /// Append a backend with a stable routing key and a separate display label.
    pub fn push_backend_with_display_account(
        &mut self,
        account: String,
        display_account: String,
        inner: Box<dyn IssueBackend>,
    ) -> Result<(), IssueError> {
        if let Some(namespace) = inner.provider_id().strip_prefix("plugin:") {
            identity::plugin_namespace(namespace).map_err(IssueError::Parse)?;
        }
        if inner.provider_id().is_empty()
            || inner.provider_id().contains(':') && !inner.provider_id().starts_with("plugin:")
        {
            return Err(IssueError::Parse("invalid issue provider namespace".into()));
        }
        self.inner.push(AccountBackend {
            account,
            display_account,
            inner,
        });
        Ok(())
    }

    pub fn from_config(cfg: &IssuesConfig) -> Self {
        Self::from_config_with_http_budget(cfg, http::TrackerHttpBudget::process())
    }

    /// Build the single account used by tracker creation. Selection happens
    /// before resolving credentials, and this write path accepts keyring refs
    /// only so ambient environment, file, and inline tokens are never read.
    pub fn for_create(
        cfg: &IssuesConfig,
        dir: Option<&std::path::Path>,
        provider: &str,
        requested_account: Option<&str>,
    ) -> Result<(Self, CreateTarget), IssueError> {
        use thegn_core::secretref::{BareAs, SecretRef};
        let mut candidates: Vec<_> = cfg
            .active_accounts()
            .into_iter()
            .filter(|account| {
                account.provider.as_str() == provider
                    && requested_account.is_none_or(|name| account.name == name)
            })
            .collect();
        let account = match candidates.len() {
            0 => {
                return Err(IssueError::NoCreateTarget {
                    provider: provider.to_string(),
                    account: requested_account.map(str::to_owned),
                });
            }
            1 => candidates.remove(0),
            _ => {
                return Err(IssueError::AmbiguousAccount {
                    provider: provider.to_string(),
                    accounts: candidates.into_iter().map(|account| account.name).collect(),
                });
            }
        };
        let token_ref = SecretRef::parse(&account.token, BareAs::Literal);
        if !token_ref.is_configured() || token_ref.backend_kind() != "keyring" {
            return Err(IssueError::Policy(
                "issue creation requires a keyring credential reference; if the daemon config was edited, it may be stale: edit the config and check `thegn config validate`, then retry after the next successful reload",
            ));
        }
        let selected = Self::from_config_at(
            &IssuesConfig {
                issue_accounts: vec![account.clone()],
                ..cfg.clone()
            },
            dir,
        );
        if selected.inner.is_empty() {
            return Err(IssueError::NoCreateTarget {
                provider: provider.to_string(),
                account: Some(account.name),
            });
        }
        Ok((
            selected,
            CreateTarget {
                provider: provider.to_string(),
                account: Some(account.name),
            },
        ))
    }

    /// Like [`from_config`](Self::from_config), but anchors subprocess-backed
    /// providers (GitHub's `gh`) to `dir` so calls without an explicit `--repo`
    /// resolve against that worktree instead of the process cwd. Callers
    /// fetching for a specific worktree should prefer this.
    pub fn from_config_at(cfg: &IssuesConfig, dir: Option<&std::path::Path>) -> Self {
        Self::from_config_at_with_http_budget(cfg, dir, http::TrackerHttpBudget::process())
    }

    pub(crate) fn from_config_with_http_budget(
        cfg: &IssuesConfig,
        http_budget: Arc<http::TrackerHttpBudget>,
    ) -> Self {
        Self::from_config_at_with_http_budget(cfg, None, http_budget)
    }

    pub(crate) fn from_config_at_with_http_budget(
        cfg: &IssuesConfig,
        dir: Option<&std::path::Path>,
        http_budget: Arc<http::TrackerHttpBudget>,
    ) -> Self {
        let inner = cfg
            .active_accounts()
            .into_iter()
            .filter_map(|acct| {
                backend_from_account(&acct, dir, Arc::clone(&http_budget)).map(|inner| {
                    AccountBackend {
                        account: acct.name.clone(),
                        display_account: acct.name,
                        inner,
                    }
                })
            })
            .collect();
        IssueRouter { inner }
    }

    /// The provider id of the first configured backend (`"none"` when empty).
    /// Retained for callers that only need a representative id.
    pub fn provider_id(&self) -> &str {
        self.inner
            .first()
            .map(|b| b.inner.provider_id())
            .unwrap_or("none")
    }

    /// Every configured provider id, in config order (may repeat when several
    /// accounts share a provider).
    pub fn provider_ids(&self) -> Vec<&str> {
        self.inner.iter().map(|b| b.inner.provider_id()).collect()
    }

    pub fn is_configured(&self) -> bool {
        !self.inner.is_empty()
    }

    /// Enumerate resolved provider/account identities in stable router order.
    pub fn list_accounts(&self) -> Vec<IssueAccountIdentity> {
        self.inner
            .iter()
            .filter(|backend| {
                let provider = backend.inner.provider_id();
                valid_account_identity(provider, &backend.account)
                    && self
                        .inner
                        .iter()
                        .filter(|candidate| {
                            candidate.inner.provider_id() == provider
                                && candidate.account == backend.account
                        })
                        .count()
                        == 1
            })
            .map(|backend| IssueAccountIdentity {
                provider: backend.inner.provider_id().to_owned(),
                account: backend.account.clone(),
                display_account: backend.display_account.clone(),
            })
            .collect()
    }

    /// Read one account's issue page. Account selection is exact on the
    /// canonical provider and account keys; display labels are never routing
    /// identities. Backends without native paging are adapted by slicing a
    /// complete legacy list using a router-owned offset continuation. Each
    /// offset indexes a fresh provider list, so provider reordering between
    /// requests can repeat or skip a row.
    pub async fn list_account_page(
        &self,
        identity: &IssueAccountIdentity,
        filter: &IssueFilter,
        limit: usize,
        continuation: Option<&str>,
    ) -> Result<IssuePage, IssueError> {
        if !valid_account_identity(&identity.provider, &identity.account) {
            return Err(IssueError::Parse("invalid issue account identity".into()));
        }
        if limit == 0 {
            return Err(IssueError::Policy("issue page limit must be positive"));
        }
        let matching: Vec<&AccountBackend> = self
            .inner
            .iter()
            .filter(|backend| {
                backend.inner.provider_id() == identity.provider
                    && backend.account == identity.account
            })
            .collect();
        let backend = match matching.as_slice() {
            [backend] => *backend,
            [] => {
                return Err(IssueError::UnknownAccount {
                    provider: identity.provider.clone(),
                    account: identity.account.clone(),
                });
            }
            backends => {
                return Err(IssueError::AmbiguousAccount {
                    provider: identity.provider.clone(),
                    accounts: backends
                        .iter()
                        .map(|backend| backend.account.clone())
                        .collect(),
                });
            }
        };
        if (filter.team.is_some() || !filter.labels.is_empty())
            && backend.inner.provider_id() != "linear"
        {
            return Err(IssueError::unsupported(
                "team and label filters for non-Linear providers",
            ));
        }
        let unsupported_scope = match backend.inner.provider_id() {
            "linear" if filter.repo.is_some() => Some("repository filters for Linear providers"),
            "jira" if filter.project_id.is_some() => Some("project filters for Jira providers"),
            "jira" if filter.repo.is_some() => Some("repository filters for Jira providers"),
            "github"
                if filter.query.is_some()
                    || filter.project_id.is_some()
                    || !filter.statuses.is_empty() =>
            {
                Some("query, project, and status filters for GitHub providers")
            }
            "kaneo"
                if filter.query.is_some()
                    || filter.project_id.is_some()
                    || filter.repo.is_some() =>
            {
                Some("query, project, and repository filters for Kaneo providers")
            }
            _ => None,
        };
        if let Some(operation) = unsupported_scope {
            return Err(IssueError::unsupported(operation));
        }

        let mut page_filter = filter.clone();
        page_filter.limit = limit;
        page_filter.cursor = None;
        match backend
            .inner
            .list_issues_page(&page_filter, continuation)
            .await
        {
            Ok(page) => {
                if page.issues.len() > limit {
                    return Err(IssueError::Policy(
                        "issue provider exceeded requested page limit",
                    ));
                }
                Self::validate_account_page(page, backend)
            }
            Err(IssueError::Unsupported("issue list pagination")) => {
                self.list_legacy_account_page(backend, filter, limit, continuation)
                    .await
            }
            Err(IssueError::PartialList { issues, reason }) => {
                let (valid, _) = validate_account_page_issues(
                    issues,
                    &backend.account,
                    backend.inner.provider_id(),
                );
                Err(IssueError::PartialList {
                    // The partial rows are the only payload the provider gave
                    // us. Keep all valid rows so daemon aggregation can buffer
                    // the tail when its aggregate limit is smaller.
                    issues: stamp_issues(valid, &backend.account),
                    reason,
                })
            }
            Err(error) => Err(error),
        }
    }

    fn validate_account_page(
        mut page: IssuePage,
        backend: &AccountBackend,
    ) -> Result<IssuePage, IssueError> {
        let provider = backend.inner.provider_id();
        let (valid, dropped) =
            validate_account_page_issues(page.issues, &backend.account, provider);
        if dropped {
            return Err(IssueError::PartialList {
                issues: stamp_issues(valid, &backend.account),
                reason: IDENTITY_REASON,
            });
        }
        page.issues = stamp_issues(valid, &backend.account);
        Ok(page)
    }

    async fn list_legacy_account_page(
        &self,
        backend: &AccountBackend,
        filter: &IssueFilter,
        limit: usize,
        continuation: Option<&str>,
    ) -> Result<IssuePage, IssueError> {
        let offset = match continuation {
            None => 0,
            Some(cursor) => cursor
                .strip_prefix("legacy-offset:")
                .and_then(|offset| offset.parse::<usize>().ok())
                .filter(|offset| *offset > 0)
                .ok_or_else(|| IssueError::Parse("invalid legacy issue continuation".into()))?,
        };
        let mut full_filter = filter.clone();
        full_filter.limit = 0;
        full_filter.cursor = None;
        let issues = match backend.inner.list_issues(&full_filter).await {
            Ok(issues) => issues,
            Err(IssueError::PartialList { issues, reason }) => {
                let (valid, _) = validate_account_page_issues(
                    issues,
                    &backend.account,
                    backend.inner.provider_id(),
                );
                return Err(IssueError::PartialList {
                    // A partial legacy result has no provider cursor. Keep its
                    // complete usable payload so daemon callers can retain
                    // rows beyond their aggregate page boundary.
                    issues: stamp_issues(valid, &backend.account),
                    reason,
                });
            }
            Err(error) => return Err(error),
        };
        let (valid, dropped) =
            validate_account_page_issues(issues, &backend.account, backend.inner.provider_id());
        if dropped {
            return Err(IssueError::PartialList {
                issues: stamp_issues(valid, &backend.account),
                reason: IDENTITY_REASON,
            });
        }
        let (page, next_cursor) = legacy_page(valid, offset, limit)?;
        Ok(IssuePage {
            issues: stamp_issues(page, &backend.account),
            next_cursor,
        })
    }

    /// Verify one exact configured account. Provider and account identity are
    /// both part of the lookup so credentials can never fall through to a
    /// sibling account.
    pub async fn verify_account(&self, provider: &str, account: &str) -> Result<(), IssueError> {
        let matches: Vec<&AccountBackend> = self
            .inner
            .iter()
            .filter(|backend| backend.inner.provider_id() == provider && backend.account == account)
            .collect();
        match matches.as_slice() {
            [backend] => backend.inner.verify_credentials().await,
            [] => Err(IssueError::UnknownAccount {
                provider: provider.to_owned(),
                account: account.to_owned(),
            }),
            backends => Err(IssueError::AmbiguousAccount {
                provider: provider.to_owned(),
                accounts: backends
                    .iter()
                    .map(|backend| backend.account.clone())
                    .collect(),
            }),
        }
    }

    /// Locate the backend owning an id. Provider namespaces are matched by
    /// longest registered prefix so `plugin:demo:key` reaches `plugin:demo`.
    /// A bare legacy id is accepted only when there is exactly one backend;
    /// namespaced ids never fall through to another provider.
    fn backend_for_id(&self, id: &str) -> Result<Option<&AccountBackend>, IssueError> {
        let matches = |b: &&AccountBackend| {
            id == b.inner.provider_id()
                || id
                    .strip_prefix(b.inner.provider_id())
                    .is_some_and(|rest| rest.starts_with(':'))
        };
        let longest = self
            .inner
            .iter()
            .filter(matches)
            .map(|b| b.inner.provider_id().len())
            .max();
        if let Some(longest) = longest {
            let matching: Vec<&AccountBackend> = self
                .inner
                .iter()
                .filter(|b| matches(b) && b.inner.provider_id().len() == longest)
                .collect();
            if matching.len() > 1 {
                return Err(IssueError::AmbiguousAccount {
                    provider: matching[0].inner.provider_id().to_string(),
                    accounts: matching.iter().map(|b| b.account.clone()).collect(),
                });
            }
            return Ok(matching.first().copied());
        }
        // Preserve the audited legacy bare-id compatibility only at the
        // unambiguous sole-backend boundary. A namespaced id never falls back.
        if !id.contains(':') && self.inner.len() == 1 {
            return Ok(self.inner.first());
        }
        Ok(None)
    }

    fn backend_for_ref(&self, issue_ref: &IssueRef) -> Result<&AccountBackend, IssueError> {
        let matching: Vec<&AccountBackend> = self
            .inner
            .iter()
            .filter(|backend| {
                backend.inner.provider_id() == issue_ref.provider
                    && backend.account == issue_ref.account
            })
            .collect();
        match matching.as_slice() {
            [backend] => Ok(*backend),
            [] => Err(IssueError::UnknownAccount {
                provider: issue_ref.provider.clone(),
                account: issue_ref.account.clone(),
            }),
            backends => Err(IssueError::AmbiguousAccount {
                provider: issue_ref.provider.clone(),
                accounts: backends
                    .iter()
                    .map(|backend| backend.account.clone())
                    .collect(),
            }),
        }
    }

    /// The error for an id that routed nowhere. An empty router is genuinely
    /// [`IssueError::NotConfigured`]; anything else names the expected form and
    /// the providers actually configured, so the message stops claiming "no
    /// issue provider configured" on a machine where one is.
    fn id_miss(&self, id: &str) -> IssueError {
        if self.inner.is_empty() {
            return IssueError::NotConfigured;
        }
        // Order-preserving dedupe: several accounts may share a provider, and
        // naming it three times helps nobody.
        let mut ids: Vec<&str> = Vec::new();
        for p in self.provider_ids() {
            if !ids.contains(&p) {
                ids.push(p);
            }
        }
        let shown: String = id.chars().take(256).collect();
        IssueError::Api(format!(
            "`{shown}` does not name a configured tracker — use \"<provider>:<key>\" \
             (configured: {})",
            ids.join(", ")
        ))
    }

    /// List issues across all accounts with bounded concurrent reads, merged
    /// in configuration order. A failing account logs and contributes nothing
    /// rather than failing the whole call.
    ///
    /// **Best-effort by design, and deliberately so** — this is the background
    /// fan-out's entry point, where one bad account must not blank the three
    /// good ones. The flip side is that the error is only a `tracing::warn!`,
    /// which goes nowhere with `THEGN_LOG` unset: a caller on the primary path
    /// of a **user-invoked** action must not use this, or a 400 reads as an
    /// empty tracker. Use [`list_per_provider`](Self::list_per_provider) there
    /// and report the per-account `Err`s (see `cmd::issue::list_tracker_issues`).
    pub async fn list_issues(&self, filter: &IssueFilter) -> Result<Vec<Issue>, IssueError> {
        let mut per_account = Vec::new();
        let futures = self
            .inner
            .iter()
            .map(|b| (b, async move { b.inner.list_issues(filter).await }))
            .collect();
        let results = fan_out_until(futures, FANOUT_DEADLINE).await;
        for (b, result) in results {
            let result = match result {
                Ok(result) => result,
                Err(error) => {
                    tracing::warn!(account = %b.account, provider = b.inner.provider_id(), error = %error, "issue list account exceeded fan-out deadline");
                    continue;
                }
            };
            match result {
                Ok(issues) => {
                    let (valid, _) = validate_issues(issues, &b.account, b.inner.provider_id());
                    per_account.push(stamp_issues(valid, &b.account));
                }
                Err(IssueError::PartialList { issues, reason }) => {
                    let (valid, _) = validate_issues(issues, &b.account, b.inner.provider_id());
                    let valid = stamp_issues(valid, &b.account);
                    tracing::warn!(
                        account = %b.account,
                        provider = b.inner.provider_id(),
                        partial_count = valid.len(),
                        reason,
                        "issue list is partial; retaining rows without caching it as complete"
                    );
                    per_account.push(valid);
                }
                Err(e) => {
                    tracing::warn!(account = %b.account, provider = b.inner.provider_id(), error = %e, "issue list failed")
                }
            }
        }
        Ok(merge_fair(per_account, filter.limit))
    }

    /// Per-account results in configuration order, so callers (the cache
    /// refresh) can store and diff each account under its own
    /// `(repo_root, provider, account)` key.
    pub async fn list_per_provider(
        &self,
        filter: &IssueFilter,
    ) -> Vec<(String, &str, Result<Vec<Issue>, IssueError>)> {
        without_dispatch(self.list_per_provider_inner(filter, false).await)
    }

    /// [`list_per_provider`](Self::list_per_provider) plus, per account, whether
    /// a request was dispatched to its tracker. A backend can answer locally
    /// (no scope configured), which says nothing about the network.
    pub async fn list_per_provider_observed(
        &self,
        filter: &IssueFilter,
    ) -> Vec<(String, &str, Result<Vec<Issue>, IssueError>, bool)> {
        self.list_per_provider_inner(filter, false).await
    }

    /// List only accounts that can implement the requested provider-specific
    /// filters. Team and label filters are Linear-only; unrelated configured
    /// providers must not turn a valid Linear listing into an error.
    pub async fn list_per_provider_for_filter(
        &self,
        filter: &IssueFilter,
    ) -> Result<Vec<(String, &str, Result<Vec<Issue>, IssueError>)>, IssueError> {
        let linear_filter = filter.team.is_some() || !filter.labels.is_empty();
        if linear_filter
            && !self
                .inner
                .iter()
                .any(|backend| backend.inner.provider_id() == "linear")
        {
            return Err(IssueError::unsupported(
                "team and label filters require a configured Linear account",
            ));
        }
        Ok(without_dispatch(
            self.list_per_provider_inner(filter, linear_filter).await,
        ))
    }

    async fn list_per_provider_inner(
        &self,
        filter: &IssueFilter,
        linear_filter: bool,
    ) -> Vec<(String, &str, Result<Vec<Issue>, IssueError>, bool)> {
        let futures = self
            .inner
            .iter()
            .filter(|backend| !linear_filter || backend.inner.provider_id() == "linear")
            .map(|b| {
                let sent = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let metadata = (
                    b.display_account.clone(),
                    b.inner.provider_id(),
                    Arc::clone(&sent),
                );
                let account = b.account.clone();
                let unsupported_scope = (filter.team.is_some() || !filter.labels.is_empty())
                    && b.inner.provider_id() != "linear";
                let listing = async move {
                    if unsupported_scope {
                        return Err(IssueError::unsupported(
                            "team and label filters for non-Linear providers",
                        ));
                    }
                    // Keep PartialList as an error so cache refreshes never persist it as complete.
                    // A listing that lost a malformed row is no longer complete:
                    // keep the good rows but report it as partial.
                    let provider = b.inner.provider_id();
                    match b.inner.list_issues(filter).await {
                        Ok(issues) => match validate_issues(issues, &account, provider) {
                            (valid, false) => Ok(stamp_issues(valid, &account)),
                            (valid, true) if valid.is_empty() => Err(IssueError::Policy(
                                "tracker returned no issues with valid identity",
                            )),
                            (valid, true) => Err(IssueError::PartialList {
                                issues: stamp_issues(valid, &account),
                                reason: IDENTITY_REASON,
                            }),
                        },
                        Err(IssueError::PartialList { issues, reason }) => {
                            // Partial rows cross the same identity boundary as
                            // complete ones: drop any that fail validation.
                            let received = issues.len();
                            let issues = issues
                                .into_iter()
                                .filter(|issue| match validate_issue_identity(issue) {
                                    Ok(()) => true,
                                    Err(error) => {
                                        tracing::warn!(
                                            account = %account,
                                            error = %error,
                                            "partial issue identity rejected"
                                        );
                                        false
                                    }
                                })
                                .collect();

                            let (valid, _) = validate_issues(issues, &account, provider);
                            // A window that lost a row is not the full window
                            // the caller asked for.
                            let reason = if reason == LIST_LIMIT_REASON && valid.len() < received {
                                IDENTITY_REASON
                            } else {
                                reason
                            };
                            Err(IssueError::PartialList {
                                issues: stamp_issues(valid, &account),
                                reason,
                            })
                        }
                        Err(error) => Err(error),
                    }
                };
                (metadata, http::observe_dispatch(sent, listing))
            })
            .collect();
        fan_out_until(futures, FANOUT_DEADLINE)
            .await
            .into_iter()
            .map(|((account, provider, sent), result)| {
                let result = result.unwrap_or_else(Err);
                let sent = sent.load(std::sync::atomic::Ordering::Acquire);
                (account, provider, result, sent)
            })
            .collect()
    }

    /// Fetch by `"<provider>:<key>"` id. Unlike [`get_issue_ref`](Self::get_issue_ref),
    /// the returned key may differ from the requested one: a tracker that
    /// renames keys (a Linear issue moved to another team answers its old key
    /// with the new one) is followed. The provider namespace must still match.
    pub async fn get_issue(&self, id: &str) -> Result<IssueDetail, IssueError> {
        validate_control_issue_id(id)?;
        match self.backend_for_id(id) {
            Ok(Some(b)) => b.inner.get_issue(id).await.and_then(|mut detail| {
                validate_issue_identity(&detail.issue)?;
                validate_same_provider(b.inner.provider_id(), &detail.issue)?;
                detail.issue.account = Some(b.account.clone());
                Ok(detail)
            }),
            Ok(None) => Err(self.id_miss(id)),
            Err(error) => Err(error),
        }
    }

    /// Fetch through an exact ref. The ref names one stored issue, so a
    /// response for any other id (including a renamed key) is refused; the
    /// by-id [`get_issue`](Self::get_issue) is the path that follows renames.
    pub async fn get_issue_ref(&self, issue_ref: &IssueRef) -> Result<IssueDetail, IssueError> {
        validate_issue_ref(issue_ref)?;
        let backend = self.backend_for_ref(issue_ref)?;
        let mut detail = backend.inner.get_issue(&issue_ref.id).await?;
        validate_issue_identity(&detail.issue)?;
        if detail.issue.id != issue_ref.id {
            return Err(IssueError::Policy(
                "tracker returned a different issue than the ref",
            ));
        }
        detail.issue.account = Some(issue_ref.account.clone());
        Ok(detail)
    }

    /// Fetch an issue through one named account. The provider still comes from
    /// the namespaced id, while `account` disambiguates accounts of that
    /// provider.
    pub async fn get_issue_for_account(
        &self,
        id: &str,
        account: &str,
    ) -> Result<IssueDetail, IssueError> {
        validate_control_issue_id(id)?;
        let provider = issue_id_provider(id);
        self.get_issue_ref(
            &IssueRef::new(provider, account, id).map_err(|e| IssueError::Parse(e.to_string()))?,
        )
        .await
    }

    /// Resolve a Linear key through configured accounts and select it only
    /// when exactly one account can find an issue from the requested team.
    pub async fn get_issue_for_unique_team(
        &self,
        id: &str,
        team: &str,
    ) -> Result<IssueDetail, IssueError> {
        validate_control_issue_id(id)?;
        let Some((provider, _)) = id.split_once(':') else {
            return Err(IssueError::Parse("issue id must include a provider".into()));
        };
        let backends = self
            .inner
            .iter()
            .filter(|backend| backend.inner.provider_id().eq_ignore_ascii_case(provider))
            .collect::<Vec<_>>();
        if backends.len() == 1 {
            return self.get_issue(id).await;
        }
        let mut matches = Vec::new();
        let mut failed = Vec::new();
        // One team lookup per account is a network round trip: overlap them
        // under the same bound as the list and search fan-outs, but let each
        // lookup keep its own provider operation deadline instead of imposing
        // an aggregate cutoff on accounts queued behind the first four.
        let lookups = backends
            .into_iter()
            .map(|backend| {
                (
                    backend,
                    async move { backend.inner.has_team_key(team).await },
                )
            })
            .collect();
        for (backend, result) in fan_out_ordered(lookups).await {
            match result {
                Ok(true) => matches.push(backend.account.clone()),
                Ok(false) => {}
                Err(error) => failed.push((backend.account.clone(), error.to_string())),
            }
        }
        if !failed.is_empty() {
            let details = failed
                .into_iter()
                .map(|(account, error)| format!("{account}: {error}"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(IssueError::Api(format!(
                "could not determine {provider} team {team} in account(s): {details}"
            )));
        }
        match matches.len() {
            1 => self.get_issue_for_account(id, &matches[0]).await,
            0 => Err(self.id_miss(id)),
            _ => Err(IssueError::AmbiguousAccount {
                provider: provider.to_string(),
                accounts: matches,
            }),
        }
    }

    pub async fn update_issue_ref(
        &self,
        issue_ref: &IssueRef,
        patch: &IssuePatch,
    ) -> Result<Issue, IssueError> {
        validate_issue_ref(issue_ref)?;
        let backend = self.backend_for_ref(issue_ref)?;
        validate_patch_capabilities(backend.inner.caps(), patch)?;
        let issue = backend.inner.update_issue(&issue_ref.id, patch).await?;
        validate_issue_identity(&issue)?;
        if issue.id != issue_ref.id {
            return Err(IssueError::Policy(
                "tracker returned a different issue than the ref",
            ));
        }
        Ok(stamp_issue(issue, &issue_ref.account))
    }

    pub async fn add_comment_ref(
        &self,
        issue_ref: &IssueRef,
        body: &str,
    ) -> Result<(), IssueError> {
        validate_issue_ref(issue_ref)?;
        self.backend_for_ref(issue_ref)?
            .inner
            .add_comment(&issue_ref.id, body)
            .await
    }

    pub async fn attach_label_ref(
        &self,
        issue_ref: &IssueRef,
        label: &str,
    ) -> Result<(), IssueError> {
        validate_issue_ref(issue_ref)?;
        validate_label_name(label)?;
        self.backend_for_ref(issue_ref)?
            .inner
            .attach_label(&issue_ref.id, label)
            .await
    }

    pub async fn detach_label_ref(
        &self,
        issue_ref: &IssueRef,
        label: &str,
    ) -> Result<(), IssueError> {
        validate_issue_ref(issue_ref)?;
        validate_label_name(label)?;
        self.backend_for_ref(issue_ref)?
            .inner
            .detach_label(&issue_ref.id, label)
            .await
    }

    /// Create an issue only when this router has exactly one configured account.
    pub async fn create_issue(&self, draft: &IssueDraft) -> Result<Issue, IssueError> {
        match self.inner.as_slice() {
            [] => Err(IssueError::NotConfigured),
            [backend] => {
                let target = CreateTarget {
                    provider: backend.inner.provider_id().to_string(),
                    account: Some(backend.account.clone()),
                };
                self.create_issue_on(&target, draft).await
            }
            backends => Err(IssueError::AmbiguousAccount {
                provider: "any".into(),
                accounts: backends
                    .iter()
                    .map(|backend| backend.account.clone())
                    .collect(),
            }),
        }
    }

    /// Create an issue on the explicitly selected provider account. The
    /// target must resolve uniquely before the backend is called.
    pub async fn create_issue_on(
        &self,
        target: &CreateTarget,
        draft: &IssueDraft,
    ) -> Result<Issue, IssueError> {
        let prepared = prepare_issue_draft(draft)?;
        let matches: Vec<&AccountBackend> = self
            .inner
            .iter()
            .filter(|backend| {
                backend.inner.provider_id() == target.provider.as_str()
                    && target
                        .account
                        .as_ref()
                        .is_none_or(|account| backend.account.as_str() == account.as_str())
            })
            .collect();
        let backend = match matches.as_slice() {
            [backend] => *backend,
            [] if self.inner.is_empty() => return Err(IssueError::NotConfigured),
            [] => {
                return Err(IssueError::NoCreateTarget {
                    provider: target.provider.clone(),
                    account: target.account.clone(),
                });
            }
            backends => {
                return Err(IssueError::AmbiguousAccount {
                    provider: target.provider.clone(),
                    accounts: backends
                        .iter()
                        .map(|backend| backend.account.clone())
                        .collect(),
                });
            }
        };
        if backend.inner.provider_id() != "linear"
            && (prepared.parent_id.is_some() || !prepared.labels.is_empty())
        {
            return Err(IssueError::unsupported("parent or label issue creation"));
        }
        let issue = backend.inner.create_issue(&prepared).await?;
        if issue.provider != target.provider {
            return Err(IssueError::Policy(
                "tracker created the issue on a different provider",
            ));
        }
        validate_issue_identity(&issue)?;
        Ok(stamp_issue(issue, &backend.account))
    }

    /// Update by id. Follows key renames like [`get_issue`](Self::get_issue);
    /// [`update_issue_ref`](Self::update_issue_ref) stays exact.
    pub async fn update_issue(&self, id: &str, patch: &IssuePatch) -> Result<Issue, IssueError> {
        validate_control_issue_id(id)?;
        match self.backend_for_id(id) {
            Ok(Some(b)) => {
                validate_patch_capabilities(b.inner.caps(), patch)?;
                b.inner.update_issue(id, patch).await.and_then(|issue| {
                    validate_issue_identity(&issue)?;
                    validate_same_provider(b.inner.provider_id(), &issue)?;
                    Ok(stamp_issue(issue, &b.account))
                })
            }
            Ok(None) => Err(self.id_miss(id)),
            Err(error) => Err(error),
        }
    }

    /// Post a comment on the issue identified by a `"<provider>:<key>"` id.
    pub async fn add_comment(&self, id: &str, body: &str) -> Result<(), IssueError> {
        validate_control_issue_id(id)?;
        match self.backend_for_id(id) {
            Ok(Some(b)) => b.inner.add_comment(id, body).await,
            Ok(None) => Err(self.id_miss(id)),
            Err(error) => Err(error),
        }
    }

    /// Attach a label (by name) to the issue identified by its id.
    pub async fn attach_label(&self, id: &str, label: &str) -> Result<(), IssueError> {
        validate_control_issue_id(id)?;
        validate_label_name(label)?;
        match self.backend_for_id(id) {
            Ok(Some(b)) => b.inner.attach_label(id, label).await,
            Ok(None) => Err(self.id_miss(id)),
            Err(error) => Err(error),
        }
    }

    /// Remove a label (by name) from the issue identified by its id.
    pub async fn detach_label(&self, id: &str, label: &str) -> Result<(), IssueError> {
        validate_control_issue_id(id)?;
        validate_label_name(label)?;
        match self.backend_for_id(id) {
            Ok(Some(b)) => b.inner.detach_label(id, label).await,
            Ok(None) => Err(self.id_miss(id)),
            Err(error) => Err(error),
        }
    }

    /// The first configured Kaneo backend, retained for legacy single-account
    /// callers. New account-aware surfaces must use the `*_for_account` methods.
    pub fn kaneo(&self) -> Option<&kaneo::KaneoBackend> {
        self.inner.iter().find_map(|b| b.inner.as_kaneo())
    }

    /// Resolve the Kaneo backend owned by one exact configured account.
    pub fn kaneo_for_account(&self, account: &str) -> Result<&kaneo::KaneoBackend, IssueError> {
        let matches: Vec<_> = self
            .inner
            .iter()
            .filter(|b| b.account == account && b.inner.provider_id() == "kaneo")
            .collect();
        match matches.as_slice() {
            [backend] => backend.inner.as_kaneo().ok_or(IssueError::NotConfigured),
            [] => Err(IssueError::UnknownAccount {
                provider: "kaneo".into(),
                account: account.into(),
            }),
            _ => Err(IssueError::AmbiguousAccount {
                provider: "kaneo".into(),
                accounts: matches.iter().map(|b| b.account.clone()).collect(),
            }),
        }
    }

    /// List Kaneo projects from exactly the named configured account.
    pub async fn kaneo_projects_for_account(
        &self,
        account: &str,
    ) -> Result<Vec<kaneo::KaneoProjectInfo>, IssueError> {
        self.kaneo_for_account(account)?.list_projects().await
    }

    /// Read a board only when the selected account owns the selected project.
    pub async fn kaneo_board_for_account(
        &self,
        account: &str,
        project_id: &str,
    ) -> Result<Vec<kaneo::KaneoColumnInfo>, IssueError> {
        let backend = self.kaneo_for_account(account)?;
        let projects = backend.list_projects().await?;
        if !projects.iter().any(|project| project.id == project_id) {
            return Err(IssueError::Policy(
                "Kaneo project is not in the selected account",
            ));
        }
        backend.board(project_id).await
    }

    /// Create a task against an explicitly selected Kaneo account and project.
    pub async fn kaneo_create_for_account(
        &self,
        account: &str,
        project_id: &str,
        draft: &IssueDraft,
    ) -> Result<Issue, IssueError> {
        let mut prepared = prepare_issue_draft(draft)?;
        let backend = self.kaneo_for_account(account)?;
        if prepared.parent_id.is_some() || !prepared.labels.is_empty() {
            return Err(IssueError::unsupported("parent or label issue creation"));
        }
        let projects = backend.list_projects().await?;
        if !projects.iter().any(|project| project.id == project_id) {
            return Err(IssueError::Policy(
                "Kaneo project is not in the selected account",
            ));
        }
        prepared.project_id = Some(project_id.to_owned());
        let issue = backend.create_issue(&prepared).await?;
        validate_issue_identity(&issue)?;
        if issue.provider != "kaneo" || issue.project_ids.iter().all(|id| id != project_id) {
            return Err(IssueError::Policy(
                "Kaneo created a task outside the selected project",
            ));
        }
        Ok(stamp_issue(issue, account))
    }

    /// Add a comment after proving the task belongs to the selected account
    /// and project. The account-qualified issue ref prevents cross-account
    /// fallback when task ids overlap.
    pub async fn kaneo_comment_for_account(
        &self,
        account: &str,
        project_id: &str,
        task_id: &str,
        body: &str,
    ) -> Result<(), IssueError> {
        self.verify_kaneo_task(account, project_id, task_id).await?;
        let issue_ref = IssueRef::new("kaneo", account, format!("kaneo:{task_id}"))
            .map_err(|error| IssueError::Parse(error.to_string()))?;
        self.add_comment_ref(&issue_ref, body).await
    }

    /// Attach or remove a label from a task in the selected account/project.
    pub async fn kaneo_label_for_account(
        &self,
        account: &str,
        project_id: &str,
        task_id: &str,
        label: &str,
        remove: bool,
    ) -> Result<(), IssueError> {
        validate_label_name(label)?;
        self.verify_kaneo_task(account, project_id, task_id).await?;
        let issue_ref = IssueRef::new("kaneo", account, format!("kaneo:{task_id}"))
            .map_err(|error| IssueError::Parse(error.to_string()))?;
        if remove {
            self.detach_label_ref(&issue_ref, label).await
        } else {
            self.attach_label_ref(&issue_ref, label).await
        }
    }

    async fn verify_kaneo_task(
        &self,
        account: &str,
        project_id: &str,
        task_id: &str,
    ) -> Result<(), IssueError> {
        let board = self.kaneo_board_for_account(account, project_id).await?;
        kaneo_board_has_task(&board, task_id)
    }

    /// Move a task only after resolving it inside the selected account and
    /// verifying the destination project belongs to that same account.
    pub async fn kaneo_move_for_account(
        &self,
        account: &str,
        source_project: &str,
        task_id: &str,
        destination_project: &str,
        destination_status: Option<&str>,
    ) -> Result<(), IssueError> {
        let backend = self.kaneo_for_account(account)?;
        let projects = backend.list_projects().await?;
        if !projects.iter().any(|project| project.id == source_project)
            || !projects
                .iter()
                .any(|project| project.id == destination_project)
        {
            return Err(IssueError::Policy(
                "Kaneo project is not in the selected account",
            ));
        }
        // Both projects were just checked against this account's project
        // list, so read the source board directly instead of listing the
        // projects a second time.
        let board = backend.board(source_project).await?;
        kaneo_board_has_task(&board, task_id)?;
        backend
            .move_task(task_id, destination_project, destination_status)
            .await
    }

    /// Search across all accounts concurrently with bounded reads, then
    /// interleave ranked rows in configuration order with one global cap.
    pub async fn search(&self, query: &str, limit: usize) -> Result<Vec<Issue>, IssueError> {
        let futures = self
            .inner
            .iter()
            .map(|b| (b, async move { b.inner.search(query, limit).await }))
            .collect();
        let results = fan_out_until(futures, FANOUT_DEADLINE).await;
        let mut per_account = Vec::new();
        for (b, result) in results {
            let result = match result {
                Err(error) => {
                    tracing::warn!(account = %b.account, provider = b.inner.provider_id(), error = %error, "issue search account exceeded fan-out deadline");
                    continue;
                }
                Ok(result) => result,
            };
            match result {
                Ok(issues) => {
                    let (valid, _) = validate_issues(issues, &b.account, b.inner.provider_id());
                    per_account.push(stamp_issues(valid, &b.account));
                }
                Err(IssueError::PartialList { issues, reason }) => {
                    let (valid, _) = validate_issues(issues, &b.account, b.inner.provider_id());
                    let valid = stamp_issues(valid, &b.account);
                    tracing::warn!(
                        account = %b.account,
                        provider = b.inner.provider_id(),
                        partial_count = valid.len(),
                        reason,
                        "issue search is partial; retaining rows"
                    );
                    per_account.push(valid);
                }
                Err(e) => {
                    tracing::warn!(account = %b.account, provider = b.inner.provider_id(), error = %e, "issue search failed")
                }
            }
        }
        Ok(merge_fair(per_account, limit))
    }
}

fn kaneo_board_has_task(board: &[kaneo::KaneoColumnInfo], task_id: &str) -> Result<(), IssueError> {
    let task_id = format!("kaneo:{task_id}");
    if board
        .iter()
        .flat_map(|column| &column.issues)
        .any(|issue| issue.id == task_id)
    {
        Ok(())
    } else {
        Err(IssueError::Policy(
            "Kaneo task is not in the selected project",
        ))
    }
}

/// The provider namespace of an issue id: `plugin:<namespace>` for plugin
/// ids (whose namespace itself contains a colon), else the text before the
/// first `:`, else the whole (bare) id.
fn issue_id_provider(id: &str) -> &str {
    const PLUGIN: &str = "plugin:";
    if let Some(rest) = id.strip_prefix(PLUGIN)
        && let Some((namespace, _)) = rest.split_once(':')
    {
        return &id[..PLUGIN.len() + namespace.len()];
    }
    id.split_once(':').map_or(id, |(provider, _)| provider)
}

/// By-id reads follow key renames but never cross providers: the response
/// must come from the provider of the backend the id routed to.
fn validate_same_provider(provider: &str, issue: &Issue) -> Result<(), IssueError> {
    if issue.provider == provider {
        Ok(())
    } else {
        Err(IssueError::Policy(
            "tracker returned an issue from a different provider",
        ))
    }
}

fn validate_issue_ref(issue_ref: &IssueRef) -> Result<(), IssueError> {
    issue_ref
        .validate()
        .map_err(|error| IssueError::Parse(error.to_string()))?;
    validate_control_issue_id(&issue_ref.id)
}

fn validate_label_name(label: &str) -> Result<(), IssueError> {
    if label.trim().is_empty() {
        return Err(IssueError::Parse("label is empty".into()));
    }
    Ok(())
}

fn stamp_issue(mut issue: Issue, account: &str) -> Issue {
    issue.account = Some(account.to_string());
    issue
}

fn valid_account_identity(provider: &str, account: &str) -> bool {
    thegn_core::issue::IssueRef::new(provider, account, format!("{provider}:page")).is_ok()
}

/// Cut one page out of a complete legacy listing, moving the page's rows
/// rather than cloning them, and name the offset the next page starts at.
fn legacy_page(
    valid: Vec<Issue>,
    offset: usize,
    limit: usize,
) -> Result<(Vec<Issue>, Option<String>), IssueError> {
    let total = valid.len();
    if offset > total {
        return Err(IssueError::Parse(
            "legacy issue continuation is out of range".into(),
        ));
    }
    let end = offset.saturating_add(limit).min(total);
    let next_cursor = (end < total).then(|| format!("legacy-offset:{end}"));
    let page_len = end - offset;
    // Collect into a page-sized allocation: reusing the full listing's Vec
    // buffer would retain all rows' storage for a small or empty page.
    let mut page: Vec<Issue> = Vec::with_capacity(page_len);
    page.extend(valid.into_iter().skip(offset).take(page_len));
    Ok((page, next_cursor))
}

fn stamp_issues(issues: Vec<Issue>, account: &str) -> Vec<Issue> {
    issues
        .into_iter()
        .map(|issue| stamp_issue(issue, account))
        .collect()
}

/// Drop the dispatch flag for callers that only list.
fn without_dispatch<T>(rows: Vec<(String, &str, T, bool)>) -> Vec<(String, &str, T)> {
    rows.into_iter()
        .map(|(account, provider, result, _)| (account, provider, result))
        .collect()
}

async fn fan_out_until<M, T, Fut>(
    futures: Vec<(M, Fut)>,
    deadline: Duration,
) -> Vec<(M, Result<T, IssueError>)>
where
    Fut: Future<Output = T>,
{
    let deadline_at = tokio::time::Instant::now() + deadline;
    stream::iter(futures.into_iter().map(|(metadata, future)| async move {
        let result = tokio::time::timeout_at(deadline_at, future)
            .await
            .map_err(|_| IssueError::Timeout("account read exceeded fan-out deadline"));
        (metadata, result)
    }))
    .buffered(MAX_CONCURRENT_ACCOUNTS)
    .collect()
    .await
}

/// Overlap reads with the shared account bound in input order, without an
/// aggregate deadline. Callers whose backend operation already owns a
/// deadline use this so queued accounts are not cancelled by elapsed time.
async fn fan_out_ordered<M, T, Fut>(futures: Vec<(M, Fut)>) -> Vec<(M, T)>
where
    Fut: Future<Output = T>,
{
    let futures = futures
        .into_iter()
        .map(|(metadata, future)| async move { (metadata, future.await) });
    stream::iter(futures)
        .buffered(MAX_CONCURRENT_ACCOUNTS)
        .collect()
        .await
}

/// Interleave account-ranked rows fairly, retaining the first row for each
/// producing account and stable issue id. The same key from two accounts (for
/// example, two Linear workspaces both having ENG-1) is kept as two rows, each
/// stamped with its account. A zero limit means unbounded, matching provider
/// semantics.
fn merge_fair(per_account: Vec<Vec<Issue>>, limit: usize) -> Vec<Issue> {
    // The rows are owned, so move each one into the merged list: cloning them
    // would copy every title, body, and label list on each list and search.
    let mut queues: Vec<_> = per_account.into_iter().map(Vec::into_iter).collect();
    let mut seen: HashSet<(Option<String>, String)> = HashSet::new();
    let mut merged = Vec::new();
    loop {
        let mut advanced = false;
        for issues in &mut queues {
            let Some(issue) = issues.next() else {
                continue;
            };
            advanced = true;
            if seen.insert((issue.account.clone(), issue.id.clone())) {
                merged.push(issue);
                if limit > 0 && merged.len() == limit {
                    return merged;
                }
            }
        }
        if !advanced {
            return merged;
        }
    }
}

/// Keep the rows that pass [`validate_issue_identity`], warning once per
/// rejected row, so one malformed tracker row never blanks an otherwise good
/// account. Complete and partial pages share this per-row rule. Returns the
/// kept rows and whether any row was dropped; callers that cache a listing as
/// complete must treat a dropped row as a partial listing.
fn validate_issues(issues: Vec<Issue>, account: &str, provider: &str) -> (Vec<Issue>, bool) {
    let mut dropped = false;
    let valid = issues
        .into_iter()
        .filter(|issue| {
            if issue.provider != provider {
                dropped = true;
                tracing::warn!(
                    account,
                    provider,
                    returned_provider = %issue.provider,
                    "issue provider identity rejected"
                );
                return false;
            }
            match validate_issue_identity(issue) {
                Ok(()) => true,
                Err(error) => {
                    dropped = true;
                    tracing::warn!(account, provider, error = %error, "issue identity rejected");
                    false
                }
            }
        })
        .collect();
    (valid, dropped)
}

/// Validate rows at the account-page boundary, where the selected backend is
/// also authoritative for the provider namespace.
fn validate_account_page_issues(
    issues: Vec<Issue>,
    account: &str,
    provider: &str,
) -> (Vec<Issue>, bool) {
    validate_issues(issues, account, provider)
}

fn validate_patch_capabilities(caps: IssueCaps, patch: &IssuePatch) -> Result<(), IssueError> {
    let mut requested = Vec::new();
    if patch.status.is_some() {
        requested.push(("status", caps.patch_status));
    }
    if patch.title.is_some() {
        requested.push(("title", caps.patch_title));
    }
    if patch.assignee_me.is_some() {
        requested.push(("assignee_me", caps.patch_assignee_me));
    }
    if patch.priority.is_some() {
        requested.push(("priority", caps.patch_priority));
    }
    if requested.is_empty() {
        return Err(IssueError::EmptyPatch);
    }
    let unsupported: Vec<_> = requested
        .into_iter()
        .filter_map(|(field, supported)| (!supported).then_some(field))
        .collect();
    if unsupported.is_empty() {
        Ok(())
    } else {
        Err(IssueError::UnsupportedPatchFields(unsupported))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::config::IssueProviderKind;

    struct CreateBackend {
        provider: String,
        issue: Issue,
        calls: Arc<std::sync::atomic::AtomicUsize>,
        verification_status: Option<u16>,
    }

    impl IssueBackend for CreateBackend {
        fn provider_id(&self) -> &str {
            &self.provider
        }

        fn caps(&self) -> IssueCaps {
            IssueCaps::default()
        }

        fn list_issues<'a>(
            &'a self,
            _filter: &'a IssueFilter,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn get_issue<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Result<IssueDetail, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }

        fn create_issue<'a>(
            &'a self,
            _draft: &'a IssueDraft,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            let issue = self.issue.clone();
            let calls = Arc::clone(&self.calls);
            Box::pin(async move {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(issue)
            })
        }

        fn update_issue<'a>(
            &'a self,
            _id: &'a str,
            _patch: &'a IssuePatch,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }

        fn search<'a>(
            &'a self,
            _query: &'a str,
            _limit: usize,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn verify_credentials<'a>(&'a self) -> BoxFuture<'a, Result<(), IssueError>> {
            Box::pin(async move {
                match self.verification_status {
                    Some(401) => Err(IssueError::Auth("fixture 401".into())),
                    Some(403) => Err(IssueError::PermissionDenied("fixture 403".into())),
                    _ => Ok(()),
                }
            })
        }
    }

    fn create_backend(
        provider: &str,
        key: &str,
    ) -> (Box<dyn IssueBackend>, Arc<std::sync::atomic::AtomicUsize>) {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let issue = Issue {
            id: format!("{provider}:{key}"),
            number: key.into(),
            provider: provider.into(),
            title: key.into(),
            status: thegn_core::issue::IssueStatus::Todo,
            priority: thegn_core::issue::IssuePriority::Low,
            url: "https://example.com/issues/item".into(),
            ..Default::default()
        };
        (
            Box::new(CreateBackend {
                provider: provider.into(),
                issue,
                calls: Arc::clone(&calls),
                verification_status: None,
            }),
            calls,
        )
    }

    fn create_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    fn create_target(provider: &str, account: Option<&str>) -> CreateTarget {
        CreateTarget {
            provider: provider.into(),
            account: account.map(str::to_owned),
        }
    }

    fn valid_create_draft() -> IssueDraft {
        IssueDraft {
            title: "follow up".into(),
            ..Default::default()
        }
    }

    #[test]
    fn verification_routes_to_the_exact_linear_account_and_keeps_401_403_distinct() {
        let runtime = create_runtime();
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        for (account, status) in [("work-linear", 401), ("personal-linear", 403)] {
            router
                .push_backend(
                    account.into(),
                    Box::new(CreateBackend {
                        provider: "linear".into(),
                        issue: Issue::default(),
                        calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                        verification_status: Some(status),
                    }),
                )
                .unwrap();
        }

        assert!(matches!(
            runtime.block_on(router.verify_account("linear", "work-linear")),
            Err(IssueError::Auth(_))
        ));
        assert!(matches!(
            runtime.block_on(router.verify_account("linear", "personal-linear")),
            Err(IssueError::PermissionDenied(_))
        ));
        assert!(matches!(
            runtime.block_on(router.verify_account("linear", "unknown-linear")),
            Err(IssueError::UnknownAccount { .. })
        ));
    }

    #[test]
    fn create_on_targets_kaneo_even_when_linear_is_first() {
        let runtime = create_runtime();
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        let (linear, linear_calls) = create_backend("linear", "THE-1");
        let (kaneo, kaneo_calls) = create_backend("kaneo", "task-1");
        router
            .push_backend("linear-account".into(), linear)
            .unwrap();
        router.push_backend("kaneo-account".into(), kaneo).unwrap();

        let created = runtime
            .block_on(router.create_issue_on(&create_target("kaneo", None), &valid_create_draft()))
            .unwrap();

        assert_eq!(created.provider, "kaneo");
        assert_eq!(created.account.as_deref(), Some("kaneo-account"));
        assert_eq!(linear_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(kaneo_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn create_rejects_empty_title_before_provider_write() {
        let runtime = create_runtime();
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        let (backend, calls) = create_backend("linear", "THE-1");
        router
            .push_backend("linear-account".into(), backend)
            .unwrap();
        let target = create_target("linear", Some("linear-account"));

        let empty_title = IssueDraft {
            title: "  \n".into(),
            ..Default::default()
        };
        assert!(
            runtime
                .block_on(router.create_issue_on(&target, &empty_title))
                .is_err()
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn create_draft_uses_pipeline_report_text_rules_for_body() {
        let prepared = prepare_issue_draft(&IssueDraft {
            title: "title".into(),
            body: Some("line\rbreak\u{202e}\tend".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(prepared.body.as_deref(), Some("line�break� end"));
    }

    #[test]
    fn create_selects_repo_account_before_accepting_only_keyring_credentials() {
        let cfg = IssuesConfig {
            providers: vec![IssueProviderKind::Linear],
            issue_accounts: vec![
                thegn_core::config::IssueAccount {
                    name: "repo-linear".into(),
                    provider: IssueProviderKind::Linear,
                    enabled: true,
                    token: "keyring:repo-linear".into(),
                    ..Default::default()
                },
                thegn_core::config::IssueAccount {
                    name: "excluded-env".into(),
                    provider: IssueProviderKind::Linear,
                    enabled: true,
                    token: "env:TG_ISSUE_EXCLUDED_TEST".into(),
                    ..Default::default()
                },
                thegn_core::config::IssueAccount {
                    name: "excluded-file".into(),
                    provider: IssueProviderKind::Linear,
                    enabled: true,
                    token: "file:/tmp/synthetic-issue-token".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let (router, target) = IssueRouter::for_create(&cfg, None, "linear", Some("repo-linear"))
            .expect("the selected store-backed account is accepted");
        assert_eq!(target.account.as_deref(), Some("repo-linear"));
        assert_eq!(router.provider_ids(), ["linear"]);
        assert!(matches!(
            IssueRouter::for_create(&cfg, None, "linear", Some("excluded-env")),
            Err(IssueError::Policy(
                "issue creation requires a keyring credential reference; if the daemon config was edited, it may be stale: edit the config and check `thegn config validate`, then retry after the next successful reload"
            ))
        ));
        assert!(matches!(
            IssueRouter::for_create(&cfg, None, "linear", Some("excluded-file")),
            Err(IssueError::Policy(
                "issue creation requires a keyring credential reference; if the daemon config was edited, it may be stale: edit the config and check `thegn config validate`, then retry after the next successful reload"
            ))
        ));
    }

    #[test]
    fn create_rejects_an_unconfigured_keyring_reference() {
        let cfg = IssuesConfig {
            providers: vec![IssueProviderKind::Linear],
            issue_accounts: vec![thegn_core::config::IssueAccount {
                name: "blank-keyring".into(),
                provider: IssueProviderKind::Linear,
                enabled: true,
                token: "keyring:   ".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(matches!(
            IssueRouter::for_create(&cfg, None, "linear", Some("blank-keyring")),
            Err(IssueError::Policy(
                "issue creation requires a keyring credential reference; if the daemon config was edited, it may be stale: edit the config and check `thegn config validate`, then retry after the next successful reload"
            ))
        ));
    }

    #[test]
    fn non_linear_parent_and_label_creation_is_unsupported_before_write() {
        let runtime = create_runtime();
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        let (backend, calls) = create_backend("kaneo", "task-1");
        router.push_backend("work".into(), backend).unwrap();

        let result = runtime.block_on(router.create_issue_on(
            &create_target("kaneo", Some("work")),
            &IssueDraft {
                title: "follow up".into(),
                parent_id: Some("kaneo:task-parent".into()),
                ..Default::default()
            },
        ));

        assert!(matches!(
            result,
            Err(IssueError::Unsupported("parent or label issue creation"))
        ));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn create_on_two_kaneo_accounts_without_an_account_is_ambiguous_and_calls_nothing() {
        let runtime = create_runtime();
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        let (first, first_calls) = create_backend("kaneo", "task-1");
        let (second, second_calls) = create_backend("kaneo", "task-2");
        router.push_backend("personal".into(), first).unwrap();
        router.push_backend("work".into(), second).unwrap();

        let result = runtime
            .block_on(router.create_issue_on(&create_target("kaneo", None), &valid_create_draft()));

        assert!(
            matches!(result, Err(IssueError::AmbiguousAccount { provider, accounts })
            if provider == "kaneo"
                && accounts == vec!["personal".to_string(), "work".to_string()])
        );
        assert_eq!(first_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(second_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn create_on_named_account_picks_that_account_regardless_of_order() {
        let runtime = create_runtime();
        for reverse in [false, true] {
            let mut router = IssueRouter::from_config(&IssuesConfig::default());
            let (personal, personal_calls) = create_backend("kaneo", "task-personal");
            let (work, work_calls) = create_backend("kaneo", "task-work");
            let entries = if reverse {
                [("work", work), ("personal", personal)]
            } else {
                [("personal", personal), ("work", work)]
            };
            for (account, backend) in entries {
                router.push_backend(account.into(), backend).unwrap();
            }

            let created =
                runtime
                    .block_on(router.create_issue_on(
                        &create_target("kaneo", Some("work")),
                        &valid_create_draft(),
                    ))
                    .unwrap();

            assert_eq!(created.id, "kaneo:task-work");
            assert_eq!(created.account.as_deref(), Some("work"));
            assert_eq!(personal_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert_eq!(work_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn create_on_rejects_a_wrong_origin_issue() {
        let runtime = create_runtime();
        // The backend is registered as Kaneo but incorrectly returns Linear origin.
        let wrong_origin = Issue {
            provider: "linear".into(),
            id: "linear:THE-1".into(),
            number: "THE-1".into(),
            ..Default::default()
        };
        let mut wrong_router = IssueRouter::from_config(&IssuesConfig::default());
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        wrong_router
            .push_backend(
                "kaneo-account".into(),
                Box::new(CreateBackend {
                    provider: "kaneo".into(),
                    issue: wrong_origin,
                    calls,
                    verification_status: None,
                }),
            )
            .unwrap();

        assert!(matches!(
            runtime.block_on(
                wrong_router.create_issue_on(&create_target("kaneo", None), &valid_create_draft(),)
            ),
            Err(IssueError::Policy(
                "tracker created the issue on a different provider"
            ))
        ));
    }

    #[test]
    fn create_on_an_empty_router_is_not_configured() {
        let runtime = create_runtime();
        let router = IssueRouter::from_config(&IssuesConfig::default());
        assert!(matches!(
            runtime.block_on(
                router.create_issue_on(&create_target("kaneo", None), &valid_create_draft(),)
            ),
            Err(IssueError::NotConfigured)
        ));
    }

    #[test]
    fn bare_create_uses_the_only_configured_account() {
        let runtime = create_runtime();
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        let (backend, calls) = create_backend("kaneo", "task-1");
        router
            .push_backend("kaneo-account".into(), backend)
            .unwrap();

        let created = runtime
            .block_on(router.create_issue(&valid_create_draft()))
            .unwrap();

        assert_eq!(created.id, "kaneo:task-1");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn bare_create_with_two_backends_is_ambiguous() {
        let runtime = create_runtime();
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        let (linear, linear_calls) = create_backend("linear", "THE-1");
        let (kaneo, kaneo_calls) = create_backend("kaneo", "task-1");
        router
            .push_backend("linear-account".into(), linear)
            .unwrap();
        router.push_backend("kaneo-account".into(), kaneo).unwrap();

        assert!(matches!(
            runtime.block_on(router.create_issue(&valid_create_draft())),
            Err(IssueError::AmbiguousAccount { provider, accounts })
                if provider == "any"
                    && accounts == vec!["linear-account".to_string(), "kaneo-account".to_string()]
        ));
        assert_eq!(linear_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(kaneo_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn create_on_missing_target_names_provider_and_account() {
        let runtime = create_runtime();
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        let (backend, calls) = create_backend("linear", "THE-1");
        router
            .push_backend("linear-account".into(), backend)
            .unwrap();

        assert!(matches!(
            runtime.block_on(router.create_issue_on(
                &create_target("kaneo", Some("project")),
                &valid_create_draft(),
            )),
            Err(IssueError::NoCreateTarget { provider, account })
                if provider == "kaneo" && account.as_deref() == Some("project")
        ));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn create_on_missing_provider_without_account_names_provider_and_calls_nothing() {
        let runtime = create_runtime();
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        let (backend, calls) = create_backend("linear", "THE-1");
        router
            .push_backend("linear-account".into(), backend)
            .unwrap();

        let result = runtime
            .block_on(router.create_issue_on(&create_target("kaneo", None), &valid_create_draft()));

        assert!(matches!(
            result,
            Err(IssueError::NoCreateTarget { provider, account })
                if provider == "kaneo" && account.is_none()
        ));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    fn cfg_with(providers: Vec<IssueProviderKind>) -> IssuesConfig {
        IssuesConfig {
            providers,
            ..Default::default()
        }
    }

    #[test]
    fn kaneo_account_lookup_never_falls_back_to_the_first_account() {
        let config = IssuesConfig {
            issue_accounts: ["first", "second"]
                .into_iter()
                .map(|name| thegn_core::config::IssueAccount {
                    name: name.into(),
                    provider: IssueProviderKind::Kaneo,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let router = IssueRouter::from_config(&config);
        let selected = router.kaneo_for_account("second").unwrap() as *const _;
        let expected = router.inner[1].inner.as_kaneo().unwrap() as *const _;
        let first = router.inner[0].inner.as_kaneo().unwrap() as *const _;
        assert_eq!(selected, expected);
        assert_ne!(selected, first);
        assert!(matches!(
            router.kaneo_for_account("missing"),
            Err(IssueError::UnknownAccount { account, .. }) if account == "missing"
        ));
    }

    fn kaneo_account_router(account: &str) -> IssueRouter {
        IssueRouter::from_config(&IssuesConfig {
            issue_accounts: vec![thegn_core::config::IssueAccount {
                name: account.into(),
                provider: IssueProviderKind::Kaneo,
                enabled: true,
                token: "test-token".into(),
                base_url: "https://kaneo.example".into(),
                ..Default::default()
            }],
            ..Default::default()
        })
    }

    #[test]
    fn kaneo_create_validates_draft_before_provider_calls() {
        let router = kaneo_account_router("work");
        let runtime = create_runtime();
        let empty = IssueDraft {
            title: "  ".into(),
            ..Default::default()
        };
        assert!(matches!(
            runtime.block_on(router.kaneo_create_for_account("work", "project-1", &empty)),
            Err(IssueError::Parse(_))
        ));
        for draft in [
            IssueDraft {
                title: "title".into(),
                parent_id: Some("kaneo:abc".into()),
                ..Default::default()
            },
            IssueDraft {
                title: "title".into(),
                labels: vec!["bug".into()],
                ..Default::default()
            },
        ] {
            assert!(matches!(
                runtime.block_on(router.kaneo_create_for_account("work", "project-1", &draft,)),
                Err(IssueError::Unsupported("parent or label issue creation"))
            ));
        }
    }

    #[test]
    fn kaneo_label_rejects_empty_label_before_provider_calls() {
        let router = kaneo_account_router("work");
        let runtime = create_runtime();
        for label in ["", "   "] {
            let result = runtime.block_on(router.kaneo_label_for_account(
                "work",
                "project-1",
                "task-1",
                label,
                true,
            ));
            assert!(matches!(
                result,
                Err(IssueError::Parse(message)) if message == "label is empty"
            ));
        }
    }

    #[test]
    fn unconfigured_router_is_empty() {
        let r = IssueRouter::from_config(&IssuesConfig::default());
        assert!(!r.is_configured());
        assert!(r.provider_ids().is_empty());
        assert_eq!(r.provider_id(), "none");
    }

    #[test]
    fn single_provider_back_compat() {
        let cfg = IssuesConfig {
            provider: IssueProviderKind::Linear,
            ..Default::default()
        };
        let r = IssueRouter::from_config(&cfg);
        assert!(r.is_configured());
        assert_eq!(r.provider_ids(), vec!["linear"]);
    }

    #[test]
    fn builds_one_backend_per_active_provider() {
        let r = IssueRouter::from_config(&cfg_with(vec![
            IssueProviderKind::Linear,
            IssueProviderKind::Jira,
            IssueProviderKind::Github,
            IssueProviderKind::Kaneo,
        ]));
        assert_eq!(r.provider_ids(), vec!["linear", "jira", "github", "kaneo"]);
        // The representative id is the first configured provider.
        assert_eq!(r.provider_id(), "linear");
    }

    #[test]
    fn multiple_accounts_of_one_provider_each_build_a_backend() {
        use thegn_core::config::IssueAccount;
        let cfg = IssuesConfig {
            issue_accounts: vec![
                IssueAccount {
                    name: "personal".into(),
                    provider: IssueProviderKind::Linear,
                    ..Default::default()
                },
                IssueAccount {
                    name: "work".into(),
                    provider: IssueProviderKind::Linear,
                    ..Default::default()
                },
                // A disabled account is skipped.
                IssueAccount {
                    name: "old".into(),
                    provider: IssueProviderKind::Jira,
                    enabled: false,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let r = IssueRouter::from_config(&cfg);
        assert_eq!(r.provider_ids(), vec!["linear", "linear"]);
    }

    #[test]
    fn dispatch_by_id_prefix() {
        let r = IssueRouter::from_config(&cfg_with(vec![
            IssueProviderKind::Linear,
            IssueProviderKind::Jira,
            IssueProviderKind::Kaneo,
        ]));
        assert_eq!(
            r.backend_for_id("jira:PROJ-1")
                .unwrap()
                .map(|b| b.inner.provider_id()),
            Some("jira")
        );
        assert_eq!(
            r.backend_for_id("linear:ABC-9")
                .unwrap()
                .map(|b| b.inner.provider_id()),
            Some("linear")
        );
        assert_eq!(
            r.backend_for_id("kaneo:abc123")
                .unwrap()
                .map(|b| b.inner.provider_id()),
            Some("kaneo")
        );
        // An id for a provider that isn't configured routes nowhere.
        assert!(r.backend_for_id("github:42").unwrap().is_none());
        // A bare id with no prefix also routes nowhere — three backends, so
        // the single-backend fallback below does not apply.
        assert!(r.backend_for_id("nonsense").unwrap().is_none());
    }

    #[test]
    fn bare_id_routes_to_the_only_backend() {
        let r = IssueRouter::from_config(&cfg_with(vec![IssueProviderKind::Linear]));
        // `wt new --from-issue THE-72` on a single-tracker machine.
        assert_eq!(
            r.backend_for_id("THE-72")
                .unwrap()
                .map(|b| b.inner.provider_id()),
            Some("linear")
        );
        // An explicit prefix still wins outright (same backend here).
        assert_eq!(
            r.backend_for_id("linear:THE-72")
                .unwrap()
                .map(|b| b.inner.provider_id()),
            Some("linear")
        );
    }

    #[test]
    fn bare_id_with_two_backends_routes_nowhere() {
        let r = IssueRouter::from_config(&cfg_with(vec![
            IssueProviderKind::Linear,
            IssueProviderKind::Jira,
        ]));
        assert!(r.backend_for_id("THE-72").unwrap().is_none());
        // …but an explicit prefix wins over the (absent) fallback, and picks
        // the named provider rather than the first configured one.
        assert_eq!(
            r.backend_for_id("jira:THE-72")
                .unwrap()
                .map(|b| b.inner.provider_id()),
            Some("jira")
        );
    }

    #[test]
    fn single_backend_does_not_fallback_foreign_namespace() {
        let r = IssueRouter::from_config(&cfg_with(vec![IssueProviderKind::Linear]));
        assert!(r.backend_for_id("jira:PROJ-1").unwrap().is_none());
    }

    #[test]
    fn builtin_patch_capability_matrix_matches_implemented_fields() {
        let providers: Vec<(Box<dyn IssueBackend>, bool)> = vec![
            (
                Box::new(github::GitHubIssuesBackend::new(Vec::new())),
                false,
            ),
            (
                Box::new(jira::JiraBackend::new(
                    "https://example.atlassian.net".into(),
                    "user".into(),
                    "token".into(),
                    None,
                )),
                false,
            ),
            (
                Box::new(linear::LinearBackend::new("key".into(), None)),
                true,
            ),
            (
                Box::new(kaneo::KaneoBackend::new(
                    "https://kaneo.example".into(),
                    "key".into(),
                    None,
                    None,
                )),
                true,
            ),
        ];
        for (backend, supports_priority) in providers {
            let caps = backend.caps();
            assert!(caps.patch_status, "{} status", backend.provider_id());
            assert!(caps.patch_title, "{} title", backend.provider_id());
            assert!(
                !caps.patch_assignee_me,
                "{} assignee",
                backend.provider_id()
            );
            assert_eq!(
                caps.patch_priority,
                supports_priority,
                "{} priority",
                backend.provider_id()
            );
            assert!(
                validate_patch_capabilities(
                    caps,
                    &IssuePatch {
                        status: Some(thegn_core::issue::IssueStatus::Todo),
                        ..Default::default()
                    }
                )
                .is_ok()
            );
            assert!(matches!(
                validate_patch_capabilities(
                    caps,
                    &IssuePatch {
                        assignee_me: Some(true),
                        ..Default::default()
                    }
                ),
                Err(IssueError::UnsupportedPatchFields(fields))
                    if fields == vec!["assignee_me"]
            ));
        }
    }

    struct CountingBackend {
        updates: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl IssueBackend for CountingBackend {
        fn provider_id(&self) -> &str {
            "linear"
        }

        fn caps(&self) -> IssueCaps {
            IssueCaps {
                patch_status: true,
                patch_title: true,
                ..Default::default()
            }
        }

        fn list_issues<'a>(
            &'a self,
            _filter: &'a IssueFilter,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn get_issue<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Result<IssueDetail, IssueError>> {
            Box::pin(async { Err(IssueError::Api("fake get".into())) })
        }

        fn create_issue<'a>(
            &'a self,
            _draft: &'a IssueDraft,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            Box::pin(async { Err(IssueError::Api("fake create".into())) })
        }

        fn update_issue<'a>(
            &'a self,
            _id: &'a str,
            _patch: &'a IssuePatch,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            let updates = self.updates.clone();
            Box::pin(async move {
                updates.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err(IssueError::Api("fake update".into()))
            })
        }

        fn search<'a>(
            &'a self,
            _query: &'a str,
            _limit: usize,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    struct PartialListBackend;

    impl PartialListBackend {
        fn partial_issue() -> Issue {
            Issue {
                id: "linear:ABC-1".into(),
                number: "1".into(),
                provider: "linear".into(),
                title: "partial row".into(),
                status: thegn_core::issue::IssueStatus::Todo,
                priority: thegn_core::issue::IssuePriority::Low,
                url: "https://linear.app/acme/issue/ABC-1".into(),
                ..Default::default()
            }
        }
    }

    impl IssueBackend for PartialListBackend {
        fn provider_id(&self) -> &str {
            "linear"
        }

        fn caps(&self) -> IssueCaps {
            IssueCaps::default()
        }

        fn list_issues<'a>(
            &'a self,
            _filter: &'a IssueFilter,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            let issue = Self::partial_issue();
            Box::pin(async move {
                Err(IssueError::PartialList {
                    issues: vec![issue],
                    reason: "test partial page",
                })
            })
        }

        fn get_issue<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Result<IssueDetail, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }

        fn create_issue<'a>(
            &'a self,
            _draft: &'a IssueDraft,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }

        fn update_issue<'a>(
            &'a self,
            _id: &'a str,
            _patch: &'a IssuePatch,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }

        fn search<'a>(
            &'a self,
            _query: &'a str,
            _limit: usize,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            let issue = Self::partial_issue();
            Box::pin(async move {
                Err(IssueError::PartialList {
                    issues: vec![issue],
                    reason: "test partial page",
                })
            })
        }
    }

    struct BarrierBackend {
        barrier: Arc<tokio::sync::Barrier>,
        notify: Option<Arc<tokio::sync::Notify>>,
        notify_signal: bool,
        issue: Issue,
    }

    struct FixedBackend {
        id: String,
        issues: Vec<Issue>,
    }

    /// Recorded `(limit, cursor)` pairs from each page request.
    type PageCalls = Arc<std::sync::Mutex<Vec<(usize, Option<String>)>>>;

    struct NativePageBackend {
        page: IssuePage,
        calls: PageCalls,
    }

    impl IssueBackend for NativePageBackend {
        fn provider_id(&self) -> &str {
            "linear"
        }

        fn caps(&self) -> IssueCaps {
            IssueCaps::default()
        }

        fn list_issues<'a>(
            &'a self,
            _filter: &'a IssueFilter,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            Box::pin(async { Err(IssueError::unsupported("legacy listing not used")) })
        }

        fn list_issues_page<'a>(
            &'a self,
            filter: &'a IssueFilter,
            continuation: Option<&'a str>,
        ) -> BoxFuture<'a, Result<IssuePage, IssueError>> {
            self.calls
                .lock()
                .unwrap()
                .push((filter.limit, continuation.map(str::to_owned)));
            let page = self.page.clone();
            Box::pin(async move { Ok(page) })
        }

        fn get_issue<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Result<IssueDetail, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }

        fn create_issue<'a>(
            &'a self,
            _draft: &'a IssueDraft,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }

        fn update_issue<'a>(
            &'a self,
            _id: &'a str,
            _patch: &'a IssuePatch,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }

        fn search<'a>(
            &'a self,
            _query: &'a str,
            _limit: usize,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }
    }

    struct PartialRowsBackend {
        issues: Vec<Issue>,
    }

    impl IssueBackend for PartialRowsBackend {
        fn provider_id(&self) -> &str {
            "linear"
        }

        fn caps(&self) -> IssueCaps {
            IssueCaps::default()
        }

        fn list_issues<'a>(
            &'a self,
            _filter: &'a IssueFilter,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            let issues = self.issues.clone();
            Box::pin(async move {
                Err(IssueError::PartialList {
                    issues,
                    reason: "test partial page",
                })
            })
        }

        fn get_issue<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Result<IssueDetail, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }

        fn create_issue<'a>(
            &'a self,
            _draft: &'a IssueDraft,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }

        fn update_issue<'a>(
            &'a self,
            _id: &'a str,
            _patch: &'a IssuePatch,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }

        fn search<'a>(
            &'a self,
            _query: &'a str,
            _limit: usize,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }
    }

    impl IssueBackend for FixedBackend {
        fn provider_id(&self) -> &str {
            &self.id
        }

        fn caps(&self) -> IssueCaps {
            IssueCaps::default()
        }

        fn list_issues<'a>(
            &'a self,
            filter: &'a IssueFilter,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            Box::pin(async move {
                let mut issues = self.issues.clone();
                if filter.limit > 0 {
                    issues.truncate(filter.limit);
                }
                Ok(issues)
            })
        }

        fn get_issue<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Result<IssueDetail, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }

        fn create_issue<'a>(
            &'a self,
            _draft: &'a IssueDraft,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }

        fn update_issue<'a>(
            &'a self,
            _id: &'a str,
            _patch: &'a IssuePatch,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }

        fn search<'a>(
            &'a self,
            _query: &'a str,
            limit: usize,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            Box::pin(async move {
                let mut issues = self.issues.clone();
                if limit > 0 {
                    issues.truncate(limit);
                }
                Ok(issues)
            })
        }
    }

    fn fixed_issue(id: &str) -> Issue {
        Issue {
            id: format!("linear:{id}"),
            number: id.into(),
            provider: "linear".into(),
            title: id.into(),
            status: thegn_core::issue::IssueStatus::Todo,
            priority: thegn_core::issue::IssuePriority::Low,
            url: format!("https://linear.app/acme/issue/{id}"),
            ..Default::default()
        }
    }

    fn fixed_router(accounts: Vec<(&str, Vec<Issue>)>) -> IssueRouter {
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        for (account, issues) in accounts {
            router
                .push_backend(
                    account.into(),
                    Box::new(FixedBackend {
                        id: "linear".into(),
                        issues,
                    }),
                )
                .unwrap();
        }
        router
    }

    #[test]
    fn account_pages_keep_same_provider_accounts_distinct_and_page_legacy_lists() {
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        for (account, label, issues) in [
            (
                "workspace-a",
                "Workspace A",
                vec![fixed_issue("shared"), fixed_issue("a-only")],
            ),
            (
                "workspace-b",
                "Workspace B",
                vec![fixed_issue("shared"), fixed_issue("b-only")],
            ),
        ] {
            router
                .push_backend_with_display_account(
                    account.into(),
                    label.into(),
                    Box::new(FixedBackend {
                        id: "linear".into(),
                        issues,
                    }),
                )
                .unwrap();
        }
        let accounts = router.list_accounts();
        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[0].provider, "linear");
        assert_eq!(accounts[0].account, "workspace-a");
        assert_eq!(accounts[0].display_account, "Workspace A");
        assert_eq!(accounts[1].account, "workspace-b");

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let first = runtime
            .block_on(router.list_account_page(&accounts[1], &IssueFilter::default(), 1, None))
            .unwrap();
        assert_eq!(first.issues.len(), 1);
        assert_eq!(first.issues[0].id, "linear:shared");
        assert_eq!(first.issues[0].account.as_deref(), Some("workspace-b"));
        let second = runtime
            .block_on(router.list_account_page(
                &accounts[1],
                &IssueFilter::default(),
                1,
                first.next_cursor.as_deref(),
            ))
            .unwrap();
        assert_eq!(second.issues[0].id, "linear:b-only");
        assert_eq!(second.next_cursor, None);
    }

    #[test]
    fn account_page_reads_keep_input_order_when_completions_interleave() {
        let router = ordering_router();
        let accounts = router.list_accounts();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let filter = IssueFilter::default();
        let pages = runtime
            .block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(2), async {
                    tokio::join!(
                        router.list_account_page(&accounts[0], &filter, 10, None,),
                        router.list_account_page(&accounts[1], &filter, 10, None,),
                    )
                })
                .await
            })
            .expect("the later account must finish first and release account A");
        let first = pages.0.unwrap();
        let second = pages.1.unwrap();
        assert_eq!(first.issues[0].account.as_deref(), Some("A"));
        assert_eq!(second.issues[0].account.as_deref(), Some("B"));
    }

    #[test]
    fn account_page_rejects_unknown_identity_and_unsupported_account_scope() {
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        router
            .push_backend(
                "jira-account".into(),
                Box::new(FixedBackend {
                    id: "jira".into(),
                    issues: vec![Issue {
                        id: "jira:ONE-1".into(),
                        number: "ONE-1".into(),
                        provider: "jira".into(),
                        url: "https://example.com/ONE-1".into(),
                        ..Default::default()
                    }],
                }),
            )
            .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut identity = router.list_accounts().remove(0);
        identity.account = "missing-account".into();
        assert!(matches!(
            runtime
                .block_on(router.list_account_page(&identity, &IssueFilter::default(), 5, None,)),
            Err(IssueError::UnknownAccount { .. })
        ));

        let identity = router.list_accounts().remove(0);
        assert!(matches!(
            runtime.block_on(router.list_account_page(
                &identity,
                &IssueFilter {
                    team: Some("TEAM".into()),
                    ..Default::default()
                },
                5,
                None,
            )),
            Err(IssueError::Unsupported(
                "team and label filters for non-Linear providers"
            ))
        ));
    }

    #[test]
    fn account_pages_reject_ambiguous_and_invalid_account_keys() {
        let mut duplicates = IssueRouter::from_config(&IssuesConfig::default());
        for _ in 0..2 {
            duplicates
                .push_backend(
                    "same-account".into(),
                    Box::new(FixedBackend {
                        id: "linear".into(),
                        issues: vec![fixed_issue("THE-1")],
                    }),
                )
                .unwrap();
        }
        assert!(duplicates.list_accounts().is_empty());
        let duplicate_identity = IssueAccountIdentity {
            provider: "linear".into(),
            account: "same-account".into(),
            display_account: "Same account".into(),
        };

        let mut invalid = IssueRouter::from_config(&IssuesConfig::default());
        invalid
            .push_backend(
                "account with whitespace".into(),
                Box::new(FixedBackend {
                    id: "linear".into(),
                    issues: vec![fixed_issue("THE-1")],
                }),
            )
            .unwrap();
        assert!(invalid.list_accounts().is_empty());
        let invalid_identity = IssueAccountIdentity {
            provider: "linear".into(),
            account: "account with whitespace".into(),
            display_account: "Invalid".into(),
        };

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert!(matches!(
            runtime.block_on(duplicates.list_account_page(
                &duplicate_identity,
                &IssueFilter::default(),
                1,
                None,
            )),
            Err(IssueError::AmbiguousAccount { .. })
        ));
        assert!(matches!(
            runtime.block_on(invalid.list_account_page(
                &invalid_identity,
                &IssueFilter::default(),
                1,
                None,
            )),
            Err(IssueError::Parse(_))
        ));
    }

    #[test]
    fn account_pages_reject_scope_unsupported_by_the_selected_provider() {
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        for (account, provider) in [("github-account", "github"), ("jira-account", "jira")] {
            router
                .push_backend(
                    account.into(),
                    Box::new(FixedBackend {
                        id: provider.into(),
                        issues: vec![],
                    }),
                )
                .unwrap();
        }
        let accounts = router.list_accounts();
        let github = accounts
            .iter()
            .find(|account| account.provider == "github")
            .unwrap();
        let jira = accounts
            .iter()
            .find(|account| account.provider == "jira")
            .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert!(matches!(
            runtime.block_on(router.list_account_page(
                github,
                &IssueFilter {
                    query: Some("sandbox".into()),
                    ..Default::default()
                },
                1,
                None,
            )),
            Err(IssueError::Unsupported(_))
        ));
        assert!(matches!(
            runtime.block_on(router.list_account_page(
                jira,
                &IssueFilter {
                    project_id: Some("PROJ".into()),
                    ..Default::default()
                },
                1,
                None,
            )),
            Err(IssueError::Unsupported(_))
        ));
    }

    #[test]
    fn account_pages_reject_kaneo_filters_the_provider_cannot_apply() {
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        router
            .push_backend(
                "kaneo-account".into(),
                Box::new(FixedBackend {
                    id: "kaneo".into(),
                    issues: Vec::new(),
                }),
            )
            .unwrap();
        let identity = router.list_accounts().remove(0);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for filter in [
            IssueFilter {
                query: Some("sandbox".into()),
                ..Default::default()
            },
            IssueFilter {
                project_id: Some("project-1".into()),
                ..Default::default()
            },
            IssueFilter {
                repo: Some("owner/repo".into()),
                ..Default::default()
            },
        ] {
            assert!(matches!(
                runtime.block_on(router.list_account_page(&identity, &filter, 1, None)),
                Err(IssueError::Unsupported(_))
            ));
        }
    }

    #[test]
    fn account_page_preserves_partial_legacy_rows_and_checks_native_page_size() {
        let mut legacy = IssueRouter::from_config(&IssuesConfig::default());
        legacy
            .push_backend(
                "partial-account".into(),
                Box::new(PartialRowsBackend {
                    issues: (1..=100)
                        .map(|n| fixed_issue(&format!("THE-{n}")))
                        .collect(),
                }),
            )
            .unwrap();
        let legacy_identity = legacy.list_accounts().remove(0);

        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut native = IssueRouter::from_config(&IssuesConfig::default());
        native
            .push_backend(
                "native-account".into(),
                Box::new(NativePageBackend {
                    page: IssuePage {
                        issues: vec![fixed_issue("THE-1")],
                        next_cursor: Some("next".into()),
                    },
                    calls: calls.clone(),
                }),
            )
            .unwrap();
        let native_identity = native.list_accounts().remove(0);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let partial = runtime.block_on(legacy.list_account_page(
            &legacy_identity,
            &IssueFilter::default(),
            1,
            Some("legacy-offset:2"),
        ));
        assert!(matches!(
            partial,
            Err(IssueError::PartialList { issues, reason: "test partial page" })
                if issues.len() == 100
                    && issues[0].number == "THE-1"
                    && issues[99].number == "THE-100"
        ));

        let page = runtime
            .block_on(native.list_account_page(
                &native_identity,
                &IssueFilter::default(),
                1,
                Some("incoming"),
            ))
            .unwrap();
        assert_eq!(page.issues.len(), 1);
        assert_eq!(page.next_cursor.as_deref(), Some("next"));
        assert_eq!(*calls.lock().unwrap(), vec![(1, Some("incoming".into()))]);

        let mut oversized = IssueRouter::from_config(&IssuesConfig::default());
        oversized
            .push_backend(
                "oversized-account".into(),
                Box::new(NativePageBackend {
                    page: IssuePage {
                        issues: vec![fixed_issue("THE-1"), fixed_issue("THE-2")],
                        next_cursor: Some("next".into()),
                    },
                    calls: Arc::new(std::sync::Mutex::new(Vec::new())),
                }),
            )
            .unwrap();
        let oversized_identity = oversized.list_accounts().remove(0);
        assert!(matches!(
            runtime.block_on(oversized.list_account_page(
                &oversized_identity,
                &IssueFilter::default(),
                1,
                None,
            )),
            Err(IssueError::Policy(
                "issue provider exceeded requested page limit"
            ))
        ));
    }

    #[test]
    fn legacy_account_page_preserves_typed_provider_failures() {
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        router
            .push_backend("partial-account".into(), Box::new(PartialListBackend))
            .unwrap();
        let identity = router.list_accounts().remove(0);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert!(matches!(
            runtime.block_on(router.list_account_page(
                &identity,
                &IssueFilter::default(),
                10,
                None,
            )),
            Err(IssueError::PartialList { issues, .. })
                if issues.len() == 1
                    && issues[0].account.as_deref() == Some("partial-account")
        ));
    }

    impl IssueBackend for BarrierBackend {
        fn provider_id(&self) -> &str {
            "linear"
        }

        fn caps(&self) -> IssueCaps {
            IssueCaps::default()
        }

        fn list_issues<'a>(
            &'a self,
            _filter: &'a IssueFilter,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            Box::pin(async move {
                if let Some(notify) = &self.notify {
                    if self.notify_signal {
                        notify.notify_one();
                    } else {
                        notify.notified().await;
                    }
                } else {
                    self.barrier.wait().await;
                }
                Ok(vec![self.issue.clone()])
            })
        }

        fn get_issue<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Result<IssueDetail, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }

        fn create_issue<'a>(
            &'a self,
            _draft: &'a IssueDraft,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }

        fn update_issue<'a>(
            &'a self,
            _id: &'a str,
            _patch: &'a IssuePatch,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }

        fn search<'a>(
            &'a self,
            _query: &'a str,
            _limit: usize,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            Box::pin(async move {
                self.barrier.wait().await;
                Ok(vec![self.issue.clone()])
            })
        }

        fn has_team_key<'a>(&'a self, _key: &'a str) -> BoxFuture<'a, Result<bool, IssueError>> {
            Box::pin(async move {
                self.barrier.wait().await;
                Ok(self.issue.title == "A")
            })
        }
    }

    fn barrier_router(barrier: Arc<tokio::sync::Barrier>) -> IssueRouter {
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        for (account, suffix) in [("A", "1"), ("B", "2")] {
            let issue = Issue {
                id: format!("linear:ABC-{suffix}"),
                number: suffix.into(),
                provider: "linear".into(),
                title: account.into(),
                status: thegn_core::issue::IssueStatus::Todo,
                priority: thegn_core::issue::IssuePriority::Low,
                url: format!("https://linear.app/acme/issue/ABC-{suffix}"),
                ..Default::default()
            };
            router
                .push_backend(
                    account.into(),
                    Box::new(BarrierBackend {
                        barrier: barrier.clone(),
                        notify: None,
                        notify_signal: false,
                        issue,
                    }),
                )
                .unwrap();
        }
        router
    }

    fn ordering_router() -> IssueRouter {
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        let notify = Arc::new(tokio::sync::Notify::new());
        for (account, suffix, notify_signal) in [("A", "1", false), ("B", "2", true)] {
            let issue = Issue {
                id: format!("linear:ABC-{suffix}"),
                number: suffix.into(),
                provider: "linear".into(),
                title: account.into(),
                status: thegn_core::issue::IssueStatus::Todo,
                priority: thegn_core::issue::IssuePriority::Low,
                url: format!("https://linear.app/acme/issue/ABC-{suffix}"),
                ..Default::default()
            };
            router
                .push_backend(
                    account.into(),
                    Box::new(BarrierBackend {
                        barrier: Arc::new(tokio::sync::Barrier::new(1)),
                        notify: Some(notify.clone()),
                        notify_signal,
                        issue,
                    }),
                )
                .unwrap();
        }
        router
    }

    #[test]
    fn fan_out_futures_are_send() {
        fn assert_send<T: Send>(_: &T) {}

        let router = barrier_router(Arc::new(tokio::sync::Barrier::new(2)));
        let filter = IssueFilter::default();
        assert_send(&router.list_per_provider(&filter));
        assert_send(&router.list_issues(&filter));
        assert_send(&router.search("query", 10));
    }

    #[test]
    fn team_filter_skips_non_linear_accounts_but_keeps_linear_results() {
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        for (account, provider, number) in
            [("linear", "linear", "THE-1"), ("jira", "jira", "AGE-1")]
        {
            let issue = Issue {
                id: format!("{provider}:{number}"),
                number: number.into(),
                provider: provider.into(),
                url: format!("https://example.com/{number}"),
                ..Default::default()
            };
            router
                .push_backend(
                    account.into(),
                    Box::new(FixedBackend {
                        id: provider.into(),
                        issues: vec![issue],
                    }),
                )
                .unwrap();
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let listed = runtime
            .block_on(router.list_per_provider_for_filter(&IssueFilter {
                team: Some("THE".into()),
                ..Default::default()
            }))
            .unwrap();

        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].1, "linear");
        assert_eq!(listed[0].2.as_ref().unwrap()[0].number, "THE-1");

        let mut jira_only = IssueRouter::from_config(&IssuesConfig::default());
        jira_only
            .push_backend(
                "jira".into(),
                Box::new(FixedBackend {
                    id: "jira".into(),
                    issues: Vec::new(),
                }),
            )
            .unwrap();
        assert!(matches!(
            runtime.block_on(jira_only.list_per_provider_for_filter(&IssueFilter {
                team: Some("THE".into()),
                ..Default::default()
            })),
            Err(IssueError::Unsupported(_))
        ));
    }

    #[test]
    fn list_fanout_runs_concurrently_and_per_provider_keeps_config_order() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let filter = IssueFilter::default();
        let list_router = barrier_router(Arc::new(tokio::sync::Barrier::new(2)));
        let listed = runtime.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                list_router.list_issues(&filter),
            )
            .await
        });
        assert!(
            listed.is_ok(),
            "list calls must overlap to release the barrier"
        );
        assert_eq!(listed.unwrap().unwrap().len(), 2);

        let provider_router = barrier_router(Arc::new(tokio::sync::Barrier::new(2)));
        let providers = runtime.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                provider_router.list_per_provider(&filter),
            )
            .await
        });
        assert!(
            providers.is_ok(),
            "per-provider calls must overlap to release the barrier"
        );
        assert_eq!(providers.unwrap().len(), 2);
    }

    #[test]
    fn per_provider_results_keep_config_order_when_a_later_account_finishes_first() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let router = ordering_router();
        let providers = runtime.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                router.list_per_provider(&IssueFilter::default()),
            )
            .await
        });
        assert!(
            providers.is_ok(),
            "the later account must run to release the first account"
        );
        let providers = providers.unwrap();
        assert_eq!(providers[0].0, "A");
        assert_eq!(providers[1].0, "B");
    }

    #[test]
    fn search_fanout_runs_concurrently() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let router = barrier_router(Arc::new(tokio::sync::Barrier::new(2)));
        let searched = runtime.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                router.search("query", 10),
            )
            .await
        });
        assert!(
            searched.is_ok(),
            "search calls must overlap to release the barrier"
        );
        assert_eq!(searched.unwrap().unwrap().len(), 2);
    }

    /// Serial team lookups never release a two-party barrier: the first
    /// account would wait for a second lookup that has not started.
    #[test]
    fn unique_team_lookups_run_concurrently() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let router = barrier_router(Arc::new(tokio::sync::Barrier::new(2)));
        let resolved = runtime.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                router.get_issue_for_unique_team("linear:ABC-1", "ABC"),
            )
            .await
        });
        assert!(
            resolved.is_ok(),
            "team lookups must overlap to release the barrier"
        );
        // Only account A reports the team, so the read reaches A's backend,
        // whose fixture `get_issue` answers with this marker error.
        assert!(matches!(
            resolved.unwrap(),
            Err(IssueError::Api(message)) if message == "not used"
        ));
    }

    /// The merge owns its rows, so each kept row must be the same allocation
    /// the account produced, not a copy of it.
    #[test]
    fn merge_fair_moves_rows_instead_of_cloning_them() {
        let mut first = fixed_issue("ABC-1");
        first.account = Some("a".into());
        let mut second = fixed_issue("ABC-2");
        second.account = Some("b".into());
        let pointers = [first.title.as_ptr(), second.title.as_ptr()];
        let merged = merge_fair(vec![vec![first], vec![second]], 0);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].title.as_ptr(), pointers[0]);
        assert_eq!(merged[1].title.as_ptr(), pointers[1]);
    }

    /// A legacy page is cut out of an owned listing: its rows are moved, and
    /// the offsets, cursor, and range check stay as they were.
    #[test]
    fn legacy_page_moves_rows_and_keeps_offsets() {
        let rows: Vec<Issue> = ["ABC-1", "ABC-2", "ABC-3"]
            .into_iter()
            .map(fixed_issue)
            .collect();
        let second_title = rows[1].title.as_ptr();
        let (page, next) = legacy_page(rows.clone(), 0, 2).unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(next.as_deref(), Some("legacy-offset:2"));
        let (page, next) = legacy_page(rows.clone(), 3, 2).unwrap();
        assert!(page.is_empty());
        assert_eq!(next, None);
        assert!(matches!(
            legacy_page(rows.clone(), 4, 2),
            Err(IssueError::Parse(_))
        ));
        let (page, next) = legacy_page(rows, 1, usize::MAX).unwrap();
        assert_eq!(next, None);
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].title.as_ptr(), second_title);
    }

    #[test]
    fn legacy_page_releases_full_list_capacity() {
        let rows: Vec<Issue> = (0..2000)
            .map(|index| fixed_issue(&format!("ABC-{index}")))
            .collect();
        let (page, next) = legacy_page(rows, 1999, 1).unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(next, None);
        assert!(
            page.capacity() <= 1,
            "one-row page retained full-list capacity: {}",
            page.capacity()
        );

        let rows: Vec<Issue> = (0..2000)
            .map(|index| fixed_issue(&format!("ABC-{index}")))
            .collect();
        let (page, next) = legacy_page(rows, 2000, 1).unwrap();
        assert!(page.is_empty());
        assert_eq!(next, None);
        assert_eq!(page.capacity(), 0);
    }

    #[test]
    fn search_caps_dedups_and_interleaves_accounts() {
        let router = fixed_router(vec![
            (
                "A",
                vec![
                    fixed_issue("a1"),
                    fixed_issue("a2"),
                    fixed_issue("a3"),
                    fixed_issue("dup"),
                ],
            ),
            ("B", vec![fixed_issue("b1"), fixed_issue("dup")]),
        ]);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let capped = runtime.block_on(router.search("q", 3)).unwrap();
        assert_eq!(
            capped
                .iter()
                .map(|issue| issue.number.as_str())
                .collect::<Vec<_>>(),
            vec!["a1", "b1", "a2"]
        );
        let unbounded = runtime.block_on(router.search("q", 0)).unwrap();
        assert_eq!(unbounded.len(), 6);
        assert_eq!(
            unbounded
                .iter()
                .filter(|issue| issue.number == "dup")
                .count(),
            2
        );
        assert_eq!(
            unbounded
                .iter()
                .filter(|issue| issue.number == "dup")
                .map(|issue| issue.account.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("B"), Some("A")]
        );
    }

    #[test]
    fn list_issues_applies_one_final_cap() {
        let router = fixed_router(vec![
            (
                "A",
                vec![fixed_issue("a1"), fixed_issue("a2"), fixed_issue("a3")],
            ),
            (
                "B",
                vec![fixed_issue("b1"), fixed_issue("b2"), fixed_issue("b3")],
            ),
        ]);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let issues = runtime
            .block_on(router.list_issues(&IssueFilter::my_open(2)))
            .unwrap();
        assert_eq!(issues.len(), 2);
    }

    #[test]
    fn account_key_list_keeps_same_key_from_two_accounts() {
        let router = fixed_router(vec![
            ("work", vec![fixed_issue("ENG-1"), fixed_issue("ENG-2")]),
            ("home", vec![fixed_issue("ENG-1")]),
        ]);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let issues = runtime
            .block_on(router.list_issues(&IssueFilter {
                limit: 0,
                ..IssueFilter::default()
            }))
            .unwrap();

        assert_eq!(
            issues
                .iter()
                .map(|issue| (issue.account.as_deref(), issue.number.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (Some("work"), "ENG-1"),
                (Some("home"), "ENG-1"),
                (Some("work"), "ENG-2"),
            ]
        );
    }

    #[test]
    fn account_key_search_keeps_same_key_from_two_accounts() {
        let router = fixed_router(vec![
            ("work", vec![fixed_issue("ENG-1"), fixed_issue("ENG-2")]),
            ("home", vec![fixed_issue("ENG-1")]),
        ]);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let issues = runtime.block_on(router.search("q", 0)).unwrap();

        assert_eq!(
            issues
                .iter()
                .map(|issue| (issue.account.as_deref(), issue.number.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (Some("work"), "ENG-1"),
                (Some("home"), "ENG-1"),
                (Some("work"), "ENG-2"),
            ]
        );
    }

    #[test]
    fn account_key_repeat_within_one_account_is_still_collapsed() {
        // Positive control: this also passes before the account-aware dedup fix.
        let router = fixed_router(vec![(
            "work",
            vec![
                fixed_issue("ENG-1"),
                fixed_issue("ENG-1"),
                fixed_issue("ENG-2"),
            ],
        )]);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let issues = runtime
            .block_on(router.list_issues(&IssueFilter {
                limit: 0,
                ..IssueFilter::default()
            }))
            .unwrap();

        assert_eq!(
            issues
                .iter()
                .map(|issue| issue.number.as_str())
                .collect::<Vec<_>>(),
            vec!["ENG-1", "ENG-2"]
        );
    }

    #[test]
    fn account_key_limit_counts_both_accounts_rows() {
        let router = fixed_router(vec![
            ("work", vec![fixed_issue("ENG-1"), fixed_issue("ENG-2")]),
            ("home", vec![fixed_issue("ENG-1")]),
        ]);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let issues = runtime
            .block_on(router.list_issues(&IssueFilter {
                limit: 2,
                ..IssueFilter::default()
            }))
            .unwrap();

        assert_eq!(
            issues
                .iter()
                .map(|issue| (issue.account.as_deref(), issue.number.as_str()))
                .collect::<Vec<_>>(),
            vec![(Some("work"), "ENG-1"), (Some("home"), "ENG-1")]
        );
    }

    #[test]
    fn limit_exactly_equal_to_available_rows_and_single_account_keep_order() {
        let two_accounts = fixed_router(vec![
            (
                "A",
                vec![fixed_issue("a1"), fixed_issue("a2"), fixed_issue("a3")],
            ),
            (
                "B",
                vec![fixed_issue("b1"), fixed_issue("b2"), fixed_issue("b3")],
            ),
        ]);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let all = runtime.block_on(two_accounts.search("q", 6)).unwrap();
        assert_eq!(all.len(), 6);
        assert_eq!(
            all.iter()
                .map(|issue| issue.number.as_str())
                .collect::<Vec<_>>(),
            vec!["a1", "b1", "a2", "b2", "a3", "b3"]
        );

        let one_account = fixed_router(vec![(
            "A",
            vec![fixed_issue("a1"), fixed_issue("a2"), fixed_issue("a3")],
        )]);
        let ordered = runtime.block_on(one_account.search("q", 3)).unwrap();
        assert_eq!(
            ordered
                .iter()
                .map(|issue| issue.number.as_str())
                .collect::<Vec<_>>(),
            vec!["a1", "a2", "a3"]
        );
    }

    #[test]
    fn hung_account_is_reported_as_timeout_without_blocking_healthy_ones() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let healthy: BoxFuture<'static, usize> = Box::pin(async { 7 });
        let hung: BoxFuture<'static, usize> = Box::pin(std::future::pending());
        let results = runtime.block_on(async {
            tokio::time::timeout(
                Duration::from_secs(2),
                fan_out_until(vec![("A", healthy), ("B", hung)], Duration::from_millis(50)),
            )
            .await
        });
        let results = results.expect("fan-out deadline must bound the hung account");
        assert_eq!(results[0].0, "A");
        assert!(matches!(&results[0].1, Ok(7)));
        assert_eq!(results[1].0, "B");
        assert!(matches!(&results[1].1, Err(IssueError::Timeout(_))));
    }

    #[test]
    fn providers_without_page_support_return_typed_unsupported() {
        let backend = FixedBackend {
            id: "fixed".into(),
            issues: vec![fixed_issue("one")],
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert!(matches!(
            runtime.block_on(backend.list_issues_page(&IssueFilter::default(), None)),
            Err(IssueError::Unsupported("issue list pagination"))
        ));
    }

    #[test]
    fn best_effort_listing_retains_partial_rows_while_per_provider_keeps_error() {
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        router
            .push_backend("partial".into(), Box::new(PartialListBackend))
            .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let issues = runtime
            .block_on(router.list_issues(&IssueFilter::default()))
            .unwrap();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].title, "partial row");
        assert_eq!(issues[0].account.as_deref(), Some("partial"));
        let per_provider = runtime.block_on(router.list_per_provider(&IssueFilter::default()));
        assert!(matches!(
            &per_provider[0].2,
            Err(IssueError::PartialList { issues, .. })
                if issues.len() == 1 && issues[0].account.as_deref() == Some("partial")
        ));
    }

    #[test]
    fn best_effort_search_retains_partial_rows() {
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        router
            .push_backend("partial".into(), Box::new(PartialListBackend))
            .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let issues = runtime.block_on(router.search("partial", 10)).unwrap();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].title, "partial row");
        assert_eq!(issues[0].account.as_deref(), Some("partial"));
    }

    /// A partial page holding one valid row and one whose id and provider
    /// namespaces disagree.
    struct MixedPartialBackend {
        reason: &'static str,
    }

    impl IssueBackend for MixedPartialBackend {
        fn provider_id(&self) -> &str {
            "linear"
        }
        fn caps(&self) -> IssueCaps {
            IssueCaps::default()
        }
        fn list_issues<'a>(
            &'a self,
            _filter: &'a IssueFilter,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            let valid = PartialListBackend::partial_issue();
            let invalid = Issue {
                id: "github:owner/repo#2".into(),
                ..PartialListBackend::partial_issue()
            };
            let reason = self.reason;
            Box::pin(async move {
                Err(IssueError::PartialList {
                    issues: vec![valid, invalid],
                    reason,
                })
            })
        }
        fn get_issue<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Result<IssueDetail, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }
        fn create_issue<'a>(
            &'a self,
            _draft: &'a IssueDraft,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }
        fn update_issue<'a>(
            &'a self,
            _id: &'a str,
            _patch: &'a IssuePatch,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }
        fn search<'a>(
            &'a self,
            _query: &'a str,
            _limit: usize,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    /// `list_per_provider` feeds `thegn issue list`, which prints partial rows
    /// directly. Router validation also keeps malformed rows out of the
    /// hydrator's shared-ID calculation; the hydrator separately validates
    /// rows before persistence. Drop malformed rows here but preserve the
    /// partial result.
    #[test]
    fn per_provider_partial_rows_are_identity_validated() {
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        router
            .push_backend(
                "partial".into(),
                Box::new(MixedPartialBackend {
                    reason: "test partial page",
                }),
            )
            .unwrap();
        let runtime = create_runtime();
        let per_provider = runtime.block_on(router.list_per_provider(&IssueFilter::default()));
        match &per_provider[0].2 {
            Err(IssueError::PartialList { issues, .. }) => {
                let ids: Vec<&str> = issues.iter().map(|i| i.id.as_str()).collect();
                assert_eq!(ids, ["linear:ABC-1"]);
            }
            other => panic!("expected PartialList, got {other:?}"),
        }
        let best_effort = runtime
            .block_on(router.list_issues(&IssueFilter::default()))
            .unwrap();
        assert_eq!(best_effort.len(), 1);
    }

    /// The cache refresh stores a caller-limited window as complete, so a
    /// window that lost a malformed row must not keep that reason.
    #[test]
    fn a_caller_limited_window_with_a_bad_row_reports_the_bad_row() {
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        router
            .push_backend(
                "partial".into(),
                Box::new(MixedPartialBackend {
                    reason: LIST_LIMIT_REASON,
                }),
            )
            .unwrap();
        let runtime = create_runtime();
        let per_provider = runtime.block_on(router.list_per_provider(&IssueFilter::default()));
        let Err(IssueError::PartialList { issues, reason }) = &per_provider[0].2 else {
            panic!("expected a partial listing, got {:?}", per_provider[0].2);
        };
        assert_eq!(issues.len(), 1);
        assert_eq!(*reason, IDENTITY_REASON);
    }

    /// A by-id comment/label on an id that names no configured tracker must
    /// not claim "no issue provider configured" when one is configured.
    #[test]
    fn by_id_comment_and_label_misses_name_the_configured_trackers() {
        let router = fixed_router(vec![("work", Vec::new())]);
        let runtime = create_runtime();
        let id = "github:owner/repo#1";
        let results = runtime.block_on(async {
            [
                router.add_comment(id, "hi").await,
                router.attach_label(id, "bug").await,
                router.detach_label(id, "bug").await,
            ]
        });
        for result in results {
            match result {
                Err(IssueError::Api(message)) => {
                    assert!(message.contains("configured: linear"), "{message}");
                }
                other => panic!("expected an id-miss Api error, got {other:?}"),
            }
        }
        let empty = IssueRouter::from_config(&IssuesConfig::default());
        assert!(matches!(
            runtime.block_on(empty.add_comment(id, "hi")),
            Err(IssueError::NotConfigured)
        ));
    }

    /// A plugin id's provider is `plugin:<namespace>`, not `plugin`: fetching
    /// it through a named account must reach that plugin backend.
    #[test]
    fn get_issue_for_account_routes_plugin_ids_to_the_plugin_backend() {
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        router
            .push_backend(
                "demo".into(),
                Box::new(PluginMarker {
                    id: "plugin:demo".into(),
                }),
            )
            .unwrap();
        let runtime = create_runtime();
        let result = runtime.block_on(router.get_issue_for_account("plugin:demo:key-1", "demo"));
        assert!(
            matches!(&result, Err(IssueError::Api(message)) if message == "marker"),
            "{result:?}"
        );
        assert_eq!(issue_id_provider("plugin:demo:a:b"), "plugin:demo");
        assert_eq!(issue_id_provider("linear:THE-1"), "linear");
        assert_eq!(issue_id_provider("THE-1"), "THE-1");
    }

    struct PluginMarker {
        id: String,
    }

    impl IssueBackend for PluginMarker {
        fn provider_id(&self) -> &str {
            &self.id
        }
        fn caps(&self) -> IssueCaps {
            IssueCaps::default()
        }
        fn list_issues<'a>(
            &'a self,
            _f: &'a IssueFilter,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn get_issue<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Result<IssueDetail, IssueError>> {
            Box::pin(async { Err(IssueError::Api("marker".into())) })
        }
        fn create_issue<'a>(
            &'a self,
            _d: &'a IssueDraft,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            Box::pin(async { Err(IssueError::Api("marker".into())) })
        }
        fn update_issue<'a>(
            &'a self,
            _id: &'a str,
            _p: &'a IssuePatch,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            Box::pin(async { Err(IssueError::Api("marker".into())) })
        }
        fn search<'a>(
            &'a self,
            _q: &'a str,
            _l: usize,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    #[test]
    fn plugin_namespace_routes_by_complete_registered_prefix() {
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        router
            .push_backend(
                "demo".into(),
                Box::new(PluginMarker {
                    id: "plugin:demo".into(),
                }),
            )
            .unwrap();
        assert!(
            router
                .push_backend(
                    "nested".into(),
                    Box::new(PluginMarker {
                        id: "plugin:demo:extra".into(),
                    }),
                )
                .is_err()
        );
        assert_eq!(
            router
                .backend_for_id("plugin:demo:opaque/key#7")
                .unwrap()
                .map(|b| b.inner.provider_id()),
            Some("plugin:demo")
        );
        assert_eq!(
            router
                .backend_for_id("plugin:demo:opaque:key")
                .unwrap()
                .map(|b| b.inner.provider_id()),
            Some("plugin:demo")
        );
        assert!(
            router
                .backend_for_id("plugin:other:opaque")
                .unwrap()
                .is_none()
        );
        assert!(validate_control_issue_id("plugin:demo:opaque/key#7").is_ok());
    }

    #[test]
    fn patch_gate_rejects_empty_and_unsupported_before_provider_call() {
        let updates = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        router
            .push_backend(
                "fake".into(),
                Box::new(CountingBackend {
                    updates: updates.clone(),
                }),
            )
            .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let patch = IssuePatch {
            status: Some(thegn_core::issue::IssueStatus::Todo),
            ..Default::default()
        };
        assert!(
            runtime
                .block_on(router.update_issue("linear:bad key", &patch))
                .is_err()
        );
        assert_eq!(updates.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(
            runtime
                .block_on(router.update_issue("linear:ABC-9", &patch))
                .is_err()
        );
        // Status is supported by this backend, so its rejected API response
        // still means the provider was called once.
        assert_eq!(updates.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(matches!(
            runtime.block_on(router.update_issue("linear:ABC-9", &IssuePatch::default())),
            Err(IssueError::EmptyPatch)
        ));
        assert_eq!(updates.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(matches!(
            runtime.block_on(router.update_issue(
                "linear:ABC-9",
                &IssuePatch {
                    priority: Some(thegn_core::issue::IssuePriority::High),
                    ..Default::default()
                }
            )),
            Err(IssueError::UnsupportedPatchFields(fields)) if fields == vec!["priority"]
        ));
        assert_eq!(updates.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(matches!(
            runtime.block_on(router.update_issue("linear:ABC-9", &patch)),
            Err(IssueError::Api(_))
        ));
        assert_eq!(updates.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn duplicate_provider_ids_reject_by_id_mutations() {
        let first = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let second = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        router
            .push_backend(
                "first".into(),
                Box::new(CountingBackend {
                    updates: first.clone(),
                }),
            )
            .unwrap();
        router
            .push_backend(
                "second".into(),
                Box::new(CountingBackend {
                    updates: second.clone(),
                }),
            )
            .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let patch = IssuePatch {
            status: Some(thegn_core::issue::IssueStatus::Todo),
            ..Default::default()
        };
        let result = runtime.block_on(router.update_issue("linear:ABC-9", &patch));
        assert!(matches!(result, Err(IssueError::AmbiguousAccount { .. })));
        assert_eq!(first.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(second.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn plugin_identity_envelope_is_bounded_before_routing() {
        let oversized = format!("plugin:demo:{}", "x".repeat(500));
        assert!(validate_control_issue_id(&oversized).is_err());
        let opaque = format!("plugin:demo:{}", "客户/任务#7");
        assert!(validate_control_issue_id(&opaque).is_ok());
    }

    #[test]
    fn cache_boundary_rejects_cross_provider_and_malformed_ids() {
        let mut issue: Issue = serde_json::from_value(serde_json::json!({
            "id": "github:owner/repo#42",
            "number": "42",
            "provider": "github",
            "title": "ok",
            "status": "todo",
            "priority": "low",
            "url": "",
            "updated_at_ms": 0
        }))
        .unwrap();
        assert!(validate_issue_identity(&issue).is_ok());
        issue.number = "0".into();
        assert!(validate_issue_identity(&issue).is_err());
        issue.number = "42".into();
        issue.project_ids = vec!["../project".into()];
        assert!(validate_issue_identity(&issue).is_err());
        issue.project_ids.clear();
        issue.blocked_by = vec!["github:owner/repo#0".into()];
        assert!(validate_issue_identity(&issue).is_err());
        issue.blocked_by.clear();
        issue.url = "https://user:password@example.com/issue/42".into();
        assert!(validate_issue_identity(&issue).is_err());
        issue.url = "https://kaneo.example/dashboard/project/p1/board?task=t1#focus".into();
        assert!(validate_issue_identity(&issue).is_ok());
        issue.url.clear();
        issue.id = "github:owner/repo#0".into();
        assert!(validate_issue_identity(&issue).is_err());
        issue.provider = "jira".into();
        assert!(validate_issue_identity(&issue).is_err());
    }

    #[test]
    fn id_miss_message_names_the_form_and_the_providers() {
        // Unconfigured stays NotConfigured.
        let empty = IssueRouter::from_config(&IssuesConfig::default());
        assert!(matches!(empty.id_miss("THE-72"), IssueError::NotConfigured));
        // Configured-but-unroutable names the expected form + the providers,
        // instead of claiming nothing is configured.
        let r = IssueRouter::from_config(&cfg_with(vec![
            IssueProviderKind::Linear,
            IssueProviderKind::Jira,
        ]));
        let msg = r.id_miss("THE-72").to_string();
        assert!(msg.contains("<provider>:<key>"), "{msg}");
        assert!(msg.contains("linear"), "{msg}");
        assert!(msg.contains("jira"), "{msg}");
        assert!(!msg.contains("no issue provider configured"), "{msg}");
    }

    #[test]
    fn id_miss_dedupes_repeated_providers() {
        use thegn_core::config::IssueAccount;
        let cfg = IssuesConfig {
            issue_accounts: vec![
                IssueAccount {
                    name: "personal".into(),
                    provider: IssueProviderKind::Linear,
                    ..Default::default()
                },
                IssueAccount {
                    name: "work".into(),
                    provider: IssueProviderKind::Linear,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let r = IssueRouter::from_config(&cfg);
        let msg = r.id_miss("x:1").to_string();
        assert_eq!(msg.matches("linear").count(), 1, "{msg}");
    }

    #[test]
    fn parse_due_date_ms_handles_date_only_and_rfc3339() {
        // Date-only (Linear dueDate / Jira duedate) => midnight UTC.
        assert_eq!(parse_due_date_ms("2026-08-20"), Some(1_787_184_000_000));
        // Full RFC3339 (Kaneo) passes through.
        assert_eq!(
            parse_due_date_ms("2026-08-20T12:30:00Z"),
            Some(1_787_229_000_000)
        );
        // Garbage => None.
        assert_eq!(parse_due_date_ms("someday"), None);
        assert_eq!(parse_due_date_ms(""), None);
    }

    struct GitHubCallCounter(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl IssueBackend for GitHubCallCounter {
        fn provider_id(&self) -> &str {
            "github"
        }

        fn caps(&self) -> IssueCaps {
            IssueCaps {
                patch_status: true,
                comments: true,
                ..Default::default()
            }
        }

        fn list_issues<'a>(
            &'a self,
            _filter: &'a IssueFilter,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn get_issue<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Result<IssueDetail, IssueError>> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Err(IssueError::Api("fake get called".into())) })
        }

        fn create_issue<'a>(
            &'a self,
            _draft: &'a IssueDraft,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            Box::pin(async { Err(IssueError::Api("unused fake create".into())) })
        }

        fn update_issue<'a>(
            &'a self,
            _id: &'a str,
            _patch: &'a IssuePatch,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Err(IssueError::Api("fake update called".into())) })
        }

        fn search<'a>(
            &'a self,
            _query: &'a str,
            _limit: usize,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn add_comment<'a>(
            &'a self,
            _id: &'a str,
            _body: &'a str,
        ) -> BoxFuture<'a, Result<(), IssueError>> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Err(IssueError::Api("fake comment called".into())) })
        }
    }

    #[test]
    fn duplicate_github_accounts_fail_closed_for_by_id_actions() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let first = std::sync::Arc::new(AtomicUsize::new(0));
        let second = std::sync::Arc::new(AtomicUsize::new(0));
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        router
            .push_backend(
                "personal".into(),
                Box::new(GitHubCallCounter(first.clone())),
            )
            .unwrap();
        router
            .push_backend("work".into(), Box::new(GitHubCallCounter(second.clone())))
            .unwrap();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let id = "github:owner/repo#1";
        let patch = IssuePatch {
            status: Some(thegn_core::issue::IssueStatus::Todo),
            ..Default::default()
        };
        let results = runtime.block_on(async {
            (
                router.get_issue(id).await,
                router.update_issue(id, &patch).await,
                router.add_comment(id, "hello").await,
            )
        });
        assert!(matches!(
            results.0,
            Err(IssueError::AmbiguousAccount { .. })
        ));
        assert!(matches!(
            results.1,
            Err(IssueError::AmbiguousAccount { .. })
        ));
        assert!(matches!(
            results.2,
            Err(IssueError::AmbiguousAccount { .. })
        ));
        assert_eq!(first.load(Ordering::SeqCst), 0);
        assert_eq!(second.load(Ordering::SeqCst), 0);

        let error = match router.backend_for_id(id) {
            Err(error) => error,
            Ok(_) => panic!("duplicate provider prefix unexpectedly routed"),
        };
        assert!(matches!(
            &error,
            IssueError::AmbiguousAccount { provider, accounts }
                if provider == "github"
                    && accounts.iter().map(String::as_str).eq(["personal", "work"])
        ));
        let message = error.to_string();
        assert!(message.contains("personal, work"), "{message}");
        assert!(
            message.contains(
                "set enabled = false on all but one [[issues.issue_accounts]] entry for github"
            ),
            "{message}"
        );
        assert!(
            message.contains("restrict this repo with accounts = [\"<name>\"]"),
            "{message}"
        );
    }

    struct RefCallBackend {
        issue: Issue,
        provider: &'static str,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl IssueBackend for RefCallBackend {
        fn provider_id(&self) -> &str {
            self.provider
        }
        fn caps(&self) -> IssueCaps {
            IssueCaps {
                patch_status: true,
                comments: true,
                labels: true,
                ..Default::default()
            }
        }
        fn list_issues<'a>(
            &'a self,
            _filter: &'a IssueFilter,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            Box::pin(async move { Ok(vec![self.issue.clone()]) })
        }
        fn get_issue<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Result<IssueDetail, IssueError>> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let issue = self.issue.clone();
            Box::pin(async move {
                Ok(IssueDetail {
                    issue,
                    ..Default::default()
                })
            })
        }
        fn create_issue<'a>(
            &'a self,
            _draft: &'a IssueDraft,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            Box::pin(async { Err(IssueError::Api("unused".into())) })
        }
        fn update_issue<'a>(
            &'a self,
            _id: &'a str,
            _patch: &'a IssuePatch,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let issue = self.issue.clone();
            Box::pin(async move { Ok(issue) })
        }
        fn search<'a>(
            &'a self,
            _query: &'a str,
            _limit: usize,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            if self.issue.title == "search failure" {
                Box::pin(async { Err(IssueError::Auth("fixture auth failure".into())) })
            } else {
                Box::pin(async move { Ok(vec![self.issue.clone()]) })
            }
        }
        fn has_team_key<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<bool, IssueError>> {
            if self.issue.title == "search failure" {
                Box::pin(async { Err(IssueError::Auth("fixture auth failure".into())) })
            } else {
                let prefix = format!("{key}-");
                let found = self
                    .issue
                    .number
                    .get(..prefix.len())
                    .is_some_and(|value| value.eq_ignore_ascii_case(&prefix));
                Box::pin(async move { Ok(found) })
            }
        }
        fn add_comment<'a>(
            &'a self,
            _id: &'a str,
            _body: &'a str,
        ) -> BoxFuture<'a, Result<(), IssueError>> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
        fn attach_label<'a>(
            &'a self,
            _id: &'a str,
            _label: &'a str,
        ) -> BoxFuture<'a, Result<(), IssueError>> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
        fn detach_label<'a>(
            &'a self,
            _id: &'a str,
            _label: &'a str,
        ) -> BoxFuture<'a, Result<(), IssueError>> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
    }

    fn ref_issue(id: &str) -> Issue {
        Issue {
            id: id.into(),
            number: "1".into(),
            provider: "github".into(),
            title: "issue".into(),
            url: "https://github.com/owner/repo/issues/1".into(),
            account: Some("spoofed".into()),
            ..Default::default()
        }
    }

    struct DelayedTeamBackend {
        issue: Issue,
        found: bool,
        delay: Duration,
    }

    impl IssueBackend for DelayedTeamBackend {
        fn provider_id(&self) -> &str {
            "linear"
        }
        fn caps(&self) -> IssueCaps {
            IssueCaps::default()
        }
        fn list_issues<'a>(
            &'a self,
            _filter: &'a IssueFilter,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }
        fn get_issue<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Result<IssueDetail, IssueError>> {
            let issue = self.issue.clone();
            Box::pin(async move {
                Ok(IssueDetail {
                    issue,
                    ..Default::default()
                })
            })
        }
        fn create_issue<'a>(
            &'a self,
            _draft: &'a IssueDraft,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }
        fn update_issue<'a>(
            &'a self,
            _id: &'a str,
            _patch: &'a IssuePatch,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }
        fn search<'a>(
            &'a self,
            _query: &'a str,
            _limit: usize,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }
        fn has_team_key<'a>(&'a self, _key: &'a str) -> BoxFuture<'a, Result<bool, IssueError>> {
            let found = self.found;
            let delay = self.delay;
            Box::pin(async move {
                tokio::time::sleep(delay).await;
                Ok(found)
            })
        }
    }

    fn ref_router(
        order: &[&str],
        id: &str,
    ) -> (IssueRouter, Vec<Arc<std::sync::atomic::AtomicUsize>>) {
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        let calls = (0..2)
            .map(|_| Arc::new(std::sync::atomic::AtomicUsize::new(0)))
            .collect::<Vec<_>>();
        for account in order {
            let slot = if *account == "personal" { 0 } else { 1 };
            router
                .push_backend(
                    (*account).into(),
                    Box::new(RefCallBackend {
                        issue: ref_issue(id),
                        provider: "github",
                        calls: Arc::clone(&calls[slot]),
                    }),
                )
                .unwrap();
        }
        (router, calls)
    }

    #[test]
    fn issue_ref_routes_colliding_ids_to_the_exact_account() {
        use std::sync::atomic::Ordering;
        let (router, calls) = ref_router(&["personal", "work"], "github:owner/repo#1");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert!(matches!(
            runtime.block_on(router.get_issue("github:owner/repo#1")),
            Err(IssueError::AmbiguousAccount { .. })
        ));
        let patch = IssuePatch {
            status: Some(thegn_core::issue::IssueStatus::Todo),
            ..Default::default()
        };
        for account in ["work", "personal"] {
            let issue_ref = IssueRef::new("github", account, "github:owner/repo#1").unwrap();
            runtime.block_on(async {
                router
                    .get_issue_for_account("github:owner/repo#1", account)
                    .await
                    .unwrap();
                router.get_issue_ref(&issue_ref).await.unwrap();
                let updated = router.update_issue_ref(&issue_ref, &patch).await.unwrap();
                assert_eq!(updated.account.as_deref(), Some(account));
                router.add_comment_ref(&issue_ref, "hello").await.unwrap();
                router.attach_label_ref(&issue_ref, "bug").await.unwrap();
                router.detach_label_ref(&issue_ref, "bug").await.unwrap();
            });
            let expected = if account == "personal" { 0 } else { 1 };
            let other = 1 - expected;
            assert_eq!(calls[expected].load(Ordering::SeqCst), 6);
            assert_eq!(calls[other].load(Ordering::SeqCst), 0);
            calls[expected].store(0, Ordering::SeqCst);
        }
    }

    #[test]
    fn team_prefix_routes_to_the_only_account_returning_that_linear_key() {
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        for (account, number) in [("work", "THE-1"), ("personal", "OPS-2")] {
            let mut issue = ref_issue("github:owner/repo#1");
            issue.id = format!("linear:{number}");
            issue.provider = "linear".into();
            issue.number = number.into();
            router
                .push_backend(
                    account.into(),
                    Box::new(RefCallBackend {
                        issue,
                        provider: "linear",
                        calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    }),
                )
                .unwrap();
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let detail = runtime
            .block_on(router.get_issue_for_unique_team("linear:THE-1", "THE"))
            .unwrap();
        assert_eq!(detail.issue.account.as_deref(), Some("work"));
    }

    #[tokio::test(start_paused = true)]
    async fn queued_team_lookups_keep_their_own_operation_budget() {
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        for index in 0..5 {
            router
                .push_backend(
                    format!("account-{index}"),
                    Box::new(DelayedTeamBackend {
                        issue: fixed_issue("THE-1"),
                        found: index == 4,
                        delay: Duration::from_secs(16),
                    }),
                )
                .unwrap();
        }
        let detail = router
            .get_issue_for_unique_team("linear:THE-1", "THE")
            .await
            .unwrap();
        assert_eq!(detail.issue.account.as_deref(), Some("account-4"));
    }

    #[test]
    fn an_unambiguous_account_keeps_the_backend_canonicalized_issue_id() {
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        let mut issue = ref_issue("linear:canonical-key");
        issue.provider = "linear".into();
        issue.number = "TEAM-123".into();
        router
            .push_backend(
                "work".into(),
                Box::new(RefCallBackend {
                    issue,
                    provider: "linear",
                    calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                }),
            )
            .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let detail = runtime
            .block_on(router.get_issue("linear:550e8400-e29b-41d4-a716-446655440000"))
            .unwrap();
        assert_eq!(detail.issue.id, "linear:canonical-key");
        assert_eq!(detail.issue.account.as_deref(), Some("work"));
    }

    #[test]
    fn team_prefix_keeps_duplicate_account_matches_ambiguous() {
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        for account in ["personal", "work"] {
            let mut issue = ref_issue("github:owner/repo#1");
            issue.id = "linear:THE-1".into();
            issue.provider = "linear".into();
            issue.number = "THE-1".into();
            router
                .push_backend(
                    account.into(),
                    Box::new(RefCallBackend {
                        issue,
                        provider: "linear",
                        calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    }),
                )
                .unwrap();
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert!(matches!(
            runtime.block_on(router.get_issue_for_unique_team("linear:THE-1", "THE")),
            Err(IssueError::AmbiguousAccount { .. })
        ));
    }

    #[test]
    fn team_prefix_stays_ambiguous_when_only_one_account_has_the_exact_issue() {
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        for (account, number) in [("a", "THE-1"), ("b", "THE-2")] {
            let mut issue = ref_issue("linear:THE-1");
            issue.provider = "linear".into();
            issue.id = format!("linear:{number}");
            issue.number = number.into();
            router
                .push_backend(
                    account.into(),
                    Box::new(RefCallBackend {
                        issue,
                        provider: "linear",
                        calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    }),
                )
                .unwrap();
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert!(matches!(
            runtime.block_on(router.get_issue_for_unique_team("linear:THE-1", "THE")),
            Err(IssueError::AmbiguousAccount { .. })
        ));
    }

    #[test]
    fn failed_team_lookup_keeps_account_choice_unresolved() {
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        for (account, number, title) in [("a", "THE-1", "issue"), ("b", "THE-2", "search failure")]
        {
            let mut issue = ref_issue("linear:THE-1");
            issue.provider = "linear".into();
            issue.id = format!("linear:{number}");
            issue.number = number.into();
            issue.title = title.into();
            router
                .push_backend(
                    account.into(),
                    Box::new(RefCallBackend {
                        issue,
                        provider: "linear",
                        calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    }),
                )
                .unwrap();
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert!(matches!(
            runtime.block_on(router.get_issue_for_unique_team("linear:THE-1", "THE")),
            Err(IssueError::Api(message)) if message.contains("b: auth:")
        ));
    }

    #[test]
    fn failed_team_lookup_error_names_the_ids_provider() {
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        for account in ["a", "b"] {
            let mut issue = ref_issue("github:owner/repo#1");
            issue.title = "search failure".into();
            router
                .push_backend(
                    account.into(),
                    Box::new(RefCallBackend {
                        issue,
                        provider: "github",
                        calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    }),
                )
                .unwrap();
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result =
            runtime.block_on(router.get_issue_for_unique_team("github:owner/repo#1", "THE"));
        let Err(IssueError::Api(message)) = result else {
            panic!("expected an Api error, got {result:?}");
        };
        assert!(message.contains("github team THE"), "{message}");
        assert!(!message.contains("Linear"), "{message}");
    }

    #[test]
    fn by_id_get_and_update_refuse_an_issue_from_another_provider() {
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        router
            .push_backend(
                "work".into(),
                Box::new(RefCallBackend {
                    issue: fixed_issue("THE-1"),
                    provider: "github",
                    calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                }),
            )
            .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let different_provider = |result: Result<_, IssueError>| {
            matches!(
                result,
                Err(IssueError::Policy(
                    "tracker returned an issue from a different provider"
                ))
            )
        };
        assert!(different_provider(
            runtime
                .block_on(router.get_issue("github:owner/repo#1"))
                .map(|_| ())
        ));
        let patch = IssuePatch {
            status: Some(thegn_core::issue::IssueStatus::Done),
            ..Default::default()
        };
        assert!(different_provider(
            runtime
                .block_on(router.update_issue("github:owner/repo#1", &patch))
                .map(|_| ())
        ));
    }

    #[test]
    fn by_id_get_and_update_follow_a_renamed_key_but_refs_stay_exact() {
        let (router, _) = ref_router(&["work"], "github:owner/repo#2");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let detail = runtime
            .block_on(router.get_issue("github:owner/repo#1"))
            .unwrap();
        assert_eq!(detail.issue.id, "github:owner/repo#2");
        assert_eq!(detail.issue.account.as_deref(), Some("work"));
        let patch = IssuePatch {
            status: Some(thegn_core::issue::IssueStatus::Done),
            ..Default::default()
        };
        let updated = runtime
            .block_on(router.update_issue("github:owner/repo#1", &patch))
            .unwrap();
        assert_eq!(updated.id, "github:owner/repo#2");
        let issue_ref = IssueRef::new("github", "work", "github:owner/repo#1").unwrap();
        assert!(matches!(
            runtime.block_on(router.update_issue_ref(&issue_ref, &patch)),
            Err(IssueError::Policy(
                "tracker returned a different issue than the ref"
            ))
        ));
    }

    #[test]
    fn one_malformed_row_does_not_blank_a_complete_listing() {
        let mut bad = fixed_issue("BAD-1");
        bad.id = "github:owner/repo#9".into();
        let router = fixed_router(vec![("work", vec![fixed_issue("THE-1"), bad])]);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let ids = |issues: &[Issue]| issues.iter().map(|i| i.id.clone()).collect::<Vec<_>>();
        let listed = runtime
            .block_on(router.list_issues(&IssueFilter::default()))
            .unwrap();
        assert_eq!(ids(&listed), ["linear:THE-1"]);
        let searched = runtime.block_on(router.search("q", 10)).unwrap();
        assert_eq!(ids(&searched), ["linear:THE-1"]);
        // The cache path keeps the good row but never stores the listing as
        // complete once a row was dropped.
        let per_provider = runtime.block_on(router.list_per_provider(&IssueFilter::default()));
        let Err(IssueError::PartialList { issues, reason }) = &per_provider[0].2 else {
            panic!("expected a partial listing, got {:?}", per_provider[0].2);
        };
        assert_eq!(ids(issues), ["linear:THE-1"]);
        assert_eq!(issues[0].account.as_deref(), Some("work"));
        assert_eq!(*reason, "tracker rows failed identity validation");
    }

    #[test]
    fn complete_listing_with_only_invalid_rows_is_an_identity_error() {
        let mut bad = fixed_issue("BAD-1");
        bad.id = "github:owner/repo#9".into();
        let router = fixed_router(vec![("work", vec![bad])]);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let per_provider = runtime.block_on(router.list_per_provider(&IssueFilter::default()));
        assert_eq!(per_provider.len(), 1);
        assert!(matches!(
            &per_provider[0].2,
            Err(IssueError::Policy(
                "tracker returned no issues with valid identity"
            ))
        ));

        let empty_router = fixed_router(vec![("work", Vec::new())]);
        let empty = runtime.block_on(empty_router.list_per_provider(&IssueFilter::default()));
        assert!(matches!(&empty[0].2, Ok(issues) if issues.is_empty()));
    }

    #[test]
    fn listings_reject_rows_from_a_foreign_provider() {
        let mut foreign = fixed_issue("THE-1");
        foreign.id = "github:owner/repo#7".into();
        foreign.number = "7".into();
        foreign.provider = "github".into();
        foreign.url = "https://github.com/owner/repo/issues/7".into();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let ids = |issues: &[Issue]| issues.iter().map(|i| i.id.clone()).collect::<Vec<_>>();

        let only_foreign = fixed_router(vec![("work", vec![foreign.clone()])]);
        assert!(
            runtime
                .block_on(only_foreign.list_issues(&IssueFilter::default()))
                .unwrap()
                .is_empty()
        );
        assert!(
            runtime
                .block_on(only_foreign.search("q", 10))
                .unwrap()
                .is_empty()
        );
        let per_provider =
            runtime.block_on(only_foreign.list_per_provider(&IssueFilter::default()));
        assert!(matches!(
            &per_provider[0].2,
            Err(IssueError::Policy(
                "tracker returned no issues with valid identity"
            ))
        ));

        let mixed = fixed_router(vec![("work", vec![fixed_issue("THE-1"), foreign])]);
        let listed = runtime
            .block_on(mixed.list_issues(&IssueFilter::default()))
            .unwrap();
        assert_eq!(ids(&listed), ["linear:THE-1"]);
        let searched = runtime.block_on(mixed.search("q", 10)).unwrap();
        assert_eq!(ids(&searched), ["linear:THE-1"]);
        let per_provider = runtime.block_on(mixed.list_per_provider(&IssueFilter::default()));
        let Err(IssueError::PartialList { issues, reason }) = &per_provider[0].2 else {
            panic!("expected a partial listing, got {:?}", per_provider[0].2);
        };
        assert_eq!(ids(issues), ["linear:THE-1"]);
        assert_eq!(*reason, "tracker rows failed identity validation");
    }

    #[test]
    fn rows_from_another_provider_are_dropped_from_router_listings() {
        let mut foreign = fixed_issue("FOREIGN-1");
        foreign.id = "jira:PROJ-1".into();
        foreign.number = "PROJ-1".into();
        foreign.provider = "jira".into();
        foreign.url = "https://example.com/browse/PROJ-1".into();
        let router = fixed_router(vec![("work", vec![fixed_issue("THE-1"), foreign])]);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let ids = |issues: &[Issue]| issues.iter().map(|i| i.id.clone()).collect::<Vec<_>>();
        let listed = runtime
            .block_on(router.list_issues(&IssueFilter::default()))
            .unwrap();
        assert_eq!(ids(&listed), ["linear:THE-1"]);
        let searched = runtime.block_on(router.search("q", 10)).unwrap();
        assert_eq!(ids(&searched), ["linear:THE-1"]);
        let per_provider = runtime.block_on(router.list_per_provider(&IssueFilter::default()));
        let Err(IssueError::PartialList { issues, reason }) = &per_provider[0].2 else {
            panic!("expected a partial listing, got {:?}", per_provider[0].2);
        };
        assert_eq!(ids(issues), ["linear:THE-1"]);
        assert_eq!(*reason, "tracker rows failed identity validation");

        let mut foreign = fixed_issue("FOREIGN-1");
        foreign.id = "jira:PROJ-1".into();
        foreign.number = "PROJ-1".into();
        foreign.provider = "jira".into();
        foreign.url = "https://example.com/browse/PROJ-1".into();
        let only_foreign = fixed_router(vec![("work", vec![foreign])]);
        let result = runtime.block_on(only_foreign.list_per_provider(&IssueFilter::default()));
        assert!(matches!(
            &result[0].2,
            Err(IssueError::Policy(
                "tracker returned no issues with valid identity"
            ))
        ));
    }

    #[tokio::test]
    async fn configured_kaneo_router_defers_stored_token_lookup_until_first_request() {
        use axum::Router;
        use axum::body::Body;
        use axum::extract::Request;
        use axum::http::{HeaderValue, StatusCode};
        use axum::response::IntoResponse;
        use axum::routing::any;
        use thegn_core::store::CacheStore;

        let _state = thegn_core::testenv::IsolatedState::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let base = format!("http://{address}");
        let db = thegn_core::db::Db::open().unwrap();
        db.put_kaneo_token(&base, "stored-fixture-token").unwrap();
        drop(db);

        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let route_seen = Arc::clone(&seen);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |request: Request| {
                let route_seen = Arc::clone(&route_seen);
                async move {
                    route_seen.lock().unwrap().push(
                        request
                            .headers()
                            .get(reqwest::header::AUTHORIZATION)
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default()
                            .to_string(),
                    );
                    let response = match request.uri().path() {
                        "/project" => (StatusCode::OK, Body::from(r#"[{"id":"project-1"}]"#)),
                        _ => (
                            StatusCode::OK,
                            Body::from(r#"{"data":{"columns":[],"workspaceId":"ws-1"}}"#),
                        ),
                    };
                    let mut response = response.into_response();
                    response.headers_mut().insert(
                        reqwest::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    response
                }
            }));
            axum::serve(listener, app).await.unwrap();
        });

        let before = KANEO_STORED_TOKEN_LOOKUPS.load(std::sync::atomic::Ordering::SeqCst);
        let router = IssueRouter::from_config(&IssuesConfig {
            issue_accounts: vec![IssueAccount {
                name: "work".into(),
                provider: IssueProviderKind::Kaneo,
                base_url: base,
                workspace_id: "ws-1".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        assert_eq!(
            KANEO_STORED_TOKEN_LOOKUPS.load(std::sync::atomic::Ordering::SeqCst),
            before,
            "building the configured router must not query the stored token"
        );

        assert!(
            router
                .list_issues(&IssueFilter {
                    assignee_me: false,
                    ..Default::default()
                })
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            KANEO_STORED_TOKEN_LOOKUPS.load(std::sync::atomic::Ordering::SeqCst),
            before + 1,
            "the first request must resolve the stored token exactly once"
        );
        assert_ne!(
            *KANEO_STORED_TOKEN_LOOKUP_THREAD.lock().unwrap(),
            Some(std::thread::current().id()),
            "stored-token SQLite lookup must run off the runtime thread"
        );
        // Every request the listing made carried the stored token; how many
        // requests one listing needs is the provider's business.
        let seen = seen.lock().unwrap().clone();
        assert!(!seen.is_empty());
        assert!(
            seen.iter()
                .all(|header| header == "Bearer stored-fixture-token"),
            "{seen:?}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn kaneo_create_prepares_draft_before_write() {
        use axum::Router;
        use axum::body::Body;
        use axum::extract::Request;
        use axum::http::{HeaderValue, StatusCode};
        use axum::response::IntoResponse;
        use axum::routing::any;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let base = format!("http://{address}");
        let posts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let route_posts = Arc::clone(&posts);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |request: Request| {
                let route_posts = Arc::clone(&route_posts);
                async move {
                    if request.method().as_str() == "POST" {
                        route_posts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    let response = match request.uri().path() {
                        "/api/project" => (
                            StatusCode::OK,
                            Body::from(r#"[{"id":"project-1","name":"Project","slug":"project"}]"#),
                        ),
                        "/api/task/tasks/project-1" => (
                            StatusCode::OK,
                            Body::from(
                                r#"{"data":{"columns":[{"slug":"to-do","name":"To Do","isFinal":false}],"workspaceId":"ws-1"}}"#,
                            ),
                        ),
                        _ => (
                            StatusCode::OK,
                            Body::from(
                                r#"{"id":"task-1","number":1,"title":"ok","projectId":"project-1","status":"to-do"}"#,
                            ),
                        ),
                    };
                    let mut response = response.into_response();
                    response.headers_mut().insert(
                        reqwest::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    response
                }
            }));
            axum::serve(listener, app).await.unwrap();
        });

        let router = IssueRouter::from_config(&IssuesConfig {
            issue_accounts: vec![IssueAccount {
                name: "work".into(),
                provider: IssueProviderKind::Kaneo,
                token: "fixture-token".into(),
                base_url: base,
                workspace_id: "ws-1".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        let result = router
            .kaneo_create_for_account("work", "project-1", &IssueDraft::default())
            .await;
        assert!(matches!(result, Err(IssueError::Parse(message)) if message.contains("title")));
        assert_eq!(
            posts.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a rejected draft must not reach the create endpoint"
        );
        server.abort();
    }

    #[tokio::test]
    async fn kaneo_label_rejects_empty_name_before_provider_call() {
        use axum::Router;
        use axum::body::Body;
        use axum::extract::Request;
        use axum::http::{HeaderValue, StatusCode};
        use axum::response::IntoResponse;
        use axum::routing::any;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let base = format!("http://{address}");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let route_calls = Arc::clone(&calls);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |_request: Request| {
                let route_calls = Arc::clone(&route_calls);
                async move {
                    route_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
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

        let router = IssueRouter::from_config(&IssuesConfig {
            issue_accounts: vec![IssueAccount {
                name: "work".into(),
                provider: IssueProviderKind::Kaneo,
                token: "fixture-token".into(),
                base_url: base,
                workspace_id: "ws-1".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        let result = router
            .kaneo_label_for_account("work", "project-1", "task-1", " ", true)
            .await;
        assert!(
            matches!(&result, Err(IssueError::Parse(message)) if message == "label is empty"),
            "{result:?}"
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "an empty label must be rejected before any provider request"
        );
        server.abort();
    }

    #[tokio::test]
    async fn kaneo_label_routes_reject_empty_name_before_http() {
        use axum::Router;
        use axum::body::Body;
        use axum::extract::Request;
        use axum::http::{HeaderValue, StatusCode};
        use axum::response::IntoResponse;
        use axum::routing::any;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let base = format!("http://{address}");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let route_calls = Arc::clone(&calls);
        let server = tokio::spawn(async move {
            let app = Router::new().fallback(any(move |_request: Request| {
                let route_calls = Arc::clone(&route_calls);
                async move {
                    route_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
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

        let router = IssueRouter::from_config(&IssuesConfig {
            issue_accounts: vec![IssueAccount {
                name: "work".into(),
                provider: IssueProviderKind::Kaneo,
                token: "fixture-token".into(),
                base_url: base,
                workspace_id: "ws-1".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        let issue_ref = IssueRef::new("kaneo", "work", "kaneo:task-1").unwrap();
        for result in [
            router.attach_label("kaneo:task-1", " ").await,
            router.detach_label("kaneo:task-1", " ").await,
            router.attach_label_ref(&issue_ref, " ").await,
            router.detach_label_ref(&issue_ref, " ").await,
            router
                .kaneo_label_for_account("work", "project-1", "task-1", " ", true)
                .await,
        ] {
            assert!(
                matches!(&result, Err(IssueError::Parse(message)) if message == "label is empty"),
                "{result:?}"
            );
        }
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "an empty label must be rejected before any provider request"
        );
        server.abort();
    }

    #[test]
    fn kaneo_stored_keyring_ref_is_never_sent_as_a_literal_bearer() {
        // No host resolver is installed in svc tests, so a keyring ref must
        // fail closed rather than resolve to its own text.
        assert_eq!(
            resolve_kaneo_stored_ref("keyring:thegn/kaneo-fixture"),
            None
        );
        assert_eq!(
            resolve_kaneo_stored_ref("legacy-raw-token").as_deref(),
            Some("legacy-raw-token")
        );
        assert_eq!(resolve_kaneo_stored_ref("   "), None);
    }

    #[test]
    fn issue_ref_routing_survives_account_reorder() {
        let (router, calls) = ref_router(&["work", "personal"], "github:owner/repo#1");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let issue_ref = IssueRef::new("github", "work", "github:owner/repo#1").unwrap();
        runtime.block_on(router.get_issue_ref(&issue_ref)).unwrap();
        assert_eq!(calls[1].load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(calls[0].load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn issue_ref_unknown_account_is_typed_and_calls_nothing() {
        let (router, calls) = ref_router(&["personal", "work"], "github:owner/repo#1");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let issue_ref = IssueRef::new("github", "gone", "github:owner/repo#1").unwrap();
        let result = runtime.block_on(router.get_issue_ref(&issue_ref));
        assert!(
            matches!(result, Err(IssueError::UnknownAccount { provider, account }) if provider == "github" && account == "gone")
        );
        assert!(
            calls
                .iter()
                .all(|count| count.load(std::sync::atomic::Ordering::SeqCst) == 0)
        );
    }

    #[test]
    fn issue_ref_router_stamps_the_producing_account_on_reads() {
        let (router, _) = ref_router(&["work"], "github:owner/repo#1");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let listed = runtime
            .block_on(router.list_issues(&IssueFilter::default()))
            .unwrap();
        assert_eq!(listed[0].account.as_deref(), Some("work"));
        let per_provider = runtime.block_on(router.list_per_provider(&IssueFilter::default()));
        assert_eq!(
            per_provider[0].2.as_ref().unwrap()[0].account.as_deref(),
            Some("work")
        );
        let searched = runtime.block_on(router.search("q", 10)).unwrap();
        assert_eq!(searched[0].account.as_deref(), Some("work"));
        let issue_ref = IssueRef::new("github", "work", "github:owner/repo#1").unwrap();
        let detail = runtime.block_on(router.get_issue_ref(&issue_ref)).unwrap();
        assert_eq!(detail.issue.account.as_deref(), Some("work"));
        let detail = runtime
            .block_on(router.get_issue("github:owner/repo#1"))
            .unwrap();
        assert_eq!(detail.issue.account.as_deref(), Some("work"));
    }

    #[test]
    fn issue_ref_mismatched_returned_id_is_refused() {
        let (router, _) = ref_router(&["work"], "github:owner/repo#2");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let issue_ref = IssueRef::new("github", "work", "github:owner/repo#1").unwrap();
        let result = runtime.block_on(router.get_issue_ref(&issue_ref));
        assert!(matches!(
            result,
            Err(IssueError::Policy(
                "tracker returned a different issue than the ref"
            ))
        ));
    }

    use std::sync::atomic::{AtomicUsize, Ordering};

    enum MatrixMode {
        Rows(Vec<Issue>),
        Fail,
        Hang,
    }

    struct MatrixBackend {
        mode: MatrixMode,
        started: Arc<AtomicUsize>,
        in_flight: Arc<AtomicUsize>,
        max_in_flight: Arc<AtomicUsize>,
    }

    struct MatrixInFlightGuard(Arc<AtomicUsize>);

    impl Drop for MatrixInFlightGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl MatrixBackend {
        fn new(
            mode: MatrixMode,
            started: Arc<AtomicUsize>,
            in_flight: Arc<AtomicUsize>,
            max_in_flight: Arc<AtomicUsize>,
        ) -> Self {
            Self {
                mode,
                started,
                in_flight,
                max_in_flight,
            }
        }

        fn read(&self, limit: usize) -> BoxFuture<'_, Result<Vec<Issue>, IssueError>> {
            Box::pin(async move {
                self.started.fetch_add(1, Ordering::SeqCst);
                let current = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_in_flight.fetch_max(current, Ordering::SeqCst);
                let _guard = MatrixInFlightGuard(Arc::clone(&self.in_flight));
                match &self.mode {
                    MatrixMode::Rows(rows) => {
                        for _ in 0..3 {
                            tokio::task::yield_now().await;
                        }
                        let mut rows = rows.clone();
                        if limit > 0 {
                            rows.truncate(limit);
                        }
                        Ok(rows)
                    }
                    MatrixMode::Fail => Err(IssueError::Api("matrix failure".into())),
                    MatrixMode::Hang => {
                        std::future::pending::<Result<Vec<Issue>, IssueError>>().await
                    }
                }
            })
        }
    }

    impl IssueBackend for MatrixBackend {
        fn provider_id(&self) -> &str {
            "linear"
        }

        fn caps(&self) -> IssueCaps {
            IssueCaps::default()
        }

        fn list_issues<'a>(
            &'a self,
            filter: &'a IssueFilter,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            self.read(filter.limit)
        }

        fn get_issue<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Result<IssueDetail, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }

        fn create_issue<'a>(
            &'a self,
            _draft: &'a IssueDraft,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }

        fn update_issue<'a>(
            &'a self,
            _id: &'a str,
            _patch: &'a IssuePatch,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            Box::pin(async { Err(IssueError::Api("not used".into())) })
        }

        fn search<'a>(
            &'a self,
            _query: &'a str,
            limit: usize,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            self.read(limit)
        }
    }

    fn matrix_router(
        modes: Vec<(&str, MatrixMode)>,
    ) -> (
        IssueRouter,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
    ) {
        let started = Arc::new(AtomicUsize::new(0));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        for (account, mode) in modes {
            router
                .push_backend(
                    account.into(),
                    Box::new(MatrixBackend::new(
                        mode,
                        Arc::clone(&started),
                        Arc::clone(&in_flight),
                        Arc::clone(&max_in_flight),
                    )),
                )
                .unwrap();
        }
        (router, started, in_flight, max_in_flight)
    }

    fn matrix_rows(prefix: &str, count: usize) -> Vec<Issue> {
        (0..count)
            .map(|index| fixed_issue(&format!("{prefix}-{index}")))
            .collect()
    }

    fn matrix_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap()
    }

    fn mixed_matrix_router() -> IssueRouter {
        let (router, _, _, _) = matrix_router(vec![
            ("fail", MatrixMode::Fail),
            ("hang", MatrixMode::Hang),
            ("big", MatrixMode::Rows(matrix_rows("big", 300))),
            (
                "small",
                MatrixMode::Rows(vec![fixed_issue("big-0"), fixed_issue("small-1")]),
            ),
        ]);
        router
    }

    fn issue_numbers(issues: &[Issue]) -> Vec<String> {
        issues.iter().map(|issue| issue.number.clone()).collect()
    }

    #[test]
    fn fanout_matrix_concurrency_never_exceeds_the_account_bound() {
        let modes = ["a", "b", "c", "d", "e", "f"]
            .into_iter()
            .enumerate()
            .map(|(index, account)| {
                (
                    account,
                    MatrixMode::Rows(vec![fixed_issue(&format!("row-{index}"))]),
                )
            })
            .collect();
        let (router, _, _, max_in_flight) = matrix_router(modes);
        let runtime = matrix_runtime();
        let listed = runtime
            .block_on(router.list_issues(&IssueFilter::default()))
            .unwrap();
        assert_eq!(listed.len(), 6);
        let list_max = max_in_flight.load(Ordering::SeqCst);
        assert!(list_max >= 2, "list did not overlap; max={list_max}");
        assert!(
            list_max <= MAX_CONCURRENT_ACCOUNTS,
            "list exceeded bound; max={list_max}"
        );

        max_in_flight.store(0, Ordering::SeqCst);
        let searched = runtime.block_on(router.search("q", 0)).unwrap();
        assert_eq!(searched.len(), 6);
        let search_max = max_in_flight.load(Ordering::SeqCst);
        assert!(search_max >= 2, "search did not overlap; max={search_max}");
        assert!(
            search_max <= MAX_CONCURRENT_ACCOUNTS,
            "search exceeded bound; max={search_max}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn fanout_matrix_dropping_the_router_future_cancels_in_flight_accounts() {
        let modes = ["a", "b", "c", "d", "e", "f"]
            .into_iter()
            .map(|account| (account, MatrixMode::Hang))
            .collect();
        let (router, started, in_flight, _) = matrix_router(modes);
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            router.list_issues(&IssueFilter::default()),
        )
        .await;
        assert!(result.is_err(), "outer timeout should cancel the fan-out");
        assert_eq!(started.load(Ordering::SeqCst), MAX_CONCURRENT_ACCOUNTS);
        assert_eq!(in_flight.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn fanout_matrix_mixed_accounts_keep_healthy_rows_with_limit_zero() {
        let router = mixed_matrix_router();
        let listed = tokio::time::timeout(
            Duration::from_secs(60),
            router.list_issues(&IssueFilter {
                limit: 0,
                ..IssueFilter::default()
            }),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(listed.len(), 302);
        assert_eq!(
            issue_numbers(&listed[..4]),
            [
                "big-0".to_string(),
                "big-0".to_string(),
                "big-1".to_string(),
                "small-1".to_string(),
            ]
        );
        assert_eq!(
            issue_numbers(&listed)
                .iter()
                .filter(|number| *number == "big-0")
                .count(),
            2
        );
        assert_eq!(
            listed
                .iter()
                .filter(|issue| issue.number == "big-0")
                .map(|issue| issue.account.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("big"), Some("small")]
        );
        assert!(
            listed
                .iter()
                .all(|issue| issue.account.as_deref() != Some("fail"))
        );
        assert!(
            listed
                .iter()
                .all(|issue| issue.account.as_deref() != Some("hang"))
        );

        let searched = tokio::time::timeout(Duration::from_secs(60), router.search("q", 0))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(searched.len(), 302);
        assert_eq!(
            issue_numbers(&searched[..4]),
            [
                "big-0".to_string(),
                "big-0".to_string(),
                "big-1".to_string(),
                "small-1".to_string(),
            ]
        );
        assert_eq!(
            issue_numbers(&searched)
                .iter()
                .filter(|number| *number == "big-0")
                .count(),
            2
        );
        assert_eq!(
            searched
                .iter()
                .filter(|issue| issue.number == "big-0")
                .map(|issue| issue.account.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("big"), Some("small")]
        );
        assert!(
            searched
                .iter()
                .all(|issue| issue.account.as_deref() != Some("fail"))
        );
        assert!(
            searched
                .iter()
                .all(|issue| issue.account.as_deref() != Some("hang"))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn fanout_matrix_exact_limit_across_mixed_accounts() {
        let router = mixed_matrix_router();
        let expected = [
            "big-0".to_string(),
            "big-0".to_string(),
            "big-1".to_string(),
            "small-1".to_string(),
        ];
        let listed = tokio::time::timeout(
            Duration::from_secs(60),
            router.list_issues(&IssueFilter {
                limit: 4,
                ..IssueFilter::default()
            }),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(issue_numbers(&listed), expected);
        let searched = tokio::time::timeout(Duration::from_secs(60), router.search("q", 4))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(issue_numbers(&searched), expected);
    }

    #[test]
    fn fanout_matrix_partial_and_failing_accounts_do_not_hide_each_other() {
        let (mut router, _, _, _) = matrix_router(vec![("fail", MatrixMode::Fail)]);
        router
            .push_backend("partial".into(), Box::new(PartialListBackend))
            .unwrap();
        router
            .push_backend(
                "healthy-rows".into(),
                Box::new(MatrixBackend::new(
                    MatrixMode::Rows(vec![fixed_issue("healthy-0"), fixed_issue("healthy-1")]),
                    Arc::new(AtomicUsize::new(0)),
                    Arc::new(AtomicUsize::new(0)),
                    Arc::new(AtomicUsize::new(0)),
                )),
            )
            .unwrap();
        let runtime = matrix_runtime();
        let listed = runtime
            .block_on(router.list_issues(&IssueFilter::default()))
            .unwrap();
        let numbers = issue_numbers(&listed);
        assert!(numbers.contains(&"healthy-0".to_string()));
        assert!(numbers.contains(&"healthy-1".to_string()));
        assert!(numbers.contains(&"1".to_string()));
        assert_eq!(numbers.len(), 3);
    }
}
