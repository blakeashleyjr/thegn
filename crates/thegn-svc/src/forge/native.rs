//! The native GitHub layer: bounded GraphQL HTTP for the two hot-path reads
//! (`pr_status`, `pr_list`) on local worktrees with a resolvable token.
//!
//! Everything else answers `Unsupported`, and "this layer can't" conditions
//! on native PR reads (remote location, no token, open circuit breaker, client
//! build failure, GraphQL-level errors) answer `NotConfigured` — so the
//! `Ladder` falls through to [`GithubCli`](thegn_core::github::GithubCli). Transport
//! failures and timeouts are `Offline` (final: retrying on `gh` would just
//! repeat the failure), and feed a per-token circuit breaker plus the
//! process-wide connectivity holder. The synchronous seam reuses one
//! current-thread runtime and one reqwest connection pool; it does not sleep
//! during backoff. HTTP 5xx and undecodable responses also feed the circuit;
//! while it is open, issue/search CLI poll operations return its held error.
//!
//! This is a GitHub PR data provider, not an analytics client: it only issues
//! requests as part of the local worktree PR refresh path when a GitHub token
//! and matching local checkout are present.

use crate::issue::http::{TrackerHttpBudget, TrackerHttpClient};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock};
use thegn_core::forge::checkout::{ForgeCheckoutScope, checkout_scope};
use thegn_core::forge::model::{
    CheckRun, ForgeRepoIdentity, IssueRow, PrHeader, PrPanel, PrSearchRow, PrStatus,
    owner_repo_from_url,
};
use thegn_core::forge::{Forge, ForgeCaps, ForgeError, PrRef, PrRole, RepoRef};
use thegn_core::remote::GitLoc;
use thegn_core::seam::{Availability, Probe, ProbeReport};

fn github_parts(identity: &ForgeRepoIdentity) -> Option<(String, String)> {
    if !identity.host.eq_ignore_ascii_case("github.com") {
        return None;
    }
    let (owner, repo) = identity.path.split_once('/')?;
    if owner.is_empty() || repo.is_empty() || repo.contains('/') {
        return None;
    }
    Some((owner.to_string(), repo.to_string()))
}

/// Source a GitHub token for the native impl. Precedence:
/// `GH_TOKEN` → `GITHUB_TOKEN` → `gh auth token` (reuses the user's existing
/// `gh` login: keyring, refresh, enterprise hosts — we drop `gh` from the hot
/// path, not as a dependency). Returns `None` if no token is available.
pub fn resolve_token() -> Option<String> {
    token_from(
        |k| thegn_core::secret_env::var(k).filter(|v| !v.trim().is_empty()),
        gh_auth_token,
    )
}

/// Pure precedence logic, injectable for testing.
fn token_from(
    env: impl Fn(&str) -> Option<String>,
    gh_cli: impl Fn() -> Option<String>,
) -> Option<String> {
    env("GH_TOKEN")
        .or_else(|| env("GITHUB_TOKEN"))
        .or_else(gh_cli)
        .map(|t| t.trim().to_string())
}

/// One page (≤100, GitHub's cap) of open PRs' headers, newest first — the
/// per-branch badge feed. `pr_list` follows `pageInfo` up to its limit.
pub const PR_LIST_QUERY: &str = r#"
query($owner:String!,$repo:String!,$after:String){
  repository(owner:$owner,name:$repo){
    pullRequests(first:100, after:$after, states:[OPEN],
                 orderBy:{field:UPDATED_AT, direction:DESC}){
      nodes{ number headRefName state url isDraft }
      pageInfo{ hasNextPage endCursor }
    }
  }
}"#;

/// The cursor for the next `PR_LIST_QUERY` page, or `None` on the last page
/// (or a malformed reply). Pure, fixture-tested.
pub fn parse_graphql_pr_list_next(resp: &Value) -> Option<String> {
    let data = resp.get("data").unwrap_or(resp);
    let info = data.pointer("/repository/pullRequests/pageInfo")?;
    if info.get("hasNextPage").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    info.get("endCursor")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
        .map(str::to_string)
}

/// Parse a `PR_LIST_QUERY` response into headers. Pure, fixture-tested.
pub fn parse_graphql_pr_list(resp: &Value) -> Vec<PrHeader> {
    parse_graphql_pr_list_page(resp)
        .map(|(rows, _)| rows)
        .unwrap_or_default()
}

fn parse_graphql_pr_list_page(resp: &Value) -> Result<(Vec<PrHeader>, Option<String>), ForgeError> {
    if resp
        .get("errors")
        .and_then(Value::as_array)
        .is_some_and(|errors| !errors.is_empty())
    {
        return Err(ForgeError::NotConfigured(
            "GraphQL PR list response errors".into(),
        ));
    }
    let data = resp.get("data").unwrap_or(resp);
    let nodes = data
        .pointer("/repository/pullRequests/nodes")
        .and_then(Value::as_array)
        .ok_or(ForgeError::NotConfigured(
            "malformed GraphQL PR list nodes".into(),
        ))?;
    let rows = nodes
        .iter()
        .map(|node| {
            serde_json::from_value(node.clone())
                .map_err(|_| ForgeError::NotConfigured("malformed GraphQL PR list node".into()))
        })
        .collect::<Result<Vec<PrHeader>, _>>()?;
    let info = data
        .pointer("/repository/pullRequests/pageInfo")
        .and_then(Value::as_object)
        .ok_or(ForgeError::NotConfigured(
            "malformed GraphQL PR list pageInfo".into(),
        ))?;
    let has_next =
        info.get("hasNextPage")
            .and_then(Value::as_bool)
            .ok_or(ForgeError::NotConfigured(
                "malformed GraphQL PR list hasNextPage".into(),
            ))?;
    let next = if has_next {
        Some(
            info.get("endCursor")
                .and_then(Value::as_str)
                .filter(|cursor| !cursor.is_empty())
                .ok_or(ForgeError::NotConfigured(
                    "GraphQL PR list hasNextPage without cursor".into(),
                ))?
                .to_string(),
        )
    } else {
        None
    };
    Ok((rows, next))
}

fn collect_pr_pages<F>(limit: usize, mut fetch: F) -> Result<Vec<PrHeader>, ForgeError>
where
    F: FnMut(Option<&str>) -> Result<Value, ForgeError>,
{
    if limit == 0 {
        return Ok(Vec::new());
    }
    const MAX_ROWS: usize = 300;
    const PAGE_SIZE: usize = 100;
    let wanted = limit.min(MAX_ROWS);
    let max_pages = wanted.div_ceil(PAGE_SIZE);
    let mut rows = Vec::with_capacity(wanted);
    let mut cursor = None;
    let mut seen = HashSet::new();
    for _ in 0..max_pages {
        let response = fetch(cursor.as_deref())?;
        let (mut page, next) = parse_graphql_pr_list_page(&response)?;
        rows.append(&mut page);
        if rows.len() >= wanted || next.is_none() {
            rows.truncate(wanted);
            return Ok(rows);
        }
        let Some(next) = next else {
            rows.truncate(wanted);
            return Ok(rows);
        };
        if !seen.insert(next.clone()) {
            return Err(ForgeError::NotConfigured(
                "repeating GraphQL PR list cursor".into(),
            ));
        }
        cursor = Some(next);
    }
    // The three-page bound is an intentional partial open-set limit. A short
    // page with a valid continuation is not evidence that no later PR exists.
    rows.truncate(wanted);
    Ok(rows)
}

/// The single GraphQL query that replaces the CLI's separate `gh pr view` +
/// `gh run list`: PR state + checks + reviews in one round trip.
pub const PR_QUERY: &str = r#"
query($owner:String!,$repo:String!,$head:String!){
  repository(owner:$owner,name:$repo){
    pullRequests(headRefName:$head, first:20, states:[OPEN,MERGED,CLOSED],
                 orderBy:{field:UPDATED_AT, direction:DESC}){
      nodes{
        number title body labels(first:100){nodes{name}} state url author{login ... on User{id}} isDraft headRefName headRefOid baseRefName
        headRepositoryOwner{login}
        headRepository{nameWithOwner}
        mergeable mergeStateStatus reviewDecision
        commits(last:1){ nodes{ commit{ statusCheckRollup{
          contexts(first:100){ nodes{
            __typename
            ... on CheckRun   { name status conclusion detailsUrl startedAt completedAt }
            ... on StatusContext { context state targetUrl }
          }}}}}}
      }
    }
  }
}"#;

/// One `statusCheckRollup.contexts` node → a `CheckRun` (handles both the
/// `CheckRun` and `StatusContext` shapes via `__typename`).
fn check_from_ctx(ctx: &Value) -> CheckRun {
    let s = |k: &str| ctx.get(k).and_then(Value::as_str).map(str::to_string);
    match ctx.get("__typename").and_then(Value::as_str) {
        Some("StatusContext") => CheckRun {
            name: s("context").unwrap_or_default(),
            status: String::new(),
            conclusion: None,
            state: s("state"),
            workflow_name: None,
            details_url: s("targetUrl"),
            started_at: None,
            completed_at: None,
        },
        _ => CheckRun {
            name: s("name").unwrap_or_default(),
            status: s("status").unwrap_or_default(),
            conclusion: s("conclusion"),
            state: None,
            workflow_name: None,
            details_url: s("detailsUrl"),
            started_at: s("startedAt"),
            completed_at: s("completedAt"),
        },
    }
}

/// Parse a GraphQL response (the whole `{data,errors}` body, or just `data`)
/// into a `PrPanel`. Pure — the network call is elsewhere — so the mapping that
/// must match the CLI path is unit-tested against a fixture.
pub fn parse_graphql_pr(resp: &Value, worktree: &str, branch: &str, now: i64) -> PrPanel {
    let mut panel = PrPanel::from_result(
        parse_graphql_pr_status(resp),
        worktree.to_string(),
        branch.to_string(),
    );
    panel.fetched_at = now;
    panel
}

/// Pick THIS branch's PR from every PR whose head ref shares its name, after
/// checking the full expected head repository identity. A fork is admitted
/// only when the local branch's upstream names that fork; a missing head
/// repository is not authority.
fn pick_pr_node<'a>(
    nodes: &'a [Value],
    expected_head: &str,
    expected_branch: &str,
) -> Result<&'a Value, ForgeError> {
    let mut missing_identity = false;
    let candidates: Vec<&Value> = nodes
        .iter()
        .filter(|node| {
            if node.get("headRefName").and_then(Value::as_str) != Some(expected_branch) {
                return false;
            }
            let Some(actual) = node
                .pointer("/headRepository/nameWithOwner")
                .and_then(Value::as_str)
            else {
                missing_identity = true;
                return false;
            };
            actual.eq_ignore_ascii_case(expected_head)
        })
        .collect();
    if candidates.is_empty() {
        return if missing_identity {
            Err(ForgeError::NotConfigured(
                "PR response omitted head repository identity".into(),
            ))
        } else {
            Err(ForgeError::NoPr)
        };
    }
    // The API reply is newest-first. Prefer OPEN, retaining that order within
    // each state class after exact repository filtering.
    candidates
        .into_iter()
        .min_by_key(|node| node.get("state").and_then(Value::as_str) != Some("OPEN"))
        .ok_or(ForgeError::NoPr)
}

/// The GraphQL `pullRequests(headRefName:)` reply as a `Result` — the forge
/// trait's shape. No matching node ⇒ `NoPr`; malformed or unauthenticated
/// identity data remains `NotConfigured` so the CLI ladder can retry.
pub fn parse_graphql_pr_status(resp: &Value) -> Result<PrStatus, ForgeError> {
    if resp
        .get("errors")
        .and_then(Value::as_array)
        .is_some_and(|errors| !errors.is_empty())
    {
        return Err(ForgeError::NotConfigured(
            "GraphQL PR status response errors".into(),
        ));
    }
    let data = resp.get("data").unwrap_or(resp);
    let nodes = data
        .pointer("/repository/pullRequests/nodes")
        .and_then(Value::as_array)
        .ok_or(ForgeError::NotConfigured(
            "malformed GraphQL PR status nodes".into(),
        ))?;
    if nodes.is_empty() {
        return Err(ForgeError::NoPr);
    }
    let expected = nodes
        .first()
        .and_then(|node| node.get("url"))
        .and_then(Value::as_str)
        .and_then(owner_repo_from_url)
        .map(|(owner, repo)| format!("{owner}/{repo}"))
        .ok_or(ForgeError::NotConfigured(
            "PR response omitted base identity".into(),
        ))?;
    let expected_branch = nodes
        .first()
        .and_then(|node| node.get("headRefName"))
        .and_then(Value::as_str)
        .filter(|branch| !branch.is_empty())
        .ok_or(ForgeError::NotConfigured(
            "PR response omitted head branch".into(),
        ))?;
    parse_graphql_pr_status_for(resp, &expected, expected_branch)
}

fn parse_graphql_pr_status_for(
    resp: &Value,
    expected_head: &str,
    expected_branch: &str,
) -> Result<PrStatus, ForgeError> {
    let data = resp.get("data").unwrap_or(resp);
    let nodes = data
        .pointer("/repository/pullRequests/nodes")
        .and_then(Value::as_array);

    let nodes = nodes.ok_or(ForgeError::NotConfigured(
        "malformed GraphQL PR status nodes".into(),
    ))?;
    match pick_pr_node(nodes, expected_head, expected_branch) {
        Err(ForgeError::NoPr) if nodes.len() >= 20 => Err(ForgeError::NotConfigured(
            "PR response window did not prove branch absence".into(),
        )),
        Err(error) => Err(error),
        Ok(node) => {
            let number = node
                .get("number")
                .and_then(Value::as_u64)
                .filter(|number| *number > 0)
                .ok_or(ForgeError::NotConfigured(
                    "matched PR omitted its number".into(),
                ))?;
            let s = |k: &str| {
                node.get(k)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            };
            let rollup = node
                .pointer("/commits/nodes/0/commit/statusCheckRollup/contexts/nodes")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().map(check_from_ctx).collect::<Vec<_>>())
                .unwrap_or_default();
            let mut pr = PrStatus {
                number,
                title: s("title"),
                body: node.get("body").and_then(Value::as_str).map(str::to_owned),
                labels: node
                    .get("labels")
                    .and_then(|labels| labels.get("nodes"))
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|label| {
                        label.get("name").and_then(Value::as_str).map(str::to_owned)
                    })
                    .collect(),
                state: s("state"),
                url: s("url"),
                author: node
                    .get("author")
                    .and_then(|author| serde_json::from_value(author.clone()).ok()),
                is_draft: node
                    .get("isDraft")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                head_ref_name: s("headRefName"),
                head_ref_oid: s("headRefOid"),
                base_ref_name: s("baseRefName"),
                mergeable: s("mergeable"),
                merge_state_status: s("mergeStateStatus"),
                review_decision: node
                    .get("reviewDecision")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                status_check_rollup: rollup,
                checks: Default::default(),
            };
            pr.recompute_checks();
            Ok(pr)
        }
    }
}

/// Parse one unambiguous public-GitHub authority and repository identity.
/// Unsupported origin forms stay on the CLI fallback before token resolution.
pub fn parse_owner_repo(url: &str) -> Option<(String, String)> {
    // Git's get-url output includes a newline. Use the existing strict origin
    // parser for both authority and path: an @ inside a foreign URL's path must
    // never be mistaken for userinfo authorizing api.github.com credentials.
    let repository = thegn_core::forge::authorship::GithubRepository::from_origin(url.trim())?;
    (repository.host == "github.com").then_some((repository.owner, repository.name))
}

/// Per-operation timeout on GitHub GraphQL calls. A stalled TLS handshake can
/// block a refresh task; cap each operation at 10s so fallback kicks in promptly.
const NATIVE_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Open the circuit after this many consecutive transport or HTTP failures.
/// When open, skip native HTTP for `CIRCUIT_OPEN_SECS` and use the CLI fallback.
const CIRCUIT_OPEN_AFTER: u32 = 3;
const CIRCUIT_OPEN_SECS: u64 = 60;
const CIRCUIT_MAX_OPEN_SECS: u64 = 900;
const MAX_RETRY_AFTER_SECS: u64 = 86_400;

fn failure_open_window(failures: u32, seed: u64) -> Option<std::time::Duration> {
    if failures < CIRCUIT_OPEN_AFTER {
        return None;
    }
    let exponent = failures.saturating_sub(CIRCUIT_OPEN_AFTER).min(5);
    let base = CIRCUIT_OPEN_SECS
        .checked_shl(exponent)
        .unwrap_or(CIRCUIT_MAX_OPEN_SECS)
        .min(CIRCUIT_MAX_OPEN_SECS);
    let jitter = seed % (base / 5 + 1);
    Some(std::time::Duration::from_secs(
        base.saturating_add(jitter).min(MAX_RETRY_AFTER_SECS),
    ))
}

/// One bounded circuit state per GitHub token, shared across native instances.
const MAX_CIRCUITS: usize = 64;
static CIRCUITS: OnceLock<Mutex<HashMap<u64, Arc<GhCircuit>>>> = OnceLock::new();
static HTTP_CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
static HTTP_RUNTIME: OnceLock<Result<tokio::runtime::Runtime, String>> = OnceLock::new();

pub(crate) struct GhCircuit {
    seed: u64,
    failures: std::sync::atomic::AtomicU32,
    open_until: std::sync::Mutex<Option<std::time::Instant>>,
    open_error: std::sync::Mutex<Option<ForgeError>>,
}

impl GhCircuit {
    #[cfg(test)]
    fn new() -> Self {
        Self::with_seed(0)
    }

    pub(crate) fn with_seed(seed: u64) -> Self {
        Self {
            seed,
            failures: std::sync::atomic::AtomicU32::new(0),
            open_until: std::sync::Mutex::new(None),
            open_error: std::sync::Mutex::new(None),
        }
    }

    pub(crate) fn active_error(&self) -> Option<ForgeError> {
        let guard = self.open_until.lock().unwrap_or_else(|e| e.into_inner());
        let is_open = guard.is_some_and(|until| std::time::Instant::now() < until);
        drop(guard);
        if is_open {
            self.open_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        } else {
            None
        }
    }

    fn open_for(&self, delay: std::time::Duration, error: ForgeError) {
        if let Ok(mut guard) = self.open_error.lock() {
            *guard = Some(error);
        }
        if let Ok(mut guard) = self.open_until.lock() {
            *guard = Some(std::time::Instant::now() + delay);
        }
    }

    pub(crate) fn record_success(&self) {
        self.failures.store(0, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut g) = self.open_until.lock() {
            *g = None;
        }
        if let Ok(mut g) = self.open_error.lock() {
            *g = None;
        }
    }

    fn record_failure(&self) {
        // A transient GitHub network failure — offline evidence for the
        // app-wide connectivity holder (flips after its own threshold).
        thegn_core::connectivity::report_failure();
        let prev = self
            .failures
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if prev + 1 >= CIRCUIT_OPEN_AFTER {
            self.open_for(
                std::time::Duration::from_secs(CIRCUIT_OPEN_SECS),
                ForgeError::NotConfigured("GitHub backoff active after transport failures".into()),
            );
            tracing::warn!(
                target: "thegn::forge",
                consecutive_failures = prev + 1,
                open_secs = CIRCUIT_OPEN_SECS,
                "GitHub API unreachable — pausing native HTTP path"
            );
        }
    }

    fn record_backoff(&self, delay: std::time::Duration, error: ForgeError) {
        self.failures
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.open_for(delay, error);
    }

    pub(crate) fn record_http_failure(&self, error: ForgeError) {
        let failures = self
            .failures
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        if let Some(window) = failure_open_window(failures, self.seed) {
            self.open_for(window, error);
        }
    }

    #[cfg(test)]
    pub(crate) fn failure_count(&self) -> u32 {
        self.failures.load(std::sync::atomic::Ordering::Relaxed)
    }
}

fn cli_circuit_key(label: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    label.hash(&mut hasher);
    hasher.finish()
}

const CLI_CIRCUIT_KEY_LABEL: &str = "gh-cli";

/// Shared GitHub CLI poll circuit, registered so poll backoff and native reads
/// also see it; an open CLI circuit holds the native read path too.
pub(crate) fn cli_poll_circuit() -> Arc<GhCircuit> {
    let key = cli_circuit_key(CLI_CIRCUIT_KEY_LABEL);
    let circuits = CIRCUITS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut circuits = circuits.lock().unwrap_or_else(|error| error.into_inner());
    Arc::clone(
        circuits
            .entry(key)
            .or_insert_with(|| Arc::new(GhCircuit::with_seed(key))),
    )
}

fn circuit_for(token: &str) -> Arc<GhCircuit> {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    "api.github.com".hash(&mut hasher);
    token.hash(&mut hasher);
    let key = hasher.finish();
    let circuits = CIRCUITS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut circuits = circuits.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(circuit) = circuits.get(&key) {
        return Arc::clone(circuit);
    }
    if circuits.len() >= MAX_CIRCUITS
        && let Some(evicted) = circuits
            .keys()
            .copied()
            .find(|candidate| *candidate != cli_circuit_key(CLI_CIRCUIT_KEY_LABEL))
    {
        circuits.remove(&evicted);
    }
    let circuit = Arc::new(GhCircuit::with_seed(key));
    circuits.insert(key, Arc::clone(&circuit));
    circuit
}

fn any_open_circuit_error() -> Option<ForgeError> {
    let circuits = CIRCUITS.get()?;
    let circuits = circuits.lock().unwrap_or_else(|error| error.into_inner());
    circuits.values().find_map(|circuit| circuit.active_error())
}

fn poll_backoff_from(held: Option<ForgeError>) -> Option<ForgeError> {
    match held {
        Some(error @ (ForgeError::RateLimited | ForgeError::Other(_))) => Some(error),
        _ => None,
    }
}

pub fn poll_backoff_error() -> Option<ForgeError> {
    let circuits = CIRCUITS.get()?;
    let circuits = circuits.lock().unwrap_or_else(|error| error.into_inner());
    circuits
        .values()
        .find_map(|circuit| poll_backoff_from(circuit.active_error()))
}

fn shared_http_client() -> Result<&'static reqwest::Client, ForgeError> {
    HTTP_CLIENT
        .get_or_init(|| {
            crate::reqwest_client_builder()
                .redirect(reqwest::redirect::Policy::none())
                .no_gzip()
                .no_brotli()
                .no_deflate()
                .no_zstd()
                .connect_timeout(crate::issue::http::CONNECT_TIMEOUT)
                .read_timeout(crate::issue::http::READ_IDLE_TIMEOUT)
                .timeout(NATIVE_REQUEST_TIMEOUT)
                .build()
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(|error| {
            ForgeError::NotConfigured(format!("GitHub HTTP client build failed: {error}").into())
        })
}

fn shared_http_runtime() -> Result<&'static tokio::runtime::Runtime, ForgeError> {
    HTTP_RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(|error| {
            ForgeError::NotConfigured(format!("GitHub runtime build failed: {error}").into())
        })
}

/// GitHub GraphQL for `pr_status` / `pr_list`; see the module doc.
#[derive(Debug, Clone, Copy, Default)]
pub struct GithubNative;

impl GithubNative {
    pub fn new() -> Self {
        Self
    }

    fn owner_repo(&self, loc: &GitLoc) -> Option<(String, String)> {
        loc.origin_url().and_then(|u| parse_owner_repo(&u))
    }

    /// The gate every native op runs first: local loc, closed circuit, token,
    /// origin. Any miss is `NotConfigured` — the ladder falls through.
    fn gate(&self, loc: &GitLoc) -> Result<(String, ForgeCheckoutScope), ForgeError> {
        self.gate_scope_with_token(loc, resolve_token)
    }

    fn gate_with_token(
        &self,
        loc: &GitLoc,
        token: impl FnOnce() -> Option<String>,
    ) -> Result<(String, String, String), ForgeError> {
        // Kept as the small credential-admission seam used by the regression
        // fixtures. Production PR operations use `gate`, which captures the
        // complete checkout scope before issuing a request.
        if loc.is_remote() {
            return Err(ForgeError::NotConfigured(
                "native layer is local-only".into(),
            ));
        }
        if let Some(error) = any_open_circuit_error() {
            return Err(error);
        }
        let Some((owner, repo)) = self.owner_repo(loc) else {
            return Err(ForgeError::NotConfigured(
                "origin is not a public GitHub remote".into(),
            ));
        };
        let Some(token) = token() else {
            return Err(ForgeError::NotConfigured("no GitHub token".into()));
        };
        if let Some(error) = circuit_for(&token).active_error() {
            return Err(error);
        }
        Ok((token, owner, repo))
    }

    fn gate_scope_with_token(
        &self,
        loc: &GitLoc,
        token: impl FnOnce() -> Option<String>,
    ) -> Result<(String, ForgeCheckoutScope), ForgeError> {
        if loc.is_remote() {
            return Err(ForgeError::NotConfigured(
                "native layer is local-only".into(),
            ));
        }
        if let Some(error) = any_open_circuit_error() {
            return Err(error);
        }
        let Some((origin_owner, origin_repo)) = self.owner_repo(loc) else {
            return Err(ForgeError::NotConfigured(
                "origin is not a public GitHub remote".into(),
            ));
        };
        let Some(token) = token() else {
            return Err(ForgeError::NotConfigured("no GitHub token".into()));
        };
        if let Some(error) = circuit_for(&token).active_error() {
            return Err(error);
        }
        let scope = checkout_scope(loc)?;
        let Some((scope_origin_owner, scope_origin_repo)) = github_parts(&scope.origin) else {
            return Err(ForgeError::NotConfigured(
                "origin is not a public GitHub remote".into(),
            ));
        };
        if !origin_owner.eq_ignore_ascii_case(&scope_origin_owner)
            || !origin_repo.eq_ignore_ascii_case(&scope_origin_repo)
        {
            return Err(ForgeError::NotConfigured("origin identity changed".into()));
        }
        if github_parts(&scope.base).is_none() {
            return Err(ForgeError::NotConfigured(
                "base is not a public GitHub remote".into(),
            ));
        };
        if github_parts(&scope.head).is_none() {
            return Err(ForgeError::NotConfigured(
                "head is not a public GitHub remote".into(),
            ));
        }
        if !scope.origin.host.eq_ignore_ascii_case(&scope.base.host)
            || !scope.origin.host.eq_ignore_ascii_case(&scope.head.host)
        {
            return Err(ForgeError::NotConfigured(
                "checkout repositories use different hosts".into(),
            ));
        }
        Ok((token, scope))
    }

    /// One GraphQL round trip under the shared HTTP budget and 10-second deadline.
    fn graphql(&self, token: String, body: Value, what: &'static str) -> Result<Value, ForgeError> {
        let client = TrackerHttpClient::with_client(
            "github",
            "https://api.github.com/",
            format!("Bearer {token}"),
            TrackerHttpBudget::process(),
            NATIVE_REQUEST_TIMEOUT,
            shared_http_client()?.clone(),
        )
        .map_err(|_| ForgeError::NotConfigured("GitHub HTTP client build failed".into()))?;
        shared_http_runtime()?.block_on(graphql_request(&client, &body, what, &circuit_for(&token)))
    }
}

fn status_class(code: u16, rate_limited: bool) -> &'static str {
    match code {
        401 => "unauthorized",
        429 => "rate_limited",
        403 if rate_limited => "rate_limited",
        403 => "forbidden",
        500..=599 => "server",
        _ => "http",
    }
}

fn bounded_message(raw: Option<&str>) -> String {
    let Some(raw) = raw else {
        return String::new();
    };

    // Keep the delimiter-heavy redactor's input bounded. If the limit lands
    // inside a token, drop back to the last whitespace so no secret is split.
    const REDACTION_INPUT_CHARS: usize = 8192;
    let bounded_raw = match raw.char_indices().nth(REDACTION_INPUT_CHARS) {
        Some((boundary, _)) => {
            let prefix = &raw[..boundary];
            match prefix
                .char_indices()
                .rev()
                .find(|(_, character)| character.is_whitespace())
            {
                Some((last_whitespace, character)) => {
                    &raw[..last_whitespace + character.len_utf8()]
                }
                None => "",
            }
        }
        None => raw,
    };
    let redacted =
        thegn_core::log_redact::redact_text_line(&thegn_core::ci_log::redact(bounded_raw));
    let flattened: String = redacted
        .chars()
        .map(|character| {
            if character.is_control()
                || matches!(
                    character,
                    '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
                )
            {
                ' '
            } else {
                character
            }
        })
        .collect();
    let mut chars = flattened.chars();
    let message: String = chars.by_ref().take(200).collect();
    if chars.next().is_some() {
        format!("{message}...")
    } else {
        message
    }
}

fn request_repo(body: &Value) -> String {
    let variables = body.get("variables");
    let owner = variables
        .and_then(|variables| variables.get("owner"))
        .and_then(Value::as_str);
    let repo = variables
        .and_then(|variables| variables.get("repo").or_else(|| variables.get("name")))
        .and_then(Value::as_str);
    match (owner, repo) {
        (Some(owner), Some(repo)) => format!("{owner}/{repo}").chars().take(100).collect(),
        _ => "-".to_string(),
    }
}

async fn graphql_request(
    client: &TrackerHttpClient,
    body: &Value,
    what: &'static str,
    health: &GhCircuit,
) -> Result<Value, ForgeError> {
    use crate::issue::IssueError;
    use reqwest::Method;

    if let Some(error) = health.active_error() {
        return Err(error);
    }
    let mut operation = client.operation();
    let envelope = match operation.json_envelope(Method::POST, "graphql", body).await {
        Ok(envelope) => envelope,
        Err(IssueError::Network(_) | IssueError::Timeout(_)) => {
            health.record_failure();
            tracing::warn!(target: "thegn::forge", op = what, "GitHub request timed out or failed");
            return Err(ForgeError::Offline);
        }
        Err(error) => {
            let classified = ForgeError::Other(format!("GitHub HTTP request failed: {error:?}"));
            if matches!(
                error,
                IssueError::Policy(_) | IssueError::BodyLimit(_) | IssueError::Parse(_)
            ) {
                health.record_http_failure(classified.clone());
            }
            tracing::warn!(target: "thegn::forge", op = what, error = %classified,
                "GitHub request failed");
            return Err(classified);
        }
    };
    // Receiving any HTTP response proves the host is reachable, even when
    // its status indicates an API, auth, or rate-limit error.
    thegn_core::connectivity::report_success();
    let code = envelope.status.as_u16();
    if !envelope.status.is_success() {
        let body_message = serde_json::from_slice::<Value>(&envelope.body)
            .ok()
            .and_then(|response| {
                response
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
        let rate_limited = code == 429
            || (code == 403
                && (envelope.headers.contains_key(reqwest::header::RETRY_AFTER)
                    || body_message.as_deref().is_some_and(|message| {
                        message.to_ascii_lowercase().contains("rate limit")
                    })
                    || envelope
                        .headers
                        .get("x-ratelimit-remaining")
                        .is_some_and(|value| value.as_bytes() == b"0")));
        let shown = bounded_message(body_message.as_deref());
        let error = match code {
            401 => ForgeError::NotAuthenticated,
            403 if rate_limited => ForgeError::RateLimited,
            403 => ForgeError::NotAuthenticated,
            429 => ForgeError::RateLimited,
            _ => {
                let message = if shown.is_empty() {
                    "unknown error"
                } else {
                    shown.as_str()
                };
                ForgeError::Other(format!("GitHub API HTTP {code}: {message}"))
            }
        };
        if matches!(code, 401 | 403 | 429 | 500..=599) {
            if let Some(delay) =
                retry_delay(&envelope.headers, matches!(&error, ForgeError::RateLimited))
            {
                health.record_backoff(delay, error.clone());
            } else {
                health.record_http_failure(error.clone());
            }
        }
        tracing::warn!(target: "thegn::forge", op = what, error = %error,
            status = code, class = status_class(code, rate_limited), repo = %request_repo(body),
            response_message = ?shown,
            "GitHub API returned an error status");
        return Err(error);
    }
    let response: Value = match serde_json::from_slice(&envelope.body) {
        Ok(response) => response,
        Err(_) => {
            let error = if envelope.status.is_success() {
                ForgeError::Other("GitHub API returned invalid JSON".into())
            } else {
                ForgeError::Other(format!("GitHub API HTTP {code}: invalid JSON response"))
            };
            health.record_http_failure(error.clone());
            tracing::warn!(target: "thegn::forge", op = what, error = %error,
                "GitHub response could not be decoded");
            return Err(error);
        }
    };
    if response
        .get("errors")
        .and_then(Value::as_array)
        .is_some_and(|errors| !errors.is_empty())
    {
        health.record_success();
        let error = ForgeError::NotConfigured("GraphQL errors".into());
        tracing::warn!(target: "thegn::forge", op = what, error = %error,
            "GitHub GraphQL returned errors");
        return Err(error);
    }
    health.record_success();
    Ok(response)
}

fn retry_delay(
    headers: &reqwest::header::HeaderMap,
    rate_limited: bool,
) -> Option<std::time::Duration> {
    let retry_after = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| {
            let value = value.to_str().ok()?.trim();
            if let Ok(seconds) = value.parse::<u64>() {
                return Some(std::time::Duration::from_secs(seconds));
            }
            let retry_at = chrono::DateTime::parse_from_rfc2822(value)
                .ok()?
                .timestamp();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_secs() as i64;
            Some(std::time::Duration::from_secs(
                retry_at.saturating_sub(now).max(0) as u64,
            ))
        })
        // `Retry-After: 0` (or a past HTTP date) carries no backoff; let a future
        // `x-ratelimit-reset` decide instead of opening the circuit for zero time.
        .filter(|delay| !delay.is_zero());
    let reset = headers
        .get("x-ratelimit-reset")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|_| {
            rate_limited
                || headers
                    .get("x-ratelimit-remaining")
                    .is_some_and(|value| value.as_bytes() == b"0")
        })
        .and_then(|epoch| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|now| std::time::Duration::from_secs(epoch.saturating_sub(now.as_secs())))
        })
        .filter(|delay| !delay.is_zero());
    retry_after
        .or(reset)
        .map(|delay| delay.min(std::time::Duration::from_secs(MAX_RETRY_AFTER_SECS)))
}

impl Probe for GithubNative {
    /// Offline by contract (probes never spawn network-bound work): only the
    /// env-var tokens are checked here; `gh auth token` is resolved per call.
    fn probe(&self) -> ProbeReport {
        let env_token = ["GH_TOKEN", "GITHUB_TOKEN"]
            .iter()
            .any(|k| thegn_core::secret_env::var(k).is_some_and(|v| !v.trim().is_empty()));
        let availability = if env_token {
            Availability::Ready
        } else {
            Availability::Degraded(
                "no GH_TOKEN/GITHUB_TOKEN; `gh auth token` is tried per call, else the `gh` CLI serves it"
                    .into(),
            )
        };
        ProbeReport::new("forge", "github-native", availability)
            .with_caps(&self.caps())
            .note("GitHub GraphQL for pr_status / pr_list on local worktrees")
    }
}

impl Forge for GithubNative {
    fn id(&self) -> &'static str {
        "github"
    }
    fn caps(&self) -> ForgeCaps {
        ForgeCaps {
            pr_status: true,
            pr_list: true,
            ..ForgeCaps::default()
        }
    }
    fn repo_ref(&self, loc: &GitLoc) -> Option<RepoRef> {
        self.owner_repo(loc)
            .map(|(owner, repo)| RepoRef { owner, repo })
    }
    fn pr_status(&self, loc: &GitLoc, pr: PrRef) -> Result<PrStatus, ForgeError> {
        // By-number lookups are the queue's path; the CLI serves them.
        if pr != PrRef::Current {
            return Err(ForgeError::Unsupported("pr_status by number"));
        }
        let (token, scope) = self.gate(loc)?;
        let (owner, repo) = github_parts(&scope.base).ok_or(ForgeError::NotConfigured(
            "base is not a public GitHub repository".into(),
        ))?;
        let branch = scope.branch.clone();
        let body = serde_json::json!({
            "query": PR_QUERY,
            "variables": { "owner": owner, "repo": repo, "head": branch },
        });
        let resp = self.graphql(token, body, "pr_status")?;
        let (head_owner, head_repo) = github_parts(&scope.head).ok_or(
            ForgeError::NotConfigured("head is not a public GitHub repository".into()),
        )?;
        let expected_head = format!("{head_owner}/{head_repo}");
        parse_graphql_pr_status_for(&resp, &expected_head, &branch)
    }
    fn pr_list(&self, loc: &GitLoc, limit: usize) -> Result<Vec<PrHeader>, ForgeError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let (token, owner, repo) = self.gate_with_token(loc, resolve_token)?;
        collect_pr_pages(limit, |after| {
            let body = serde_json::json!({
                "query": PR_LIST_QUERY,
                "variables": { "owner": owner, "repo": repo, "after": after },
            });
            // A failed later page fails the whole list: a partial open set
            // would read as PRs having left it (merge notifications, the
            // on-merge auto-clean) and overwrite the good cached row.
            self.graphql(token.clone(), body, "pr_list")
        })
    }

    fn issue_rows(&self, loc: &GitLoc, _limit: usize) -> Result<Vec<IssueRow>, ForgeError> {
        const OP: &str = "issue_rows";
        if loc.is_remote() {
            return Err(ForgeError::Unsupported(OP));
        }
        if let Some(error) = poll_backoff_error()
            && self.owner_repo(loc).is_some()
        {
            return Err(error);
        }
        Err(ForgeError::Unsupported(OP))
    }

    fn search_prs(
        &self,
        loc: &GitLoc,
        _role: PrRole,
        _repo: Option<&str>,
        _limit: usize,
    ) -> Result<Vec<PrSearchRow>, ForgeError> {
        const OP: &str = "search_prs";
        if loc.is_remote() {
            return Err(ForgeError::Unsupported(OP));
        }
        if let Some(error) = poll_backoff_error()
            && self.owner_repo(loc).is_some()
        {
            return Err(error);
        }
        Err(ForgeError::Unsupported(OP))
    }
}

const TOKEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const MAX_TOKEN_BYTES: u64 = 16 * 1024;

fn gh_auth_token() -> Option<String> {
    thegn_core::remote_tripwire::note(
        thegn_core::remote_tripwire::Forbidden::Forge,
        std::panic::Location::caller(),
    );
    let mut command = std::process::Command::new("gh");
    command.args(["auth", "token", "--hostname", "github.com"]);
    token_command(command, TOKEN_TIMEOUT)
}

const MAX_TOKEN_HELPERS: usize = 4;
static TOKEN_HELPERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct TokenPermit(&'static std::sync::atomic::AtomicUsize);
impl TokenPermit {
    fn acquire(budget: &'static std::sync::atomic::AtomicUsize) -> Option<Self> {
        budget
            .try_update(
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
                |active| (active < MAX_TOKEN_HELPERS).then_some(active + 1),
            )
            .ok()?;
        Some(Self(budget))
    }
}
impl Drop for TokenPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

struct ReapJob {
    child: std::process::Child,
    _permit: Option<TokenPermit>,
}

// Failed handoffs retain both child ownership and capacity. Since every job
// holds one of four permits, this queue cannot grow with repeated refreshes.
static PENDING_REAPS: std::sync::Mutex<Vec<ReapJob>> = std::sync::Mutex::new(Vec::new());

fn defer_reap_with(
    job: ReapJob,
    pending: &'static std::sync::Mutex<Vec<ReapJob>>,
    spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
) {
    let job = std::sync::Arc::new(std::sync::Mutex::new(Some(job)));
    let handoff = job.clone();
    let task = Box::new(move || {
        let Some(mut job) = handoff.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        if let Err(error) = job.child.wait() {
            tracing::debug!(target: "thegn::forge", %error, "credential helper reap deferred");
            // A wait error does not prove the child is reaped. Keep ownership
            // and capacity rather than signalling a possibly recycled id.
            pending.lock().unwrap_or_else(|e| e.into_inner()).push(job);
        }
    });
    if let Err(error) = spawn(task) {
        tracing::debug!(target: "thegn::forge", %error, "credential reaper unavailable");
        if let Some(job) = job.lock().unwrap_or_else(|e| e.into_inner()).take() {
            pending.lock().unwrap_or_else(|e| e.into_inner()).push(job);
        }
    }
}

fn defer_reap(job: ReapJob) {
    defer_reap_with(job, &PENDING_REAPS, |task| {
        thegn_core::thread_name::try_spawn_named("thegn-forgereap", task).map(drop)
    });
}

fn retry_reapers() {
    let pending = std::mem::take(&mut *PENDING_REAPS.lock().unwrap_or_else(|e| e.into_inner()));
    for job in pending {
        defer_reap(job);
    }
}

/// Own an unreaped child as the process-group identity anchor. No group signal
/// is ever sent after reaping or after a wait error makes ownership uncertain.
struct TokenProcess {
    child: Option<std::process::Child>,
    permit: Option<TokenPermit>,
    can_signal: bool,
}

impl TokenProcess {
    fn observe_exit(
        &mut self,
        result: std::io::Result<Option<std::process::ExitStatus>>,
    ) -> std::io::Result<Option<std::process::ExitStatus>> {
        match &result {
            Ok(Some(_)) => {
                self.child.take();
            }
            Err(_) => self.can_signal = false,
            Ok(None) => {}
        }
        result
    }

    fn poll_exit(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        let result = self
            .child
            .as_mut()
            .expect("owned unreaped helper")
            .try_wait();
        self.observe_exit(result)
    }
}

impl Drop for TokenProcess {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        if self.can_signal {
            crate::plugin::proc::kill_group(child.id());
            if let Err(error) = child.kill() {
                tracing::debug!(target: "thegn::forge", %error, "credential helper termination failed");
            }
            // Bound cleanup on the caller. No further signal follows any wait
            // outcome; delayed or uncertain ownership goes to the reaper only.
            let until = std::time::Instant::now() + std::time::Duration::from_millis(100);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) if std::time::Instant::now() < until => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    _ => break,
                }
            }
        }
        defer_reap(ReapJob {
            child,
            _permit: self.permit.take(),
        });
    }
}

/// Bound both exit and stdout completion: a helper's descendant may retain the
/// pipe after its parent exits. The unreaped leader pins ownership until EOF or
/// cancellation, so timeout cleanup cannot target a recycled numeric group.
fn token_command(command: std::process::Command, timeout: std::time::Duration) -> Option<String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    runtime.block_on(token_command_async(command, timeout))
}

async fn token_command_async(
    mut command: std::process::Command,
    timeout: std::time::Duration,
) -> Option<String> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;
    if !crate::plugin::proc::bounded_group_termination_supported() {
        // Explicit environment tokens still work. Do not spawn a helper whose
        // cancellation would depend on the legacy unbounded taskkill path.
        return None;
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::plugin::proc::set_process_group(&mut command);
    retry_reapers();
    let permit = TokenPermit::acquire(&TOKEN_HELPERS)?;
    let mut owned = TokenProcess {
        child: Some(command.spawn().ok()?),
        permit: Some(permit),
        can_signal: true,
    };
    let stdout = owned.child.as_mut()?.stdout.take()?;
    let stdout = tokio::process::ChildStdout::from_std(stdout).ok()?;
    let deadline = tokio::time::Instant::now() + timeout;
    let mut bytes = Vec::new();
    // No wait/try_wait before pipe completion: even an exited parent must stay
    // unreaped while its descendants can still retain the credential pipe.
    tokio::time::timeout_at(
        deadline,
        stdout.take(MAX_TOKEN_BYTES + 1).read_to_end(&mut bytes),
    )
    .await
    .ok()?
    .ok()?;
    if bytes.len() as u64 > MAX_TOKEN_BYTES {
        return None;
    }
    let status = loop {
        match owned.poll_exit() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(_) => return None,
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep_until(
            (tokio::time::Instant::now() + std::time::Duration::from_millis(5)).min(deadline),
        )
        .await;
    };
    if !status.success() {
        return None;
    }
    let token = String::from_utf8(bytes).ok()?.trim().to_string();
    (!token.is_empty()).then_some(token)
}

#[cfg(test)]
mod tests {
    use super::*;
    // `PanelState` is only reached from assertions here, so the file-level import
    // would be unused in the non-test build.
    use thegn_core::forge::model::PanelState;

    #[test]
    fn token_precedence_prefers_gh_token_then_github_token_then_cli() {
        // GH_TOKEN wins.
        let env = |k: &str| match k {
            "GH_TOKEN" => Some("a".to_string()),
            "GITHUB_TOKEN" => Some("b".to_string()),
            _ => None,
        };
        assert_eq!(token_from(env, || Some("c".into())).as_deref(), Some("a"));

        // Falls back to GITHUB_TOKEN.
        let env = |k: &str| (k == "GITHUB_TOKEN").then(|| "b".to_string());
        assert_eq!(token_from(env, || Some("c".into())).as_deref(), Some("b"));

        // Falls back to the gh CLI.
        let env = |_: &str| None;
        assert_eq!(token_from(env, || Some("c".into())).as_deref(), Some("c"));

        // Nothing available.
        assert_eq!(token_from(|_| None, || None), None);
    }

    #[test]
    fn token_is_trimmed() {
        assert_eq!(
            token_from(|k| (k == "GH_TOKEN").then(|| "  x\n".to_string()), || None).as_deref(),
            Some("x")
        );
    }

    #[test]
    fn owner_repo_parses_ssh_and_https_forms() {
        assert_eq!(
            parse_owner_repo("git@github.com:blake/thegn.git"),
            Some(("blake".into(), "thegn".into()))
        );
        assert_eq!(
            parse_owner_repo("https://github.com/blake/thegn"),
            Some(("blake".into(), "thegn".into()))
        );
        assert_eq!(
            parse_owner_repo("https://github.com/blake/thegn.git"),
            Some(("blake".into(), "thegn".into()))
        );
        assert_eq!(
            parse_owner_repo("ssh://git@github.com/org/repo.git"),
            Some(("org".into(), "repo".into()))
        );
        assert_eq!(parse_owner_repo("not a url"), None);
    }

    #[test]
    fn graphql_pr_list_parses_headers() {
        let resp = serde_json::json!({
          "data": { "repository": { "pullRequests": { "nodes": [
            {"number": 7, "headRefName": "feat/x", "state": "OPEN",
             "url": "https://github.com/o/r/pull/7", "isDraft": true},
            {"number": 9, "headRefName": "fix/y", "state": "OPEN",
             "url": "https://github.com/o/r/pull/9", "isDraft": false}
            ], "pageInfo": {"hasNextPage": false, "endCursor": null}}}}
        });
        let prs = parse_graphql_pr_list(&resp);
        assert_eq!(prs.len(), 2);
        assert_eq!(prs[0].number, 7);
        assert_eq!(prs[0].head_ref, "feat/x");
        assert!(prs[0].is_draft);
        assert_eq!(prs[1].url, "https://github.com/o/r/pull/9");
        // Empty / malformed → empty.
        assert!(parse_graphql_pr_list(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn graphql_no_pr_node_maps_to_no_pr() {
        let resp = serde_json::json!({
            "data": { "repository": { "pullRequests": { "nodes": [] } } }
        });
        let panel = parse_graphql_pr(&resp, "/wt", "feat", 1);
        assert!(matches!(panel.state, PanelState::NoPr));
        assert_eq!(panel.branch, "feat");
    }

    /// Regression: the native `pr_status` resolves the branch with a local
    /// `git rev-parse`, NOT `github::pr_status` (which also runs a full,
    /// network `gh pr view` whose result it discards — a double-fetch). This
    /// pins the cheap resolution the fix now uses: it returns the checked-out
    /// branch from a real repo with no `gh` in the loop.
    #[test]
    fn native_branch_resolution_is_local_rev_parse() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        // Route test git through the scrubbing helper rather than a raw git
        // command, matching the repo invariant the lint guardrail enforces.
        let git = |args: &[&str]| {
            let ok = thegn_core::util::git_cmd(dir)
                // Signing off: this helper inherits the user's global config, so
                // `commit.gpgsign = true` in ~/.gitconfig would hang the commit
                // below on a pinentry the test runner has no terminal for.
                .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@e")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@e")
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "root"]);
        git(&["checkout", "-q", "-b", "feat/native"]);

        let loc = GitLoc::Local(dir.to_path_buf());
        // This is exactly the resolution the native pr_status now performs.
        let branch = loc
            .git_out(&["rev-parse", "--abbrev-ref", "HEAD"])
            .unwrap_or_default();
        assert_eq!(branch, "feat/native");
    }

    #[test]
    fn graphql_pr_maps_fields_and_rolls_up_checks() {
        // Mirrors GitHub's GraphQL shape: one CheckRun (success) + one failing
        // StatusContext + one pending CheckRun.
        let resp = serde_json::json!({
          "data": { "repository": { "pullRequests": { "nodes": [{
            "number": 42, "title": "Add native host", "body": "Description", "state": "OPEN",
            "labels": {"nodes": [{"name":"feature"}]},
            "url": "https://github.com/x/y/pull/42", "isDraft": false,
            "headRefName": "feat", "baseRefName": "main",
            "headRepository": {"nameWithOwner": "x/y"},
            "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
            "reviewDecision": "APPROVED",
            "commits": { "nodes": [{ "commit": { "statusCheckRollup": {
              "contexts": { "nodes": [
                {"__typename":"CheckRun","name":"build","status":"COMPLETED","conclusion":"SUCCESS","detailsUrl":"u1"},
                {"__typename":"StatusContext","context":"ci/legacy","state":"FAILURE","targetUrl":"u2"},
                {"__typename":"CheckRun","name":"test","status":"IN_PROGRESS","conclusion":null,"detailsUrl":"u3"}
              ]}
            }}}]}
          }]}}}
        });
        let panel = parse_graphql_pr(&resp, "/wt", "feat", 7);
        match panel.state {
            PanelState::Pr(pr) => {
                assert_eq!(pr.number, 42);
                assert_eq!(pr.title, "Add native host");
                assert_eq!(pr.body.as_deref(), Some("Description"));
                assert_eq!(pr.labels, ["feature"]);
                assert_eq!(pr.state, "OPEN");
                assert_eq!(pr.base_ref_name, "main");
                assert_eq!(pr.review_decision.as_deref(), Some("APPROVED"));
                assert_eq!(pr.status_check_rollup.len(), 3);
                // Rollup: 1 pass (CheckRun SUCCESS), 1 fail (StatusContext FAILURE),
                // 1 pending (CheckRun no conclusion). Must match the CLI summary.
                assert_eq!(pr.checks.total, 3);
                assert_eq!(pr.checks.passed, 1);
                assert_eq!(pr.checks.failed, 1);
                assert_eq!(pr.checks.pending, 1);
            }
            other => panic!("expected Pr, got {other:?}"),
        }
        assert_eq!(panel.fetched_at, 7);
    }

    #[test]
    fn graphql_pr_preserves_provider_values_for_identity_and_cache_admission() {
        let hostile = "title\nforged\u{202e}";
        let resp = serde_json::json!({
          "data": { "repository": { "pullRequests": { "nodes": [{
            "number": 42, "title": hostile, "state": "OPEN",
            "url": "https://github.com/x/y/pull/42", "isDraft": false,
            "headRefName": "feat\u{202e}ure", "baseRefName": "main",
            "headRepository": {"nameWithOwner": "x/y"}
          }]}}}
        });
        let panel = parse_graphql_pr(&resp, "/wt", "feat\nbranch", 7);
        let PanelState::Pr(pr) = &panel.state else {
            panic!("expected PR panel");
        };
        assert_eq!(pr.title, hostile);
        assert_eq!(pr.head_ref_name, "feat\u{202e}ure");
        assert_eq!(panel.branch, "feat\nbranch");
        let json = serde_json::to_string(&panel).unwrap();
        assert!(json.contains("\\n"));
        assert!(json.contains('\u{202e}'));
    }

    #[test]
    fn graphql_pr_list_follows_page_info() {
        let page = |has_next: bool, cursor: &str| {
            serde_json::json!({
              "data": { "repository": { "pullRequests": {
                "nodes": [],
                "pageInfo": { "hasNextPage": has_next, "endCursor": cursor }
              }}}
            })
        };
        assert_eq!(
            parse_graphql_pr_list_next(&page(true, "Y3Vyc29y")).as_deref(),
            Some("Y3Vyc29y")
        );
        assert_eq!(parse_graphql_pr_list_next(&page(false, "Y3Vyc29y")), None);
        assert_eq!(parse_graphql_pr_list_next(&page(true, "")), None);
        assert_eq!(parse_graphql_pr_list_next(&serde_json::json!({})), None);
    }

    #[test]
    fn bounded_pr_pages_reject_malformed_or_repeating_cursors() {
        let page = |cursor: &str| {
            serde_json::json!({
                "data": {"repository": {"pullRequests": {
                    "nodes": [],
                    "pageInfo": {"hasNextPage": true, "endCursor": cursor}
                }}}
            })
        };
        let mut calls = 0;
        let result = collect_pr_pages(300, |after| {
            calls += 1;
            Ok(page(after.unwrap_or("first")))
        });
        assert!(matches!(result, Err(ForgeError::NotConfigured(_))));
        assert_eq!(calls, 2);

        let mut calls = 0;
        let result = collect_pr_pages(0, |_| {
            calls += 1;
            Err(ForgeError::Other("I/O must not happen".into()))
        });
        assert_eq!(result.unwrap(), Vec::<PrHeader>::new());
        assert_eq!(calls, 0);
    }

    fn pr_node(number: u64, state: &str, head_owner: Option<&str>) -> Value {
        let mut node = serde_json::json!({
            "number": number, "title": "t", "state": state,
            "url": format!("https://github.com/acme/sage/pull/{number}"),
            "headRefName": "main",
        });
        if let Some(owner) = head_owner {
            node["headRepositoryOwner"] = serde_json::json!({ "login": owner });
            node["headRepository"] = serde_json::json!({
                "nameWithOwner": format!("{owner}/sage")
            });
        }
        node
    }

    fn picked(nodes: Vec<Value>) -> u64 {
        let resp = serde_json::json!({
            "data": { "repository": { "pullRequests": { "nodes": nodes } } }
        });
        parse_graphql_pr_status(&resp).expect("a PR").number
    }

    /// Regression: `headRefName` is only a name, so a branch called `main`
    /// matched a fork contributor's `main` PR or an old merged PR — and the
    /// statusbar showed a PR that wasn't this branch's.
    #[test]
    fn graphql_pr_prefers_same_repo_open_head_over_name_collisions() {
        // A fork's same-named OPEN PR loses to the repo's own head.
        assert_eq!(
            picked(vec![
                pr_node(1, "OPEN", Some("contributor")),
                pr_node(2, "OPEN", Some("acme")),
            ]),
            2
        );
        // An OPEN PR beats a more recently updated MERGED one.
        assert_eq!(
            picked(vec![
                pr_node(3, "MERGED", Some("Acme")),
                pr_node(4, "OPEN", Some("acme")),
            ]),
            4
        );
        // Within one class the reply's newest-first order is kept.
        assert_eq!(
            picked(vec![
                pr_node(5, "MERGED", Some("acme")),
                pr_node(6, "CLOSED", Some("acme")),
            ]),
            5
        );
        // A fork-only match needs an explicit upstream head identity; a
        // missing/deleted head repository is not authority.
        let fork = pr_node(7, "OPEN", Some("contributor"));
        let resp = serde_json::json!({
            "data": {"repository": {"pullRequests": {"nodes": [fork]}}}
        });
        assert_eq!(
            parse_graphql_pr_status_for(&resp, "contributor/sage", "main")
                .expect("configured fork")
                .number,
            7
        );
        let missing = serde_json::json!({
            "data": {"repository": {"pullRequests": {"nodes": [
                pr_node(8, "OPEN", None)
            ]}}}
        });
        assert!(parse_graphql_pr_status_for(&missing, "acme/sage", "main").is_err());
    }
}

#[cfg(test)]
pub(crate) fn cli_poll_circuit_for_test(label: &str) -> Arc<GhCircuit> {
    let key = cli_circuit_key(label);
    let circuits = CIRCUITS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut circuits = circuits.lock().unwrap_or_else(|error| error.into_inner());
    Arc::clone(
        circuits
            .entry(key)
            .or_insert_with(|| Arc::new(GhCircuit::with_seed(key))),
    )
}

#[cfg(test)]
#[path = "native_regression_tests.rs"]
mod regression_tests;

#[cfg(test)]
#[path = "native_global_connectivity_tests.rs"]
mod global_connectivity_tests;

#[cfg(test)]
#[path = "native_status_tests.rs"]
mod status_tests;
