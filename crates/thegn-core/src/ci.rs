//! Provider-agnostic CI/CD model — the substrate for the cross-provider CI
//! inspection layer (AV group). Mirrors how [`crate::forge::model`] keeps the
//! pure `CheckRun`/`Bucket`/`summarize` data + classifiers in core while the
//! native transport lives in `thegn-svc`: this module holds the normalized
//! run→job→step→log model, the provider-vocabulary→[`CiState`] mappers, repo
//! CI-config detection, and the log failure-scanner — all pure and testable.
//! The async `CiProvider` trait (and the per-provider GitHub/GitLab/… impls)
//! live in `thegn-svc`, which has the tokio/HTTP deps this crate forbids.
//! This crate contains no transport or outbound client; provider requests are
//! made by the service layer when CI data is refreshed or an operation is
//! requested.

use serde::{Deserialize, Serialize};
use std::path::Path;

// --- normalized lifecycle state -------------------------------------------

/// A run/job/step's lifecycle state, normalized across providers. Each provider
/// has its own vocabulary (GitHub: `status` + `conclusion`; GitLab: a single
/// `status`); the `from_*` constructors fold those onto this common axis so the
/// UI renders one set of glyphs/colours regardless of source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiState {
    /// Queued / waiting / created — not started yet.
    #[default]
    Pending,
    /// Actively executing.
    Running,
    /// Finished successfully.
    Pass,
    /// Finished unsuccessfully (failure / error / timed-out).
    Fail,
    /// Aborted by a user or the system.
    Cancelled,
    /// Did not run (skipped / neutral / manual-not-triggered).
    Skipped,
}

impl CiState {
    /// Has the unit reached a terminal state (no further transitions expected)?
    pub fn is_terminal(self) -> bool {
        !matches!(self, CiState::Pending | CiState::Running)
    }

    /// Does this state count as a failure for rollups / "needs attention"?
    pub fn is_failure(self) -> bool {
        matches!(self, CiState::Fail)
    }

    /// Map a GitHub Actions `(status, conclusion)` pair. While in-flight the
    /// conclusion is absent; once `completed` the conclusion decides the outcome.
    pub fn from_github(status: &str, conclusion: Option<&str>) -> CiState {
        match status.to_ascii_lowercase().as_str() {
            "queued" | "waiting" | "requested" | "pending" => return CiState::Pending,
            "in_progress" => return CiState::Running,
            _ => {} // "completed" (or unknown) falls through to the conclusion
        }
        match conclusion.unwrap_or("").to_ascii_lowercase().as_str() {
            "success" => CiState::Pass,
            "skipped" | "neutral" => CiState::Skipped,
            "cancelled" | "canceled" => CiState::Cancelled,
            "" => CiState::Pending, // completed-but-no-conclusion: treat as not-done
            _ => CiState::Fail,     // failure, timed_out, action_required, stale, …
        }
    }

    /// Map a GitLab pipeline/job `status` (one field carries everything).
    pub fn from_gitlab(status: &str) -> CiState {
        match status.to_ascii_lowercase().as_str() {
            "success" => CiState::Pass,
            "failed" => CiState::Fail,
            // `canceling` is a started job being torn down and
            // `waiting_for_callback` a started job awaiting an external
            // callback: both have begun, so neither is not-started Pending.
            "running" | "canceling" | "waiting_for_callback" => CiState::Running,
            "canceled" | "cancelled" => CiState::Cancelled,
            "skipped" | "manual" => CiState::Skipped,
            // created, pending, preparing, scheduled, waiting_for_resource
            _ => CiState::Pending,
        }
    }
}

// --- the run → job → step model -------------------------------------------

/// A single CI run (GitHub workflow-run / GitLab pipeline / Drone build / …).
/// IDs are normalized strings for the provider-neutral wire/cache shape;
/// provider adapters admit numeric run/job IDs before constructing or reusing
/// them. Every extension field is `#[serde(default)]` so older
/// `ci_runs_cache` rows keep deserializing after the model grows (same
/// discipline as [`crate::github`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiRun {
    pub id: String,
    /// Workflow / pipeline name.
    pub name: String,
    /// Human title (commit subject or PR title), best-effort.
    #[serde(default)]
    pub title: String,
    /// Triggering event: push / pull_request / workflow_dispatch / schedule / …
    #[serde(default)]
    pub event: String,
    #[serde(default)]
    pub branch: String,
    #[serde(default)]
    pub sha: String,
    pub state: CiState,
    /// The provider's raw status/conclusion strings, kept for display + debugging.
    #[serde(default)]
    pub status_raw: String,
    #[serde(default)]
    pub conclusion_raw: Option<String>,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub run_number: Option<u64>,
    /// Provider run attempt (GitHub `attempt`, 1 for the first run); None when the provider reports none.
    #[serde(default)]
    pub attempt: Option<u64>,
    /// RFC3339 timestamps.
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub finished_at: Option<String>,
    /// Jobs, populated on `run_detail` (empty in a history listing).
    #[serde(default)]
    pub jobs: Vec<CiJob>,
}

/// Durable representation of a CI run list. Older cache rows were bare arrays;
/// [`decode_run_cache`] keeps those readable while new writes retain the count
/// of provider rows rejected for malformed identifiers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiRunCache {
    #[serde(default)]
    pub runs: Vec<CiRun>,
    #[serde(default)]
    pub discarded_rows: usize,
    /// Provider context that produced the rows (`<system>:<host>/<project>`);
    /// empty for rows written before batch 65 or when the context was unknown.
    /// An empty context never matches.
    #[serde(default)]
    pub context: String,
}

/// Decode a current cache envelope or a legacy bare run array.
pub fn decode_run_cache(json: &str) -> Option<CiRunCache> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    if value.is_array() {
        return Some(CiRunCache {
            runs: serde_json::from_value(value).ok()?,
            discarded_rows: 0,
            context: String::new(),
        });
    }
    serde_json::from_value(value).ok()
}

/// Whether cached rows belong to a known, equal provider context.
pub fn cache_context_matches(cached: &str, current: Option<&str>) -> bool {
    current.is_some_and(|context| !context.is_empty() && cached == context)
}

/// Whether a cached CI run row belongs to the current, known branch.
/// Empty legacy values and detached or unknown branch identities never match.
pub fn cache_branch_matches(cached_branch: &str, current_branch: Option<&str>) -> bool {
    current_branch
        .is_some_and(|branch| !branch.is_empty() && branch != "HEAD" && cached_branch == branch)
}

/// A panel note for a cache row known to belong to a different branch.
/// Unknown current branches remain unverifiable, so callers keep their current
/// display behavior in that case.
pub fn foreign_cache_note(cached_branch: &str, current_branch: &str) -> Option<String> {
    if current_branch.is_empty() || current_branch == "HEAD" || cached_branch == current_branch {
        return None;
    }
    Some(if cached_branch.is_empty() {
        "CI cache branch is unknown; refresh pending (g)".into()
    } else {
        format!("CI cache is for branch '{cached_branch}'; refresh pending (g)")
    })
}

/// A panel note when cached CI rows do not belong to a known current provider
/// context. Unknown contexts are not treated as a match.
pub fn foreign_context_note(cached_context: &str, current_context: Option<&str>) -> Option<String> {
    if cache_context_matches(cached_context, current_context) {
        return None;
    }
    Some(if current_context.is_none_or(str::is_empty) {
        "CI provider context is unavailable; cached state is not current".into()
    } else if cached_context.is_empty() {
        "CI cache provider is unknown; refresh pending (g)".into()
    } else {
        format!("CI cache is for {cached_context}; refresh pending (g)")
    })
}

impl CiRun {
    /// Seconds the run took (finished) or has been running (started only),
    /// measured against `now` epoch seconds. Mirrors [`crate::forge::model::CheckRun::duration_secs`].
    pub fn duration_secs(&self, now: i64) -> Option<i64> {
        duration_secs(self.started_at.as_deref(), self.finished_at.as_deref(), now)
    }

    /// Stable identity of the *workflow* this run is an instance of, the
    /// grouping key for [`latest_per_workflow`]. Normally the workflow /
    /// pipeline name; unnamed GitLab pipelines carry a synthesized unique
    /// `pipeline #<id>` display name, which would defeat grouping, so those
    /// fold onto one shared key (a branch's unnamed pipelines are all
    /// instances of the same pipeline config).
    pub fn workflow_key(&self) -> &str {
        match self.name.strip_prefix("pipeline #") {
            Some(rest) if rest == self.id => "",
            _ => &self.name,
        }
    }
}

/// One job within a run (GitHub job / GitLab job / Drone step-group).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiJob {
    pub id: String,
    pub name: String,
    pub state: CiState,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub finished_at: Option<String>,
    #[serde(default)]
    pub steps: Vec<CiStep>,
}

impl CiJob {
    pub fn duration_secs(&self, now: i64) -> Option<i64> {
        duration_secs(self.started_at.as_deref(), self.finished_at.as_deref(), now)
    }
}

/// One step within a job (GitHub step). Not every provider exposes steps.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiStep {
    pub name: String,
    #[serde(default)]
    pub number: Option<u64>,
    pub state: CiState,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub finished_at: Option<String>,
}

/// Rollup of run/job states, for the panel `Section::Ci` header.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CiSummary {
    pub passed: u32,
    pub failed: u32,
    pub running: u32,
    pub pending: u32,
    pub other: u32,
    pub total: u32,
}

/// Summarize a set of states (jobs of a run, or a page of runs).
pub fn summarize<'a>(states: impl IntoIterator<Item = &'a CiState>) -> CiSummary {
    let mut s = CiSummary::default();
    for st in states {
        s.total += 1;
        match st {
            CiState::Pass => s.passed += 1,
            CiState::Fail => s.failed += 1,
            CiState::Running => s.running += 1,
            CiState::Pending => s.pending += 1,
            CiState::Cancelled | CiState::Skipped => s.other += 1,
        }
    }
    s
}

/// The most recent run per workflow — the pipeline's *current* state, GitHub's
/// own branch-status semantics. Assumes `runs` is newest-first, which every
/// provider listing (and therefore the `ci_runs_cache`) guarantees — the panel
/// already renders `runs[0]` as "latest". Grouping is by
/// [`CiRun::workflow_key`]; input order is preserved.
///
/// Fan-out tie-break: a workflow can emit several sibling runs from one
/// trigger (Dependabot spawns one run per ecosystem), all created in the same
/// second — "newest" is then arbitrary API order, and it flipped between
/// refreshes, sometimes hiding a red sibling behind a green one. Among runs of
/// a workflow whose `started_at` equals the newest run's, a **failing** sibling
/// wins as the representative: showing red while a sibling is green is a far
/// smaller error than showing green while a sibling is red.
pub fn latest_per_workflow(runs: &[CiRun]) -> Vec<&CiRun> {
    latest_per_workflow_where(runs, |_| true)
}

/// [`latest_per_workflow`] over only the runs `keep` accepts: the filter is
/// applied *before* choosing each workflow's representative, so a newer run
/// that is filtered out cannot hide an older kept run of the same workflow.
pub fn latest_per_workflow_where(runs: &[CiRun], keep: impl Fn(&CiRun) -> bool) -> Vec<&CiRun> {
    let mut out: Vec<&CiRun> = Vec::new();
    let mut idx: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for r in runs.iter().filter(|r| keep(r)) {
        match idx.get(r.workflow_key()) {
            None => {
                idx.insert(r.workflow_key(), out.len());
                out.push(r);
            }
            Some(&i) => {
                let cur = out[i];
                if !cur.state.is_failure()
                    && r.state.is_failure()
                    && cur.started_at.is_some()
                    && cur.started_at == r.started_at
                {
                    out[i] = r;
                }
            }
        }
    }
    out
}

/// Rollup of the *current* pipeline state — one entry per workflow, judged by
/// its most recent run. This is what the statusbar badge and section summary
/// count: a workflow that failed 16 times but passes now contributes one
/// `passed`, not 16 `failed` (history stays visible in the run list rows).
pub fn current_summary(runs: &[CiRun]) -> CiSummary {
    summarize(latest_per_workflow(runs).into_iter().map(|r| &r.state))
}

/// Parse one of [`CiRun`]'s RFC3339 timestamps to unix seconds. `None` on junk
/// (providers do occasionally hand back an empty or malformed stamp).
pub fn epoch_secs(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.timestamp())
}

/// Shared duration helper: seconds between `start` and `finish` (or `now` if
/// still running). `None` without a parseable start. Clamped to ≥ 0.
pub fn duration_secs(start: Option<&str>, finish: Option<&str>, now: i64) -> Option<i64> {
    let start = start.and_then(epoch_secs)?;
    let end = finish.and_then(epoch_secs).unwrap_or(now);
    Some((end - start).max(0))
}

// --- logs ("why did it fail") ---------------------------------------------

/// A job/step's fetched log text plus whether it was tail-truncated.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiLog {
    pub text: String,
    /// True when only the tail was fetched (provider/config `log_tail` cap).
    #[serde(default)]
    pub truncated: bool,
}

impl CiLog {
    /// Zero-based index of the first line that looks like a failure marker, for
    /// the view's jump-to-failure. Recognizes GitHub Actions `##[error]`,
    /// generic `error:`/`error ` prefixes, non-zero exit-code lines, and common
    /// test-runner failure words. `None` if nothing matches (caller stays put).
    pub fn first_failure_line(&self) -> Option<usize> {
        self.text.lines().position(line_is_failure)
    }
}

/// Does a single log line look like a failure marker? Pure, so it's unit-tested
/// directly. Case-insensitive; deliberately conservative to avoid false jumps.
pub fn line_is_failure(line: &str) -> bool {
    let l = line.trim_start();
    if l.starts_with("##[error]") {
        return true;
    }
    starts_with_ascii_case_insensitive(l, "error:")
        || starts_with_ascii_case_insensitive(l, "error ")
        || starts_with_ascii_case_insensitive(l, "fatal:")
        || starts_with_ascii_case_insensitive(l, "failed:")
        || nonzero_exit_after(l, "exit code")
        || nonzero_exit_after(l, "exited with code")
        || nonzero_exit_after(l, "process completed with exit code")
        || contains_ascii_case_insensitive(l, "test failed")
        || contains_ascii_case_insensitive(l, "build failed")
        || reports_failures(l)
        || contains_ascii_case_insensitive(l, "panicked at")
}

fn starts_with_ascii_case_insensitive(haystack: &str, prefix: &str) -> bool {
    haystack
        .as_bytes()
        .get(..prefix.len())
        .is_some_and(|bytes| bytes.eq_ignore_ascii_case(prefix.as_bytes()))
}

fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    let needle = needle.as_bytes();
    !needle.is_empty()
        && haystack
            .as_bytes()
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
}

/// True when `failures:` or `errors:` appears as a heading or with anything
/// but an explicit zero count after it, so a passing summary (`Tests run: 3,
/// Failures: 0, Errors: 0`, Maven Surefire / JUnit) is not a failure marker.
fn reports_failures(line: &str) -> bool {
    ["failures:", "errors:"].into_iter().any(|marker| {
        let marker_bytes = marker.as_bytes();
        line.as_bytes()
            .windows(marker_bytes.len())
            .enumerate()
            .any(|(i, window)| {
                if !window.eq_ignore_ascii_case(marker_bytes) {
                    return false;
                }
                let rest = line[i + marker.len()..].trim_start();
                let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
                digits == 0 || rest.as_bytes()[..digits].iter().any(|b| *b != b'0')
            })
    })
}

/// True when `phrase` appears in `haystack` immediately followed by a **nonzero**
/// integer code (optionally negative) — so benign success lines
/// (`exited with code 0`, `Process
/// completed with exit code 0`, common in docker-compose / GitHub Actions logs)
/// don't count as failures, and `exit code 1` no longer matches `exit code 10`
/// only by accident. A phrase with no parseable trailing integer is not a match
/// (conservative: avoids a false jump on ambiguous text).
fn nonzero_exit_after(haystack: &str, phrase: &str) -> bool {
    let phrase_bytes = phrase.as_bytes();
    if phrase_bytes.is_empty() {
        return false;
    }
    haystack
        .as_bytes()
        .windows(phrase_bytes.len())
        .enumerate()
        .any(|(i, window)| {
            if !window.eq_ignore_ascii_case(phrase_bytes) {
                return false;
            }
            let rest = haystack[i + phrase.len()..].trim_start();
            // Signal deaths and Windows NTSTATUS codes print negative
            // (`exit code -1`, `exit code -1073741819`); any nonzero value counts.
            let rest = rest.strip_prefix('-').unwrap_or(rest);
            for byte in rest.bytes() {
                if !byte.is_ascii_digit() {
                    break;
                }
                if byte != b'0' {
                    return true;
                }
            }
            false
        })
}

// --- dispatchable workflows (trigger, Phase B) ----------------------------

/// A dispatchable workflow definition. Drives the trigger prompt when a
/// provider can establish that the workflow supports manual dispatch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiWorkflow {
    pub id: String,
    pub name: String,
    /// Repo-relative source path, when known (`.github/workflows/ci.yml`).
    #[serde(default)]
    pub path: String,
    /// True only when the provider verified manual dispatch support. False also
    /// covers unknown support when the provider cannot expose trigger evidence.
    #[serde(default)]
    pub dispatchable: bool,
    #[serde(default)]
    pub inputs: Vec<WorkflowInput>,
}

/// One declared input of a dispatchable workflow.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowInput {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub default: Option<String>,
    /// string | boolean | choice | environment | number
    #[serde(default)]
    pub input_type: String,
    /// Allowed values, for `choice`.
    #[serde(default)]
    pub options: Vec<String>,
}

/// Scope of a re-run request (Phase B mutation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RerunScope {
    /// Re-run every job in the run.
    All,
    /// Re-run only the failed jobs.
    Failed,
    /// Re-run the failed and canceled jobs (GitLab pipeline retry).
    FailedOrCanceled,
}

/// Which trait operations a provider actually supports — so a provider can
/// decline mutations it can't perform and the UI hides the corresponding keys.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CiCaps {
    pub logs: bool,
    pub steps: bool,
    pub trigger: bool,
    /// Supports at least one rerun scope.
    pub rerun: bool,
    /// Can re-run every job ([`RerunScope::All`]).
    #[serde(default)]
    pub rerun_all: bool,
    /// Can re-run *only the failed jobs* ([`RerunScope::Failed`]). GitHub can
    /// (`gh run rerun --failed`); GitLab's pipeline `retry` also retries
    /// canceled jobs, so it is exposed separately as
    /// [`RerunScope::FailedOrCanceled`].
    #[serde(default)]
    pub rerun_failed: bool,
    /// Can retry failed and canceled jobs together ([`RerunScope::FailedOrCanceled`]).
    #[serde(default)]
    pub rerun_failed_or_canceled: bool,
    pub cancel: bool,
}

impl CiCaps {
    /// Whether this provider supports the exact requested rerun operation.
    pub fn supports(&self, scope: RerunScope) -> bool {
        self.rerun
            && match scope {
                RerunScope::All => self.rerun_all,
                RerunScope::Failed => self.rerun_failed,
                RerunScope::FailedOrCanceled => self.rerun_failed_or_canceled,
            }
    }
}

// --- provider errors (mirrors github::GhError) ----------------------------

/// Distinguishable CI-provider failure modes, mapped to readable panel states
/// so the UI never crashes (same contract as [`crate::forge::ForgeError`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CiError {
    /// The provider's CLI/binary isn't installed.
    NotInstalled,
    /// No token / not logged in.
    NotAuthenticated,
    /// No server URL / provider not configured for this worktree.
    NotConfigured,
    /// No runs / pipeline / build found.
    NotFound,
    /// API rate limited.
    RateLimited,
    /// Transient network failure (DNS/TLS/connect/timeout) — the provider is
    /// unreachable, distinct from a config/auth issue. Feeds the connectivity
    /// holder + lets the UI show "CI unreachable" rather than a hard error.
    Offline,
    /// The provider cannot perform this exact operation.
    Unsupported(String),
    /// Provider output exceeded a bounded response budget.
    TooLarge(String),
    /// Provider output was not valid JSON or did not have the expected shape.
    Malformed(String),
    Other(String),
}

impl CiError {
    pub fn message(&self) -> String {
        match self {
            CiError::NotInstalled => "CI provider CLI not installed".into(),
            CiError::NotAuthenticated => "CI provider not authenticated".into(),
            CiError::NotConfigured => "no CI provider configured for this worktree".into(),
            CiError::NotFound => "no CI runs found".into(),
            CiError::RateLimited => "CI provider API rate limited".into(),
            CiError::Offline => "CI provider unreachable".into(),
            CiError::Unsupported(message) => message.clone(),
            CiError::TooLarge(message) => message.clone(),
            CiError::Malformed(message) => message.clone(),
            CiError::Other(m) => m.clone(),
        }
    }

    /// Whether this is a transient network error (mirrors
    /// [`crate::seam::SeamError::is_transient`]).
    pub fn is_transient(&self) -> bool {
        matches!(self, CiError::Offline)
    }
}

impl std::fmt::Display for CiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for CiError {}

/// Classify a tool's lowercased stderr into a [`CiError`] (parallels the
/// private `classify` helper in `crate::github`). Pure + tested.
pub fn classify_stderr(stderr: &str) -> CiError {
    // Missing binaries are represented by the typed spawn error, not inferred
    // from stderr emitted by a successfully started CLI.
    let s = stderr.to_ascii_lowercase();
    if s.contains("unauthorized")
        || s.contains("authentication")
        || s.contains("not logged")
        || s.contains("bad credentials")
        || s.contains("invalid token")
        || s.contains("invalid_token")
        || s.contains("token expired")
        || s.contains("token has expired")
        || s.contains("token is expired")
        || s.contains("token was revoked")
        || s.contains("token has been revoked")
        || has_http_status(&s, "401")
    {
        CiError::NotAuthenticated
    } else if s.contains("rate limit")
        || s.contains("api rate")
        || s.contains("too many requests")
        || has_http_status(&s, "429")
    {
        CiError::RateLimited
    } else if s.contains("error connecting to")
        || s.contains("could not resolve host")
        || s.contains("no such host")
        || s.contains("connection refused")
        || s.contains("network is unreachable")
        || s.contains("i/o timeout")
        || s.contains("check your internet connection")
        || s.contains("tls handshake")
    {
        // Transient network failure — distinct from Other so the UI can show
        // "CI unreachable" and the connectivity holder can flip offline.
        CiError::Offline
    } else if has_http_status(&s, "404") || s.contains("404 project not found") {
        CiError::NotFound
    } else {
        CiError::Other(stderr.trim().to_string())
    }
}

/// Recognise status codes in an HTTP diagnostic, avoiding incidental digits
/// in project URLs and parser positions (for example `position 429`).
fn has_http_status(stderr: &str, code: &str) -> bool {
    stderr.lines().any(|line| {
        let http_response =
            line.contains(&format!("http {code}")) || line.contains(&format!("http/1.1 {code}"));
        let provider_request = ["get ", "post ", "put ", "patch ", "delete "]
            .iter()
            .any(|method| line.starts_with(method) && line.contains(&format!(": {code} ")));
        http_response || provider_request
    })
}

// --- repo CI-config detection ("how is the repo looking") -----------------

/// A CI system a repo can be configured for. The provider *kind*; the concrete
/// server endpoint/token come from `[ci]` config in [`crate::config`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiSystem {
    GithubActions,
    GitlabCi,
    Drone,
    Woodpecker,
    Jenkins,
    Argo,
    /// A resident plugin backend bridged over `provider.call` (seam "ci");
    /// never detected from repo files or selected by `[ci] provider` yet.
    Plugin,
}

impl CiSystem {
    pub fn label(self) -> &'static str {
        match self {
            CiSystem::GithubActions => "GitHub Actions",
            CiSystem::GitlabCi => "GitLab CI",
            CiSystem::Drone => "Drone",
            CiSystem::Woodpecker => "Woodpecker",
            CiSystem::Jenkins => "Jenkins",
            CiSystem::Argo => "Argo",
            CiSystem::Plugin => "Plugin CI",
        }
    }
}

/// One detected CI configuration: the system + the repo-relative file(s) that
/// evidence it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiConfig {
    pub system: CiSystem,
    pub files: Vec<String>,
}

/// Classify a list of repo-relative paths (forward-slash separated) into the CI
/// systems they configure. Pure — the FS walk lives in [`detect_ci_configs`],
/// so this gets full unit coverage (the `token_from`/`resolve_token` split).
pub fn classify_ci_files(paths: &[String]) -> Vec<CiConfig> {
    use CiSystem::*;
    // Preserve a stable, meaningful order regardless of input ordering.
    let order = [GithubActions, GitlabCi, Drone, Woodpecker, Jenkins, Argo];
    let mut hits: Vec<(CiSystem, Vec<String>)> = order.iter().map(|s| (*s, Vec::new())).collect();

    let push = |hits: &mut Vec<(CiSystem, Vec<String>)>, sys: CiSystem, p: &str| {
        if let Some(entry) = hits.iter_mut().find(|(s, _)| *s == sys) {
            entry.1.push(p.to_string());
        }
    };

    for raw in paths {
        let p = raw.trim_start_matches("./");
        let lower = p.to_ascii_lowercase();
        let is_yaml = lower.ends_with(".yml") || lower.ends_with(".yaml");
        if (p.starts_with(".github/workflows/")) && is_yaml {
            push(&mut hits, GithubActions, p);
        } else if lower == ".gitlab-ci.yml" {
            push(&mut hits, GitlabCi, p);
        } else if lower == ".drone.yml" || lower == ".drone.yaml" {
            push(&mut hits, Drone, p);
        } else if lower == ".woodpecker.yml"
            || lower == ".woodpecker.yaml"
            || (p.starts_with(".woodpecker/") && is_yaml)
        {
            push(&mut hits, Woodpecker, p);
        } else if p == "Jenkinsfile" || lower.ends_with("/jenkinsfile") || lower == "jenkinsfile" {
            push(&mut hits, Jenkins, p);
        } else if p.starts_with(".argo/") && is_yaml {
            push(&mut hits, Argo, p);
        }
    }

    hits.into_iter()
        .filter(|(_, files)| !files.is_empty())
        .map(|(system, files)| CiConfig { system, files })
        .collect()
}

/// Detect which CI systems a worktree is configured for, by well-known files.
/// Best-effort filesystem read rooted at `repo_root`; a missing repo or
/// unreadable dir simply yields fewer hits — never errors. The pure
/// classification is [`classify_ci_files`].
pub fn detect_ci_configs(repo_root: &Path) -> Vec<CiConfig> {
    let mut paths = Vec::new();
    let mut add_if = |rel: &str| {
        if repo_root.join(rel).exists() {
            paths.push(rel.to_string());
        }
    };
    add_if(".gitlab-ci.yml");
    add_if(".drone.yml");
    add_if(".drone.yaml");
    add_if(".woodpecker.yml");
    add_if(".woodpecker.yaml");
    add_if("Jenkinsfile");

    // Directory globs: .github/workflows, .woodpecker, .argo.
    for dir in [".github/workflows", ".woodpecker", ".argo"] {
        if let Ok(entries) = std::fs::read_dir(repo_root.join(dir)) {
            for e in entries.flatten() {
                if let Some(name) = e.file_name().to_str() {
                    paths.push(format!("{dir}/{name}"));
                }
            }
        }
    }
    classify_ci_files(&paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A summary that reports zero failures (Maven Surefire, JUnit) is a
    /// success line; a bare `failures:` heading or a nonzero count is not.
    #[test]
    fn zero_failure_summaries_are_not_failure_lines() {
        for ok in [
            "Tests run: 12, Failures: 0, Errors: 0, Skipped: 1",
            "[INFO] Tests run: 3, Failures: 0",
            "failures:0",
            "Failures:   000",
        ] {
            assert!(!line_is_failure(ok), "{ok:?}");
        }
        for bad in [
            "failures:",
            "Tests run: 12, Failures: 2, Errors: 0, Skipped: 1",
            "Failures: 10",
            "failures: 0, failures: 3",
            "failures: test_a, test_b",
            "[ERROR] Tests run: 1, Failures: 0, Errors: 1, Skipped: 0",
            "Tests run: 1, Failures: 0, Errors: 2",
        ] {
            assert!(line_is_failure(bad), "{bad:?}");
        }
        let log = CiLog {
            text: "Tests run: 1, Failures: 0\nerror: boom\n".into(),
            truncated: false,
        };
        assert_eq!(log.first_failure_line(), Some(1));
        let error_log = CiLog {
            text: concat!(
                "Tests run: 1, Failures: 0, Errors: 0, Skipped: 0\n",
                "[ERROR] Tests run: 1, Failures: 0, Errors: 1, Skipped: 0\n",
            )
            .into(),
            truncated: false,
        };
        assert_eq!(error_log.first_failure_line(), Some(1));
    }

    #[test]
    fn run_cache_keeps_discard_counts_and_reads_legacy_arrays() {
        let current = decode_run_cache(r#"{"runs":[],"discarded_rows":3}"#).unwrap();
        assert!(current.runs.is_empty());
        assert_eq!(current.discarded_rows, 3);

        let legacy = decode_run_cache("[]").unwrap();
        assert!(legacy.runs.is_empty());
        assert_eq!(legacy.discarded_rows, 0);
    }

    #[test]
    fn run_cache_context_round_trips_and_legacy_rows_have_none() {
        let cache = CiRunCache {
            context: "github:github.com/o/r".into(),
            ..CiRunCache::default()
        };
        let json = serde_json::to_string(&cache).unwrap();
        assert_eq!(decode_run_cache(&json).unwrap().context, cache.context);
        assert_eq!(decode_run_cache("[]").unwrap().context, "");
        assert_eq!(
            decode_run_cache(r#"{"runs":[],"discarded_rows":0}"#)
                .unwrap()
                .context,
            ""
        );
    }

    #[test]
    fn cache_context_matches_requires_a_known_equal_context() {
        assert!(cache_context_matches(
            "github:github.com/o/r",
            Some("github:github.com/o/r")
        ));
        assert!(!cache_context_matches(
            "github:github.com/o/a",
            Some("github:github.com/o/b")
        ));
        assert!(!cache_context_matches("", Some("github:github.com/o/r")));
        assert!(!cache_context_matches("github:github.com/o/r", None));
        assert!(!cache_context_matches("github:github.com/o/r", Some("")));
    }

    #[test]
    fn cache_branch_matches_requires_a_known_equal_branch() {
        assert!(cache_branch_matches("main", Some("main")));
        assert!(!cache_branch_matches("other", Some("main")));
        assert!(!cache_branch_matches("", Some("main")));
        assert!(!cache_branch_matches("main", None));
        assert!(!cache_branch_matches("", Some("")));
        assert!(!cache_branch_matches("HEAD", Some("HEAD")));
        assert!(!cache_branch_matches("Main", Some("main")));
    }

    #[test]
    fn foreign_cache_note_names_the_cached_branch() {
        assert_eq!(
            foreign_cache_note("b", "a").as_deref(),
            Some("CI cache is for branch 'b'; refresh pending (g)")
        );
        assert_eq!(
            foreign_cache_note("", "a").as_deref(),
            Some("CI cache branch is unknown; refresh pending (g)")
        );
        assert_eq!(foreign_cache_note("a", "a"), None);
        assert_eq!(foreign_cache_note("b", ""), None);
        assert_eq!(foreign_cache_note("b", "HEAD"), None);
    }

    #[test]
    fn foreign_context_note_names_the_other_provider_context() {
        assert_eq!(
            foreign_context_note("github:github.com/o/a", Some("github:github.com/o/b")).as_deref(),
            Some("CI cache is for github:github.com/o/a; refresh pending (g)")
        );
        assert_eq!(
            foreign_context_note("", Some("github:github.com/o/b")).as_deref(),
            Some("CI cache provider is unknown; refresh pending (g)")
        );
        assert_eq!(
            foreign_context_note("github:github.com/o/a", Some("github:github.com/o/a")),
            None
        );
        assert_eq!(
            foreign_context_note("anything", None).as_deref(),
            Some("CI provider context is unavailable; cached state is not current")
        );
        assert_eq!(
            foreign_context_note("anything", Some("")).as_deref(),
            Some("CI provider context is unavailable; cached state is not current")
        );
    }

    #[test]
    fn github_state_mapping() {
        assert_eq!(CiState::from_github("queued", None), CiState::Pending);
        assert_eq!(CiState::from_github("in_progress", None), CiState::Running);
        assert_eq!(
            CiState::from_github("completed", Some("success")),
            CiState::Pass
        );
        assert_eq!(
            CiState::from_github("completed", Some("failure")),
            CiState::Fail
        );
        assert_eq!(
            CiState::from_github("completed", Some("timed_out")),
            CiState::Fail
        );
        assert_eq!(
            CiState::from_github("completed", Some("cancelled")),
            CiState::Cancelled
        );
        assert_eq!(
            CiState::from_github("completed", Some("skipped")),
            CiState::Skipped
        );
        assert_eq!(
            CiState::from_github("completed", Some("neutral")),
            CiState::Skipped
        );
        // completed but no conclusion yet → not done
        assert_eq!(CiState::from_github("completed", None), CiState::Pending);
        // case-insensitivity
        assert_eq!(CiState::from_github("IN_PROGRESS", None), CiState::Running);
    }

    #[test]
    fn gitlab_state_mapping() {
        assert_eq!(CiState::from_gitlab("success"), CiState::Pass);
        assert_eq!(CiState::from_gitlab("failed"), CiState::Fail);
        assert_eq!(CiState::from_gitlab("running"), CiState::Running);
        assert_eq!(CiState::from_gitlab("canceled"), CiState::Cancelled);
        // A started job being cancelled or awaiting a callback has begun.
        assert_eq!(CiState::from_gitlab("canceling"), CiState::Running);
        assert_eq!(
            CiState::from_gitlab("waiting_for_callback"),
            CiState::Running
        );
        assert_eq!(CiState::from_gitlab("manual"), CiState::Skipped);
        assert_eq!(CiState::from_gitlab("created"), CiState::Pending);
        assert_eq!(CiState::from_gitlab("anything-else"), CiState::Pending);
    }

    #[test]
    fn state_predicates() {
        assert!(!CiState::Pending.is_terminal());
        assert!(!CiState::Running.is_terminal());
        assert!(CiState::Pass.is_terminal());
        assert!(CiState::Fail.is_terminal());
        assert!(CiState::Cancelled.is_terminal());
        assert!(CiState::Skipped.is_terminal());
        assert!(CiState::Fail.is_failure());
        assert!(!CiState::Cancelled.is_failure());
        assert_eq!(CiState::default(), CiState::Pending);
    }

    #[test]
    fn summary_counts() {
        let states = [
            CiState::Pass,
            CiState::Pass,
            CiState::Fail,
            CiState::Running,
            CiState::Pending,
            CiState::Cancelled,
            CiState::Skipped,
        ];
        let s = summarize(states.iter());
        assert_eq!(s.total, 7);
        assert_eq!(s.passed, 2);
        assert_eq!(s.failed, 1);
        assert_eq!(s.running, 1);
        assert_eq!(s.pending, 1);
        assert_eq!(s.other, 2);
        assert_eq!(summarize([].iter()), CiSummary::default());
    }

    fn run_named(id: &str, name: &str, state: CiState) -> CiRun {
        CiRun {
            id: id.into(),
            name: name.into(),
            state,
            ..Default::default()
        }
    }

    #[test]
    fn latest_per_workflow_dedupes_history() {
        // Newest-first, as providers list them.
        let runs = vec![
            run_named("100", "ci", CiState::Pass),
            run_named("99", "docs", CiState::Running),
            run_named("98", "ci", CiState::Fail),
            run_named("97", "ci", CiState::Fail),
            run_named("96", "docs", CiState::Fail),
        ];
        let latest = latest_per_workflow(&runs);
        let ids: Vec<&str> = latest.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["100", "99"]); // one per workflow, order preserved
        assert!(latest_per_workflow(&[]).is_empty());
    }

    #[test]
    fn fanout_tie_prefers_the_failing_sibling() {
        // Dependabot shape: three sibling runs of one workflow, all created in
        // the same second, one failing — the failing one must represent the
        // workflow regardless of the API's arbitrary tie order.
        let at = Some("2026-08-20T23:53:45Z".to_string());
        let mk = |id: &str, state: CiState| CiRun {
            id: id.into(),
            name: "Dependabot Updates".into(),
            state,
            started_at: at.clone(),
            ..Default::default()
        };
        let runs = vec![
            mk("3", CiState::Pass),
            mk("2", CiState::Fail),
            mk("1", CiState::Pass),
        ];
        let latest = latest_per_workflow(&runs);
        assert_eq!(latest.len(), 1);
        assert_eq!(latest[0].id, "2");
        let cur = current_summary(&runs);
        assert_eq!((cur.failed, cur.passed, cur.total), (1, 0, 1));

        // A failing run in a DIFFERENT (older) second is history, not a tie —
        // the newest run still represents the workflow.
        let mut runs = vec![mk("5", CiState::Pass)];
        runs.push(CiRun {
            started_at: Some("2026-08-20T20:00:00Z".into()),
            ..mk("4", CiState::Fail)
        });
        assert_eq!(latest_per_workflow(&runs)[0].id, "5");

        // Runs without timestamps never tie (no false representative swap).
        let untimed = vec![
            CiRun {
                started_at: None,
                ..mk("7", CiState::Pass)
            },
            CiRun {
                started_at: None,
                ..mk("6", CiState::Fail)
            },
        ];
        assert_eq!(latest_per_workflow(&untimed)[0].id, "7");
    }

    #[test]
    fn current_summary_reflects_now_not_history() {
        // The "16 failed" regression: a wall of old failures, but every
        // workflow's most recent run is green → the rollup is quiet.
        let mut runs = vec![
            run_named("100", "ci", CiState::Pass),
            run_named("99", "docs", CiState::Pass),
        ];
        for i in 0..16 {
            runs.push(run_named(&format!("{}", 98 - i), "ci", CiState::Fail));
        }
        assert_eq!(summarize(runs.iter().map(|r| &r.state)).failed, 16);
        let cur = current_summary(&runs);
        assert_eq!(cur.failed, 0);
        assert_eq!(cur.passed, 2);
        assert_eq!(cur.total, 2);

        // …and a currently-failing workflow still counts exactly once.
        runs.insert(0, run_named("101", "lint", CiState::Fail));
        let cur = current_summary(&runs);
        assert_eq!(cur.failed, 1);
        assert_eq!(cur.total, 3);
    }

    #[test]
    fn workflow_key_folds_synthesized_gitlab_names() {
        // Unnamed GitLab pipelines get a unique "pipeline #<id>" display name;
        // they all fold onto one key so only the newest pipeline counts.
        let runs = vec![
            run_named("12", "pipeline #12", CiState::Pass),
            run_named("11", "pipeline #11", CiState::Fail),
            run_named("10", "pipeline #10", CiState::Fail),
        ];
        assert_eq!(runs[0].workflow_key(), "");
        let cur = current_summary(&runs);
        assert_eq!(cur.total, 1);
        assert_eq!(cur.failed, 0);
        assert_eq!(cur.passed, 1);

        // A *named* pipeline keeps its own identity, even if it looks similar.
        let named = run_named("9", "pipeline #8", CiState::Fail); // id mismatch
        assert_eq!(named.workflow_key(), "pipeline #8");
        let real = run_named("7", "deploy", CiState::Fail);
        assert_eq!(real.workflow_key(), "deploy");
    }

    #[test]
    fn epoch_secs_parses_rfc3339_and_rejects_junk() {
        // Feeds the attention model's `since` for a failing CI run, so a bad
        // stamp must degrade to "no honest time" rather than a bogus one.
        assert_eq!(epoch_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(epoch_secs("2026-06-25T10:00:00Z"), Some(1_782_381_600));
        // Offsets normalize to UTC.
        assert_eq!(
            epoch_secs("2026-06-25T12:00:00+02:00"),
            epoch_secs("2026-06-25T10:00:00Z")
        );
        for junk in ["", "nonsense", "2026-06-25", "2026-13-99T99:99:99Z"] {
            assert_eq!(epoch_secs(junk), None, "{junk:?}");
        }
    }

    #[test]
    fn durations() {
        let start = "2026-06-25T10:00:00Z";
        let finish = "2026-06-25T10:01:30Z";
        assert_eq!(duration_secs(Some(start), Some(finish), 0), Some(90));
        // still running: measure against `now`
        let now = chrono::DateTime::parse_from_rfc3339("2026-06-25T10:00:10Z")
            .unwrap()
            .timestamp();
        assert_eq!(duration_secs(Some(start), None, now), Some(10));
        // clamps negatives to zero
        assert_eq!(duration_secs(Some(finish), Some(start), 0), Some(0));
        // no start → None
        assert_eq!(duration_secs(None, Some(finish), 0), None);
        // unparseable → None
        assert_eq!(duration_secs(Some("nonsense"), None, 0), None);

        let run = CiRun {
            started_at: Some(start.into()),
            finished_at: Some(finish.into()),
            ..Default::default()
        };
        assert_eq!(run.duration_secs(0), Some(90));
        let job = CiJob {
            started_at: Some(start.into()),
            finished_at: Some(finish.into()),
            ..Default::default()
        };
        assert_eq!(job.duration_secs(0), Some(90));
    }

    #[test]
    fn log_failure_scan() {
        let log = CiLog {
            text: "Compiling foo\nRunning tests\n##[error]Process completed with exit code 1\ndone"
                .into(),
            truncated: false,
        };
        assert_eq!(log.first_failure_line(), Some(2));

        let clean = CiLog {
            text: "all good\nfinished".into(),
            truncated: false,
        };
        assert_eq!(clean.first_failure_line(), None);
        assert_eq!(CiLog::default().first_failure_line(), None);

        assert!(line_is_failure("##[error]Something broke"));
        assert!(line_is_failure("  error: cannot find symbol"));
        assert!(line_is_failure("fatal: not a git repository"));
        assert!(line_is_failure("thread 'main' panicked at src/lib.rs:1"));
        assert!(line_is_failure("Test failed: assertion"));
        assert!(line_is_failure("npm exited with code 7"));
        assert!(!line_is_failure("no errors here"));
        assert!(!line_is_failure("warning: deprecated"));
        assert!(!line_is_failure(""));
    }

    /// Success lines that echo an exit *phrase* with a zero code (routine in
    /// docker-compose / GitHub-Actions logs) must NOT count as failures, and the
    /// nonzero-code paths still do. Regression for the audit finding where
    /// "exited with code 0" / "process completed with exit code 0" jumped
    /// jump-to-failure to a benign line.
    #[test]
    fn exit_code_zero_is_not_a_failure() {
        // Zero-code success lines: not failures.
        assert!(!line_is_failure("web_1 exited with code 0"));
        assert!(!line_is_failure("Process completed with exit code 0"));
        assert!(!line_is_failure("container exited with code 0"));
        assert!(!line_is_failure("job finished, exit code 0"));

        // Nonzero codes still trip it, in every phrasing.
        assert!(line_is_failure("db_1 exited with code 137"));
        assert!(line_is_failure("Process completed with exit code 2"));
        assert!(line_is_failure("step failed with exit code 1"));
        assert!(line_is_failure(
            "Process completed with exit code -1073741819"
        ));
        assert!(!line_is_failure("Process completed with exit code -0"));

        // "exit code 1" no longer matches "exit code 10" only by accident: both
        // are nonzero and both correctly count.
        assert!(line_is_failure("exit code 10"));

        // A phrase with no parseable trailing code is conservatively ignored.
        assert!(!line_is_failure("see exit code documentation"));
        // Negative codes (signal deaths, Windows NTSTATUS) are failures too.
        assert!(line_is_failure("Process completed with exit code -1"));
        assert!(line_is_failure(
            "Process completed with exit code -1073741819"
        ));
        assert!(line_is_failure("exited with code -9"));
        assert!(!line_is_failure("exit code -0"));
        assert!(!line_is_failure("exit code -"));
        // A code too large for u64 is still a nonzero code.
        assert!(line_is_failure("exit code 99999999999999999999999"));

        // first_failure_line skips the benign code-0 line and lands on the real
        // failure further down.
        let log = CiLog {
            text: "web_1 exited with code 0\nstill running\ndb_1 exited with code 1\ndone".into(),
            truncated: false,
        };
        assert_eq!(log.first_failure_line(), Some(2));
    }

    #[test]
    fn error_classification_and_messages() {
        // A missing CLI is the typed spawn error, not inferred from stderr.
        assert_eq!(
            classify_stderr("command not found: glab"),
            CiError::Other("command not found: glab".into())
        );
        assert_eq!(
            classify_stderr("HTTP 401 Unauthorized"),
            CiError::NotAuthenticated
        );
        assert_eq!(
            classify_stderr("invalid token provided"),
            CiError::NotAuthenticated
        );
        assert_eq!(
            classify_stderr("API rate limit exceeded"),
            CiError::RateLimited
        );
        assert_eq!(classify_stderr("404 project not found"), CiError::NotFound);
        // Provider auth phrases still classify as unauthenticated.
        for s in [
            "HTTP 401: Bad credentials (https://api.github.com/graphql)",
            "error: token has expired",
            "invalid_token",
        ] {
            assert_eq!(classify_stderr(s), CiError::NotAuthenticated, "{s:?}");
        }
        // GitLab rate limiting.
        assert_eq!(
            classify_stderr("GET https://gitlab.com/api/v4/projects/401: 429 Too Many Requests"),
            CiError::RateLimited
        );
    }

    #[test]
    fn stderr_classification_is_not_fooled_by_incidental_words() {
        // A JSON parse error mentions "token" but is not an auth failure.
        assert_eq!(
            classify_stderr("unexpected token in JSON at position 0"),
            CiError::Other("unexpected token in JSON at position 0".into())
        );
        // A missing input file is not a missing CLI.
        assert_eq!(
            classify_stderr("open .gitlab-ci.yml: no such file or directory"),
            CiError::Other("open .gitlab-ci.yml: no such file or directory".into())
        );
        for s in [
            "glab: command not found",
            "glab: executable file not found in $PATH",
            "unexpected token in JSON at position 429",
            "project 401 was not found",
        ] {
            assert_eq!(classify_stderr(s), CiError::Other(s.into()), "{s:?}");
        }
        // Transient network failures classify as Offline (before the 404 branch).
        for s in [
            "error connecting to api.github.com",
            "could not resolve host: gitlab.com",
            "connection refused",
            "network is unreachable",
            "dial tcp: i/o timeout",
            "tls handshake timeout",
        ] {
            assert_eq!(classify_stderr(s), CiError::Offline, "{s:?}");
        }
        assert!(CiError::Offline.is_transient());
        assert!(!CiError::NotAuthenticated.is_transient());
        match classify_stderr("boom") {
            CiError::Other(m) => assert_eq!(m, "boom"),
            other => panic!("unexpected {other:?}"),
        }
        // every message renders
        for e in [
            CiError::NotInstalled,
            CiError::NotAuthenticated,
            CiError::NotConfigured,
            CiError::NotFound,
            CiError::RateLimited,
            CiError::Offline,
            CiError::Unsupported("x".into()),
            CiError::TooLarge("x".into()),
            CiError::Malformed("x".into()),
            CiError::Other("x".into()),
        ] {
            assert!(!e.message().is_empty());
            assert_eq!(e.to_string(), e.message());
        }
    }

    /// HTTP status codes are matched only in HTTP diagnostics: a run id or port
    /// that merely contains `401`/`404` must not decide the classification.
    #[test]
    fn status_codes_inside_longer_numbers_do_not_classify() {
        assert_eq!(
            classify_stderr(
                "failed to get run: HTTP 404: Not Found (https://api.github.com/repos/o/r/actions/runs/14012345)"
            ),
            CiError::NotFound
        );
        assert_eq!(
            classify_stderr("job 94017 failed: exit status 2"),
            CiError::Other("job 94017 failed: exit status 2".into())
        );
        assert_eq!(
            classify_stderr("pipeline 1404 is still running"),
            CiError::Other("pipeline 1404 is still running".into())
        );
        // Whole status codes still classify, at either end or before ':'.
        assert_eq!(
            classify_stderr("HTTP 401: Bad credentials"),
            CiError::NotAuthenticated
        );
        // Bare numbers are not HTTP diagnostics under `has_http_status`.
        assert_eq!(classify_stderr("gh: HTTP 404"), CiError::NotFound);
    }

    #[test]
    fn ci_file_classification() {
        let paths: Vec<String> = [
            ".github/workflows/ci.yml",
            ".github/workflows/release.yaml",
            ".github/workflows/README.md", // ignored (not yaml)
            ".gitlab-ci.yml",
            ".drone.yml",
            ".woodpecker.yml",
            ".woodpecker/lint.yml",
            "Jenkinsfile",
            ".argo/build.yaml",
            "src/main.rs", // ignored
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();

        let cfgs = classify_ci_files(&paths);
        let systems: Vec<CiSystem> = cfgs.iter().map(|c| c.system).collect();
        assert_eq!(
            systems,
            vec![
                CiSystem::GithubActions,
                CiSystem::GitlabCi,
                CiSystem::Drone,
                CiSystem::Woodpecker,
                CiSystem::Jenkins,
                CiSystem::Argo,
            ]
        );
        let gha = cfgs
            .iter()
            .find(|c| c.system == CiSystem::GithubActions)
            .unwrap();
        assert_eq!(gha.files.len(), 2); // .md excluded
        let wp = cfgs
            .iter()
            .find(|c| c.system == CiSystem::Woodpecker)
            .unwrap();
        assert_eq!(wp.files.len(), 2); // root + dir
        assert!(classify_ci_files(&[]).is_empty());
        assert!(classify_ci_files(&["src/main.rs".to_string()]).is_empty());

        // labels are non-empty for every system
        for sys in systems {
            assert!(!sys.label().is_empty());
        }
    }

    #[test]
    fn detect_ci_configs_walks_the_worktree() {
        let root = std::env::temp_dir().join(format!("tg-ci-detect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root); // best-effort: test cleanup: scratch removal must never fail the test
        // Missing repo → empty, never errors.
        assert!(detect_ci_configs(&root).is_empty());

        std::fs::create_dir_all(root.join(".github/workflows")).unwrap();
        std::fs::write(root.join(".github/workflows/ci.yml"), "on: push").unwrap();
        std::fs::write(root.join(".github/workflows/notes.md"), "x").unwrap(); // ignored
        std::fs::write(root.join(".gitlab-ci.yml"), "stages: []").unwrap();
        std::fs::write(root.join("Jenkinsfile"), "pipeline {}").unwrap();
        std::fs::create_dir_all(root.join(".woodpecker")).unwrap();
        std::fs::write(root.join(".woodpecker/lint.yml"), "steps: {}").unwrap();

        let cfgs = detect_ci_configs(&root);
        let systems: std::collections::HashSet<CiSystem> = cfgs.iter().map(|c| c.system).collect();
        assert!(systems.contains(&CiSystem::GithubActions));
        assert!(systems.contains(&CiSystem::GitlabCi));
        assert!(systems.contains(&CiSystem::Jenkins));
        assert!(systems.contains(&CiSystem::Woodpecker));
        // The non-yaml workflow file is excluded.
        let gha = cfgs
            .iter()
            .find(|c| c.system == CiSystem::GithubActions)
            .unwrap();
        assert_eq!(gha.files.len(), 1);

        let _ = std::fs::remove_dir_all(&root); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn ci_state_serde_roundtrip() {
        let json = serde_json::to_string(&CiState::Pass).unwrap();
        assert_eq!(json, "\"pass\"");
        let back: CiState = serde_json::from_str("\"running\"").unwrap();
        assert_eq!(back, CiState::Running);
        // a full run round-trips (cache contract)
        let run = CiRun {
            id: "42".into(),
            name: "CI".into(),
            state: CiState::Fail,
            jobs: vec![CiJob {
                id: "j1".into(),
                name: "build".into(),
                state: CiState::Fail,
                steps: vec![CiStep {
                    name: "compile".into(),
                    state: CiState::Fail,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let s = serde_json::to_string(&run).unwrap();
        let back: CiRun = serde_json::from_str(&s).unwrap();
        assert_eq!(back.id, "42");
        assert_eq!(back.jobs[0].steps[0].state, CiState::Fail);
    }

    #[test]
    fn rerun_scope_caps_supports_reads_each_flag() {
        let scopes = [
            RerunScope::All,
            RerunScope::Failed,
            RerunScope::FailedOrCanceled,
        ];
        assert!(
            scopes
                .iter()
                .all(|scope| !CiCaps::default().supports(*scope))
        );
        for scope in scopes {
            let caps = match scope {
                RerunScope::All => CiCaps {
                    rerun: true,
                    rerun_all: true,
                    ..CiCaps::default()
                },
                RerunScope::Failed => CiCaps {
                    rerun: true,
                    rerun_failed: true,
                    ..CiCaps::default()
                },
                RerunScope::FailedOrCanceled => CiCaps {
                    rerun: true,
                    rerun_failed_or_canceled: true,
                    ..CiCaps::default()
                },
            };
            assert!(caps.supports(scope), "{scope:?}");
            assert!(
                !CiCaps {
                    rerun: false,
                    ..caps
                }
                .supports(scope)
            );
        }
    }

    #[test]
    fn rerun_scope_caps_deserialize_old_json_without_new_flags() {
        let caps: CiCaps = serde_json::from_str(
            r#"{"logs":true,"steps":true,"trigger":false,"rerun":true,"rerun_failed":true,"cancel":false}"#,
        )
        .unwrap();
        assert!(!caps.rerun_all);
        assert!(!caps.rerun_failed_or_canceled);
    }
}
