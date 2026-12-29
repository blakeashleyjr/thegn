//! CI/CD provider seam (AV group). The cross-provider sibling of
//! [`crate::forge`]: a [`CiProvider`] trait normalizing run history / job-step
//! drilldown / logs / trigger·rerun·cancel onto thegn-core's
//! [`thegn_core::ci`] model, with per-provider impls that degrade
//! native→CLI→error just like the forge's `GithubNative`→`GithubCli` ladder
//! ("a gap is slower or unavailable, never broken").
//!
//! Phase A ships GitHub Actions (via the `gh` CLI, reusing the user's `gh`
//! auth) and GitLab CI (via `glab` + the GitLab API), routed as a
//! `Box<dyn CiProvider>` ([`CiClient`]).
//!
//! Every subprocess call is blocking; callers invoke these from a
//! `spawn_blocking` task (the host's hydration seam), exactly as the `gh`
//! backend is driven.

use thegn_core::ci::{
    CiCaps, CiError, CiJob, CiLog, CiRun, CiState, CiStep, CiSystem, CiWorkflow, RerunScope,
    classify_stderr,
};
use thegn_core::config::{CiConfig, CiProviderKind};
use thegn_core::remote::GitLoc;
use thegn_core::secretref::BareAs;

use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::fmt::Write as _;
#[cfg(test)]
use std::io::Read;
use std::process::Command;
use std::sync::{Arc, atomic::AtomicBool};
use std::time::{Duration, Instant};

/// Provider-side bounds are deliberately finite even before the host applies
/// the user's cache policy.  This protects the blocking provider lane from a
/// job that emits an unbounded log (the configured, usually smaller, bounds
/// are applied again by the cache-facing read paths).
pub(crate) const PROVIDER_LOG_MAX_LINES: usize = 2_000;
pub(crate) const PROVIDER_LOG_MAX_BYTES: usize = 1024 * 1024;

/// Bytes one `LogCollector` retains between `feed` calls (what `held_bytes`
/// measures). Terms, from `feed`:
/// - retained lines: `push_log_line` evicts until `kept_bytes <=
///   PROVIDER_LOG_MAX_BYTES`, and an unmatched-END redaction rewrites each of
///   at most `PROVIDER_LOG_MAX_LINES` lines to the marker plus its line ending,
///   which is still under that cap;
/// - the partial line `line`: `feed` clears it once it reaches
///   `PROVIDER_LOG_MAX_BYTES`;
/// - the PEM marker tail: at most `"-----BEGIN ".len()` bytes.
///
/// Not included: the transient working set while one completed line (at most
/// `PROVIDER_LOG_MAX_BYTES` of input) is redacted and pushed. `ci_log::redact`
/// builds intermediate strings and can expand matched secrets, so that working
/// set is a small multiple of one line and is freed before `feed` returns.
/// `finish` returns the retained lines only, so its text is at most
/// `PROVIDER_LOG_MAX_BYTES`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const LOG_COLLECTOR_PEAK_BYTES: usize =
    2 * PROVIDER_LOG_MAX_BYTES + b"-----BEGIN ".len();
const GITLAB_JOBS_PAGE_SIZE: usize = 100;
const GITLAB_JOBS_MAX_PAGES: usize = 50;
const GITLAB_JOBS_MAX_ROWS: usize = GITLAB_JOBS_PAGE_SIZE * GITLAB_JOBS_MAX_PAGES;
const GITLAB_JOBS_MAX_BYTES: usize = 4 * 1024 * 1024;
const CI_CLI_TIMEOUT: Duration = Duration::from_secs(30);
const CI_LOG_TIMEOUT: Duration = Duration::from_secs(60);
/// One end-to-end deadline for a whole GitLab run detail (pipeline header plus
/// every job page).
const GITLAB_DETAIL_DEADLINE: Duration = CI_LOG_TIMEOUT;
const CI_CLI_MAX_STDOUT: usize = 8 * 1024 * 1024;
const CI_CLI_MAX_STDERR: usize = 64 * 1024;
const PROVIDER_JSON_LIMITS: JsonLimits = JsonLimits {
    bytes: CI_CLI_MAX_STDOUT,
    depth: 32,
    items: 262_144,
    container_items: 65_536,
    string_len: 1024 * 1024,
};
pub(crate) const MAX_PROVIDER_FIELD_BYTES: usize = 4096;
/// Most workflow inputs one trigger may carry (GitHub's own workflow_dispatch
/// ceiling is lower; this bounds the argv a caller can build). A chosen policy
/// ceiling, not a measured value.
pub(crate) const MAX_TRIGGER_INPUTS: usize = 64;

/// A CI/CD backend for one provider. Read methods first; mutations are
/// capability-gated via [`Self::caps`] so a provider can decline what it can't do.
///
/// A blocking seam (provider-seams spec): every implementation is a
/// subprocess (`gh`, `glab`) or a REST call it drives synchronously, so
/// callers run it on a blocking thread and no runtime handle is needed.
/// Object-safe: `provider_for` hands back a `Box<dyn CiProvider>`.
pub trait CiProvider: thegn_core::seam::Probe + Send + Sync {
    /// Which CI system this is.
    fn system(&self) -> CiSystem;

    /// Stable authenticated principal for this provider, if it can be resolved
    /// without exposing a credential. Cache readers fail closed when absent.
    fn authenticated_account(&self, _loc: &GitLoc) -> Option<String> {
        None
    }

    /// Stable, value-free generation for the credential snapshot used by this
    /// client. Providers without generation-aware credentials return `None`.
    fn credential_generation(&self) -> Option<String> {
        None
    }

    /// Recent runs (newest first), optionally filtered to `branch`.
    fn runs(&self, loc: &GitLoc, branch: Option<&str>, limit: usize) -> Result<CiRunList, CiError>;

    /// One run with its jobs (and steps, where the provider exposes them).
    fn run_detail(&self, loc: &GitLoc, run_id: &str) -> Result<CiRunDetail, CiError>;

    /// A job's log text ("why did it fail"). `run_id` is needed by providers
    /// whose job ids aren't globally addressable (GitLab); GitHub ignores it.
    fn logs(&self, loc: &GitLoc, run_id: &str, job_id: &str) -> Result<CiLog, CiError>;

    /// Dispatchable workflow definitions (drives the trigger prompt).
    fn workflows(&self, loc: &GitLoc) -> Result<Vec<CiWorkflow>, CiError>;

    /// Trigger a workflow with `inputs` (`workflow_dispatch`). Phase B.
    fn trigger(
        &self,
        loc: &GitLoc,
        workflow: &str,
        inputs: &[(String, String)],
    ) -> Result<(), CiError>;

    /// Re-run a run. The default is the seam's unsupported optional operation;
    /// providers set the matching `CiCaps` flags only when they override it.
    fn rerun(&self, _loc: &GitLoc, _run_id: &str, _scope: RerunScope) -> Result<(), CiError> {
        Err(CiError::Unsupported(
            "CI provider does not support rerun".to_owned(),
        ))
    }

    /// Cancel an in-flight run. Providers without the matching cap inherit an
    /// explicit unsupported response.
    fn cancel(&self, _loc: &GitLoc, _run_id: &str) -> Result<(), CiError> {
        Err(CiError::Unsupported(
            "CI provider does not support cancel".to_owned(),
        ))
    }

    fn caps(&self) -> CiCaps;
}

/// Provider run history plus rows rejected because their target identifiers
/// were malformed. Consumers preserve this count when presenting a list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CiRunList {
    pub runs: Vec<CiRun>,
    pub discarded_rows: usize,
}

/// A targeted run response plus the number of malformed jobs omitted from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CiRunDetail {
    pub run: CiRun,
    pub discarded_jobs: usize,
    /// None when the provider returned every job; Some when a budget stopped
    /// the listing early or GitLab pages shifted, so `run.jobs` may have gaps
    /// and must not be treated as the whole run.
    pub incomplete: Option<CiDetailIncomplete>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CiDetailIncomplete {
    PageBudget {
        pages: usize,
    },
    RowBudget {
        rows: usize,
    },
    ByteBudget {
        bytes: usize,
    },
    Deadline {
        budget: Duration,
    },
    /// A later page repeated jobs from an earlier one because the job list
    /// changed while it was paged (GitLab pages by offset).
    ShiftedPages,
}

impl CiDetailIncomplete {
    pub fn reason(&self) -> String {
        match self {
            Self::PageBudget { pages } => {
                format!("job list stopped after {pages} pages (page budget)")
            }
            Self::RowBudget { rows } => {
                format!("job list stopped after {rows} rows (row budget)")
            }
            Self::ByteBudget { bytes } => {
                format!("job list stopped after {bytes} bytes (byte budget)")
            }
            Self::Deadline { budget } => {
                let fraction = format!("{:09}", budget.subsec_nanos());
                let fraction = fraction.trim_end_matches('0');
                let seconds = if fraction.is_empty() {
                    budget.as_secs().to_string()
                } else {
                    format!("{}.{fraction}", budget.as_secs())
                };
                format!("job list stopped after {seconds} seconds (time budget)")
            }
            Self::ShiftedPages => "job list changed while it was paged (pages shifted)".to_owned(),
        }
    }
}

impl CiRunDetail {
    pub fn is_complete(&self) -> bool {
        self.incomplete.is_none()
    }
}

// === provider selection ====================================================

/// Pick the concrete CI provider for a worktree from `[ci]` config, resolving
/// `"auto"` by sniffing the git remote then falling back to detected CI files.
/// `None` when CI is disabled, undetected, or the resolved system's kind is
/// `reserved` in `CiProviderKind` (Drone/Woodpecker/Jenkins/Argo) — the
/// caller shows a note. The reserved set is the config enum's, not a second
/// list here: `kind_coverage` below pins that every non-reserved kind
/// constructs a client.
pub fn provider_for(loc: &GitLoc, cfg: &CiConfig) -> Option<CiClient> {
    provider_for_cancellable(loc, cfg, Arc::new(AtomicBool::new(false)))
}

/// Pick the provider and its cache identity from one origin snapshot.
pub fn provider_and_context_for(
    loc: &GitLoc,
    cfg: &CiConfig,
) -> Option<(CiClient, Option<String>)> {
    provider_and_context_for_cancellable(loc, cfg, Arc::new(AtomicBool::new(false)))
}

/// Pick a CI provider whose subprocesses observe the caller-owned cancellation flag.
pub fn provider_for_cancellable(
    loc: &GitLoc,
    cfg: &CiConfig,
    cancel: Arc<AtomicBool>,
) -> Option<CiClient> {
    let origin = origin_url(loc);
    client_for_origin(loc, cfg, origin.as_deref(), cancel, None)
}

/// Pick a cancellable provider and context from the same origin snapshot.
/// GitLab, like GitHub, stays bound to that selection snapshot.
pub fn provider_and_context_for_cancellable(
    loc: &GitLoc,
    cfg: &CiConfig,
    cancel: Arc<AtomicBool>,
) -> Option<(CiClient, Option<String>)> {
    provider_and_context_for_deadline(loc, cfg, cancel, None)
}

/// [`provider_and_context_for_cancellable`] plus an operation deadline: every
/// provider subprocess the client starts has its timeout clipped to the time
/// left before `deadline`, and a call started after it fails without
/// spawning. `None` keeps the per-call timeouts unchanged.
pub fn provider_and_context_for_deadline(
    loc: &GitLoc,
    cfg: &CiConfig,
    cancel: Arc<AtomicBool>,
    deadline: Option<Instant>,
) -> Option<(CiClient, Option<String>)> {
    let origin = origin_url(loc);
    let system = resolve_system_from_origin(loc, cfg, origin.as_deref())?;
    let client = client_for_origin(loc, cfg, origin.as_deref(), cancel, deadline)?;
    let mut context = origin.as_deref().and_then(|origin| {
        client
            .authenticated_account(loc)
            .as_deref()
            .and_then(|account| cache_context_for_account(system, origin, account))
    });
    if let (Some(context), Some(generation)) = (context.as_mut(), client.credential_generation()) {
        context.push_str("#credential:");
        context.push_str(&generation);
    }
    Some((client, context))
}

fn client_for_origin(
    loc: &GitLoc,
    cfg: &CiConfig,
    origin: Option<&str>,
    cancel: Arc<AtomicBool>,
    deadline: Option<Instant>,
) -> Option<CiClient> {
    if cfg.provider == CiProviderKind::None {
        return None;
    }
    let system = resolve_system_from_origin(loc, cfg, origin)?;
    if system == CiSystem::GithubActions {
        // Keep the exact origin snapshot used for provider selection. The
        // authenticated gh call must not re-read a possibly changed remote.
        let remote = origin.and_then(parse_github_remote)?;
        return Some(Box::new(GithubCi {
            remote: Some(remote),
            cancel,
            deadline,
        }));
    }
    if system == CiSystem::GitlabCi {
        let binding = match origin {
            None => GitlabBinding::NoOrigin,
            Some(raw) => match parse_gitlab_remote(raw) {
                Some(remote) => GitlabBinding::Bound(remote),
                None => GitlabBinding::Invalid,
            },
        };
        let mut client = GitlabCi::from_config(cfg, cancel);
        client.binding = binding;
        client.deadline = deadline;
        return Some(Box::new(client));
    }
    client_for_system_with_config_and_cancel(system, cfg, cancel, deadline)
}

/// Stable, account-free cache context for a parsed provider origin.
pub fn cache_context_for(system: CiSystem, origin: &str) -> Option<String> {
    match system {
        CiSystem::GithubActions => parse_github_remote(origin)
            .map(|remote| format!("github:{}/{}", remote.host, remote.repository)),
        CiSystem::GitlabCi => parse_gitlab_remote(origin)
            .map(|remote| format!("gitlab:{}/{}", remote.host, remote.project)),
        _ => None,
    }
}

/// Stable cache context for a parsed provider origin and authenticated account
/// principal. `account` is the provider's user identity (for example, a login
/// or numeric user ID), never a credential or token.
pub fn cache_context_for_account(system: CiSystem, origin: &str, account: &str) -> Option<String> {
    if account.chars().any(char::is_control) {
        return None;
    }
    let account = account.trim();
    if account.is_empty() {
        return None;
    }
    cache_context_for(system, origin).map(|context| format!("{context}#account:{account}"))
}

/// Resolve the current provider context for a cache reader.
pub fn cache_context(loc: &GitLoc, cfg: &CiConfig) -> Option<String> {
    if cfg.provider == CiProviderKind::None {
        return None;
    }
    let origin = origin_url(loc)?;
    let system = resolve_system_from_origin(loc, cfg, Some(&origin))?;
    let client = client_for_origin(
        loc,
        cfg,
        Some(&origin),
        Arc::new(AtomicBool::new(false)),
        None,
    )?;
    let account = client.authenticated_account(loc)?;
    let mut context = cache_context_for_account(system, &origin, &account)?;
    if let Some(generation) = client.credential_generation() {
        context.push_str("#credential:");
        context.push_str(&generation);
    }
    Some(context)
}

/// The system → client factory (pure; `provider_for` adds remote/file sniffing).
pub fn client_for_system(system: CiSystem) -> Option<CiClient> {
    client_for_system_with_config(system, &CiConfig::default())
}

/// System → client factory carrying provider configuration and resolving any
/// configured token once, at construction. The value is injected into the
/// child environment (never argv) for every `glab` call.
pub fn client_for_system_with_config(system: CiSystem, cfg: &CiConfig) -> Option<CiClient> {
    client_for_system_with_config_and_cancel(system, cfg, Arc::new(AtomicBool::new(false)), None)
}

/// Value-free credential mode suitable for an `auto` doctor probe.
pub fn gitlab_credential_note(cfg: &CiConfig) -> &'static str {
    GitlabCredential::from_resolution(
        &cfg.gitlab.token,
        crate::secret::resolve_outcome(&cfg.gitlab.token, BareAs::Literal, "ci:gitlab"),
    )
    .mode_note()
}

fn client_for_system_with_config_and_cancel(
    system: CiSystem,
    cfg: &CiConfig,
    cancel: Arc<AtomicBool>,
    deadline: Option<Instant>,
) -> Option<CiClient> {
    match system {
        CiSystem::GithubActions => Some(Box::new(GithubCi {
            remote: None,
            cancel,
            deadline,
        })),
        CiSystem::GitlabCi => {
            let mut client = GitlabCi::from_config(cfg, cancel);
            client.deadline = deadline;
            Some(Box::new(client))
        }
        CiSystem::Drone
        | CiSystem::Woodpecker
        | CiSystem::Jenkins
        | CiSystem::Argo
        | CiSystem::Plugin => None,
    }
}

/// The kind → system map for explicit (non-`auto`) selections.
pub fn system_for_kind(kind: CiProviderKind) -> Option<CiSystem> {
    match kind {
        CiProviderKind::None | CiProviderKind::Auto => None,
        CiProviderKind::Github => Some(CiSystem::GithubActions),
        CiProviderKind::Gitlab => Some(CiSystem::GitlabCi),
        CiProviderKind::Drone => Some(CiSystem::Drone),
        CiProviderKind::Woodpecker => Some(CiSystem::Woodpecker),
        CiProviderKind::Jenkins => Some(CiSystem::Jenkins),
        CiProviderKind::Argo => Some(CiSystem::Argo),
    }
}

/// Resolve the active [`CiSystem`] for a worktree (pure once the remote URL is
/// in hand). `provider == auto` sniffs the origin host, else honours the config.
pub fn resolve_system(loc: &GitLoc, cfg: &CiConfig) -> Option<CiSystem> {
    if cfg.provider == CiProviderKind::None {
        return None;
    }
    let origin = origin_url(loc);
    resolve_system_from_origin(loc, cfg, origin.as_deref())
}

fn resolve_system_from_origin(
    loc: &GitLoc,
    cfg: &CiConfig,
    origin: Option<&str>,
) -> Option<CiSystem> {
    match cfg.provider {
        CiProviderKind::None => None,
        CiProviderKind::Auto => {
            if let Some(sys) = origin.and_then(system_from_remote_host) {
                return Some(sys);
            }
            // Fall back to detected CI-config files in the worktree.
            if !loc.is_remote()
                && let Some(cfg) =
                    thegn_core::ci::detect_ci_configs(std::path::Path::new(&loc.path())).first()
            {
                return Some(cfg.system);
            }
            None
        }
        explicit => system_for_kind(explicit),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GithubRemote {
    host: String,
    repository: String,
}

/// GitHub CLI supports enterprise instances, but CI operations here require
/// the unambiguous owner/repository path shape. The shared remote parser
/// rejects credentials, URL decorations, encoded delimiters and traversal.
/// Is `hostname` GitHub's apex, or a subdomain of it?
///
/// Used where GitHub must be *recognised* from a remote alone — you cannot infer
/// that `ghe.example.test` is GitHub, so auto-detection accepts only the real
/// thing. See [`impersonates_github`] for the different question a
/// target-builder asks.
fn is_github_host(hostname: &str) -> bool {
    hostname == "github.com" || hostname.ends_with(".github.com")
}

fn is_gitlab_host(hostname: &str) -> bool {
    hostname == "gitlab.com" || hostname.ends_with(".gitlab.com")
}

/// Does `hostname` dress itself up as github.com while being some other host?
///
/// This is deliberately NOT `is_github_host`'s question. Once the operator has
/// said "this is GitHub", an **enterprise** instance has an arbitrary hostname
/// (`ghe.example.test`), so a membership test would reject every self-hosted
/// install. What must still be refused is a host built to read like the real one:
/// `github.com.evil.test` carries `github.com` as its leading labels and belongs
/// to `evil.test`. An unrelated name is fine; a name wearing github.com's is not.
fn impersonates_github(hostname: &str) -> bool {
    // `github.com` as any non-final label run (`www.github.com.evil.test`)
    // wears the name just as much as the leading form does.
    hostname.starts_with("github.com.") || hostname.contains(".github.com.")
}

fn parse_github_remote(raw: &str) -> Option<GithubRemote> {
    let remote = parse_gitlab_remote(raw)?;
    if remote.project.split('/').count() != 2 {
        return None;
    }
    // Checking only the path shape let any authority through, so a `--repo`
    // target could be built for a lookalike and an authenticated mutation sent
    // to it. Enterprise hosts stay allowed; impersonations do not.
    if impersonates_github(remote.host.split(':').next()?) {
        return None;
    }
    Some(GithubRemote {
        host: remote.host,
        repository: remote.project,
    })
}

fn github_targeted_argv(remote: &GithubRemote, args: &[&str]) -> Vec<String> {
    let mut targeted: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
    let host = github_cli_host(&remote.host);
    // `gh api` has no `--repo` flag. Keep auth selection pinned with
    // `--hostname`, while the absolute URL preserves an HTTPS port and the
    // request authority while repository commands use gh's normalized host.
    if args.first() == Some(&"api") {
        if let Some(endpoint) = args.get(1) {
            targeted[1] = github_api_url(remote, endpoint);
        }
        targeted.splice(1..1, ["--hostname".to_string(), host.to_string()]);
        return targeted;
    }
    let delimiter = targeted.iter().position(|arg| arg == "--");
    let at = delimiter.unwrap_or(targeted.len());
    let target = format!("{host}/{}", remote.repository);
    targeted.splice(at..at, ["--repo".to_string(), target]);
    targeted
}

fn github_cli_host(host: &str) -> &str {
    let host = host.strip_prefix("www.").unwrap_or(host);
    host.split_once(':').map_or(host, |(hostname, _)| hostname)
}

fn github_api_url(remote: &GithubRemote, endpoint: &str) -> String {
    let host = remote.host.strip_prefix("www.").unwrap_or(&remote.host);
    let has_port = host.contains(':');
    let hostname = host.split_once(':').map_or(host, |(hostname, _)| hostname);
    if hostname.eq_ignore_ascii_case("github.com") && !has_port {
        format!("https://api.github.com/{endpoint}")
    } else {
        format!("https://{host}/api/v3/{endpoint}")
    }
}

/// Map a git remote URL's host to a CI system (pure, tested).
///
/// Host matching lives in `is_github_host` / `is_gitlab_host` — one rule, two
/// callers, so the lookalike-host bug cannot be fixed in one place and survive in
/// the other.
pub fn system_from_remote_host(url: &str) -> Option<CiSystem> {
    let remote = parse_gitlab_remote(url)?;
    let hostname = remote.host.split(':').next()?;
    if is_github_host(hostname) {
        // GitHub has no nested namespaces: anything but owner/repo is ambiguous.
        (remote.project.split('/').count() == 2).then_some(CiSystem::GithubActions)
    } else if is_gitlab_host(hostname) {
        Some(CiSystem::GitlabCi)
    } else {
        None
    }
}

fn origin_url(loc: &GitLoc) -> Option<String> {
    loc.origin_url()
}

/// The selected CI backend. Object-safe, so routing is a `Box<dyn>` and a
/// new provider is one `impl CiProvider` + one factory arm.
pub type CiClient = Box<dyn CiProvider>;

// === helpers ===============================================================

/// The per-call timeout under an operation deadline: `base` with no deadline,
/// otherwise `base` clipped to the time left. A spent deadline is an error,
/// so the call never spawns.
fn clip_timeout(
    base: Duration,
    deadline: Option<Instant>,
    now: Instant,
) -> Result<Duration, CiError> {
    let Some(deadline) = deadline else {
        return Ok(base);
    };
    let left = deadline.saturating_duration_since(now);
    if left.is_zero() {
        return Err(CiError::Other("CI operation deadline reached".into()));
    }
    Ok(base.min(left))
}

fn run_cli(
    cmd: Command,
    cancel: &AtomicBool,
    deadline: Option<Instant>,
) -> Result<String, CiError> {
    run_cli_within(
        cmd,
        crate::issue::gh_run::Limits {
            timeout: clip_timeout(CI_CLI_TIMEOUT, deadline, Instant::now())?,
            max_stdout: CI_CLI_MAX_STDOUT,
            max_stderr: CI_CLI_MAX_STDERR,
        },
        cancel,
    )
}

/// The authenticated-account probe runs on every context resolution, so it
/// gets a much shorter wall than a data call. A slow, offline or failing probe
/// yields `None` (an unknown account context, which withholds cached rows and
/// fails safe) rather than stalling CI refresh.
const CI_ACCOUNT_PROBE_TIMEOUT: Duration = Duration::from_secs(8);

fn run_account_probe(
    cmd: Command,
    cancel: &AtomicBool,
    deadline: Option<Instant>,
) -> Option<String> {
    let timeout = clip_timeout(CI_ACCOUNT_PROBE_TIMEOUT, deadline, Instant::now()).ok()?;
    run_cli_within(
        cmd,
        crate::issue::gh_run::Limits {
            timeout,
            max_stdout: CI_CLI_MAX_STDOUT,
            max_stderr: CI_CLI_MAX_STDERR,
        },
        cancel,
    )
    .ok()
}

fn run_cli_within(
    cmd: Command,
    limits: crate::issue::gh_run::Limits,
    cancel: &AtomicBool,
) -> Result<String, CiError> {
    require_ci_process_tree_supervision()?;
    use crate::issue::gh_run::run_blocking;
    let secrets = command_secrets(&cmd);
    run_blocking(cmd, limits, cancel).map_err(|error| ci_run_error(error, &secrets))
}

fn require_ci_process_tree_supervision() -> Result<(), CiError> {
    require_ci_process_tree_supervision_for(
        crate::plugin::proc::bounded_group_termination_supported(),
    )
}

fn require_ci_process_tree_supervision_for(supported: bool) -> Result<(), CiError> {
    if supported {
        Ok(())
    } else {
        Err(CiError::Unsupported(
            "CI provider subprocess tree termination is unavailable on this platform".into(),
        ))
    }
}

fn ci_run_error(error: crate::issue::gh_run::RunError, secrets: &[String]) -> CiError {
    use crate::issue::gh_run::RunError;
    let error = match error {
        RunError::NotInstalled => CiError::NotInstalled,
        RunError::Exit { stderr, .. } => classify_stderr(&stderr),
        RunError::Timeout => CiError::Other("CI provider command timed out".into()),
        RunError::Truncated => CiError::TooLarge("provider output byte budget exhausted".into()),
        RunError::Io(message) => CiError::Other(format!("CI provider command failed: {message}")),
        RunError::Cancelled => CiError::Other("CI provider command cancelled".into()),
    };
    redact_ci_error(error, secrets)
}

/// Credential variables a provider CLI reads. Their values are known secrets
/// for the command that carries (or inherits) them.
const CI_TOKEN_ENV_VARS: &[&str] = &[
    "GITLAB_TOKEN",
    "GITLAB_ACCESS_TOKEN",
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
];

/// Every environment variable `glab` takes an API token from (its `token`
/// setting's env equivalents, checked in this order).
const GLAB_TOKEN_ENV_VARS: &[&str] = &["GITLAB_TOKEN", "GITLAB_ACCESS_TOKEN", "OAUTH_TOKEN"];
const GLAB_CI_AUTOLOGIN_ENV_VARS: &[&str] = &[
    "GLAB_ENABLE_CI_AUTOLOGIN",
    "GITLAB_CI",
    "CI_SERVER_FQDN",
    "CI_JOB_TOKEN",
];

/// Shorter values are not replaced verbatim: a short string would mangle
/// ordinary diagnostic text, and a real provider token is never that short.
const MIN_LITERAL_SECRET_LEN: usize = 8;

/// The resolved token values a CI command can expose: every credential
/// variable set on the command (the configured `[ci.gitlab] token` is exported
/// here) plus any inherited from this process and not overridden.
fn command_secrets(cmd: &Command) -> Vec<String> {
    let mut secrets = Vec::new();
    for &name in CI_TOKEN_ENV_VARS {
        let explicit = cmd
            .get_envs()
            .find(|(key, _)| key.to_str() == Some(name))
            .map(|(_, value)| value.map(std::ffi::OsStr::to_os_string));
        let value = match explicit {
            Some(value) => value,
            None => thegn_core::secret_env::var_os(name),
        };
        if let Some(value) = value.and_then(|value| value.into_string().ok())
            && value.len() >= MIN_LITERAL_SECRET_LEN
            && !secrets.contains(&value)
        {
            secrets.push(value);
        }
    }
    secrets
}

/// Remove credentials from CLI-derived text before it is stored in an error:
/// the known token values verbatim, then the common token and header shapes
/// ([`thegn_core::ci_log::redact`]) as defence in depth.
fn scrub_cli_text(text: &str, secrets: &[String]) -> String {
    let mut text = text.to_string();
    for secret in secrets {
        if secret.len() >= MIN_LITERAL_SECRET_LEN {
            text = text.replace(secret.as_str(), thegn_core::ci_log::REDACTION_MARKER);
        }
    }
    thegn_core::ci_log::redact(&text)
}

/// Scrub every text-carrying variant. Classification has already happened on
/// the raw stderr, so redaction never changes which variant is returned.
fn redact_ci_error(error: CiError, secrets: &[String]) -> CiError {
    match error {
        CiError::Other(message) => CiError::Other(scrub_cli_text(&message, secrets)),
        CiError::Unsupported(message) => CiError::Unsupported(scrub_cli_text(&message, secrets)),
        CiError::TooLarge(message) => CiError::TooLarge(scrub_cli_text(&message, secrets)),
        CiError::Malformed(message) => CiError::Malformed(scrub_cli_text(&message, secrets)),
        other => other,
    }
}

/// Read no more than `max` bytes, probing one additional byte only to detect
/// that the producer exceeded the limit.
#[cfg(test)]
fn read_capped<R: Read>(mut reader: R, max: usize) -> Result<Vec<u8>, CiError> {
    let mut output = Vec::with_capacity(max.min(64 * 1024));
    let mut chunk = [0u8; 8192];
    loop {
        let remaining = max.saturating_sub(output.len());
        let requested = chunk.len().min(remaining.saturating_add(1));
        let n = reader
            .read(&mut chunk[..requested])
            .map_err(|error| CiError::Other(error.to_string()))?;
        if n == 0 {
            return Ok(output);
        }
        if n > remaining {
            return Err(CiError::TooLarge(
                "provider output byte budget exhausted".into(),
            ));
        }
        output.extend_from_slice(&chunk[..n]);
    }
}

/// Run a log-producing command while retaining only its newest complete lines.
///
/// `Command::output` is unsuitable for CI logs: it buffers the complete child
/// stdout before the caller can impose a cap. Feed stdout chunks directly into
/// a bounded line collector; the shared process runner drains stderr alongside
/// it. The status and error classification remain identical to [`run_cli`].
fn run_bounded_log(
    cmd: Command,
    cancel: &AtomicBool,
    deadline: Option<Instant>,
) -> Result<CiLog, CiError> {
    run_bounded_log_within(
        cmd,
        crate::issue::gh_run::Limits {
            timeout: clip_timeout(CI_LOG_TIMEOUT, deadline, Instant::now())?,
            // Streaming consumers own stdout retention; the streaming runner
            // does not use this stdout limit, but Limits keeps it explicit.
            max_stdout: PROVIDER_LOG_MAX_BYTES,
            max_stderr: CI_CLI_MAX_STDERR,
        },
        cancel,
    )
}

fn run_bounded_log_within(
    cmd: Command,
    limits: crate::issue::gh_run::Limits,
    cancel: &AtomicBool,
) -> Result<CiLog, CiError> {
    require_ci_process_tree_supervision()?;
    use crate::issue::gh_run::run_blocking_streaming;
    let secrets = command_secrets(&cmd);
    let mut collector = LogCollector::new();
    run_blocking_streaming(cmd, limits, cancel, &mut |bytes: &[u8]| {
        collector.feed(bytes);
    })
    .map_err(|error| ci_run_error(error, &secrets))?;
    let (text, truncated) = collector.finish();
    Ok(CiLog { text, truncated })
}

/// Stateful push collector shared by bounded subprocess streaming and the reader wrapper.
///
/// A provider tail may begin after a PEM BEGIN line. If an END marker arrives
/// before this collector has seen BEGIN, all still-retained preceding lines
/// are conservatively replaced with redaction markers. Lines already evicted
/// by the bounds cannot be recovered and are intentionally outside this
/// single-collector policy.
struct LogCollector {
    line: Vec<u8>,
    lines: VecDeque<String>,
    kept_bytes: usize,
    truncated: bool,
    discard_line: bool,
    discard_line_last_marker: Option<bool>,
    in_pem: bool,
    quoted_secret: Option<char>,
    seen_begin: bool,
    unmatched_end_redacted: bool,
    marker_tail: Vec<u8>,
}

impl LogCollector {
    fn new() -> Self {
        Self {
            line: Vec::new(),
            lines: VecDeque::new(),
            kept_bytes: 0,
            truncated: false,
            discard_line: false,
            discard_line_last_marker: None,
            in_pem: false,
            quoted_secret: None,
            seen_begin: false,
            unmatched_end_redacted: false,
            marker_tail: Vec::with_capacity(b"-----BEGIN ".len()),
        }
    }

    /// Bytes currently held: retained lines, the partial line and the marker tail.
    #[cfg(test)]
    fn held_bytes(&self) -> usize {
        self.lines.iter().map(String::len).sum::<usize>() + self.line.len() + self.marker_tail.len()
    }

    fn redact_retained_lines_once(&mut self) {
        thegn_core::ci_log::redact_retained_on_unmatched_end(
            &mut self.lines,
            &mut self.kept_bytes,
            &mut self.unmatched_end_redacted,
        );
    }

    fn finish_discarded_line(&mut self) {
        if let Some(begin) = self.discard_line_last_marker {
            if begin {
                self.seen_begin = true;
            } else if !self.seen_begin {
                self.redact_retained_lines_once();
            }
            self.in_pem = begin;
        }
        self.discard_line_last_marker = None;
        self.marker_tail.clear();
    }

    fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.marker_tail.push(byte);
            if self.marker_tail.len() > b"-----BEGIN ".len() {
                self.marker_tail.remove(0);
            }
            if self.marker_tail.ends_with(b"-----BEGIN ") {
                self.in_pem = true;
                self.seen_begin = true;
                self.discard_line_last_marker = Some(true);
            } else if self.marker_tail.ends_with(b"-----END ") {
                self.in_pem = false;
                self.discard_line_last_marker = Some(false);
            }
            if self.discard_line {
                if byte == b'\n' {
                    self.discard_line = false;
                    self.finish_discarded_line();
                    self.truncated = true;
                }
                continue;
            }
            if self.line.len() >= PROVIDER_LOG_MAX_BYTES {
                self.line.clear();
                self.discard_line = true;
                self.truncated = true;
                if byte == b'\n' {
                    self.discard_line = false;
                    self.finish_discarded_line();
                }
                continue;
            }
            self.line.push(byte);
            if byte == b'\n' {
                let processed = push_log_line(
                    &mut self.lines,
                    &mut self.kept_bytes,
                    &self.line,
                    &mut self.truncated,
                    &mut self.in_pem,
                    &mut self.quoted_secret,
                    &mut self.seen_begin,
                    &mut self.unmatched_end_redacted,
                );
                self.line.clear();
                if processed {
                    self.discard_line_last_marker = None;
                    self.marker_tail.clear();
                } else {
                    self.finish_discarded_line();
                }
            }
        }
    }

    fn finish(mut self) -> (String, bool) {
        if self.discard_line {
            self.finish_discarded_line();
        }
        if !self.line.is_empty()
            && !self.discard_line
            && !push_log_line(
                &mut self.lines,
                &mut self.kept_bytes,
                &self.line,
                &mut self.truncated,
                &mut self.in_pem,
                &mut self.quoted_secret,
                &mut self.seen_begin,
                &mut self.unmatched_end_redacted,
            )
        {
            self.finish_discarded_line();
        }
        (self.lines.into_iter().collect(), self.truncated)
    }
}

/// Read fixed-size chunks into the push collector and finish it at EOF.
#[cfg(test)]
fn collect_log<R: Read>(mut reader: R) -> Result<(String, bool), CiError> {
    let mut bytes = [0u8; 8192];
    let mut collector = LogCollector::new();
    loop {
        let n = reader
            .read(&mut bytes)
            .map_err(|e| CiError::Other(e.to_string()))?;
        if n == 0 {
            return Ok(collector.finish());
        }
        collector.feed(&bytes[..n]);
    }
}

/// Returns `false` only when the line was dropped as invalid UTF-8; the caller
/// then applies the discarded-line PEM framing policy to its last marker.
#[allow(clippy::too_many_arguments)]
fn push_log_line(
    lines: &mut VecDeque<String>,
    kept_bytes: &mut usize,
    line: &[u8],
    truncated: &mut bool,
    in_pem: &mut bool,
    quoted_secret: &mut Option<char>,
    seen_begin: &mut bool,
    unmatched_end_redacted: &mut bool,
) -> bool {
    let Ok(line) = std::str::from_utf8(line) else {
        *truncated = true;
        return false;
    };
    let (line, marker) = thegn_core::ci_log::redact_stream_line_tracked(line.as_bytes(), in_pem);
    let line = thegn_core::ci_log::redact_stream_line_with_quote_state(
        line.as_bytes(),
        in_pem,
        quoted_secret,
    );
    if marker == Some(true) {
        *seen_begin = true;
    } else if marker == Some(false) && !*seen_begin && !*unmatched_end_redacted {
        thegn_core::ci_log::redact_retained_on_unmatched_end(
            lines,
            kept_bytes,
            unmatched_end_redacted,
        );
    }
    let len = line.len();
    if len > PROVIDER_LOG_MAX_BYTES {
        *truncated = true;
        return true;
    }
    lines.push_back(line);
    *kept_bytes += len;
    while lines.len() > PROVIDER_LOG_MAX_LINES || *kept_bytes > PROVIDER_LOG_MAX_BYTES {
        if let Some(old) = lines.pop_front() {
            *kept_bytes -= old.len();
            *truncated = true;
        }
    }
    true
}

fn nonempty(s: &serde_json::Value, key: &str) -> Option<String> {
    s.get(key)
        .and_then(|v| v.as_str())
        .filter(|value| value.len() <= MAX_PROVIDER_FIELD_BYTES)
        .map(str::to_string)
        .filter(|v| !v.is_empty())
}

/// Bounds applied before serde constructs a provider response tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct JsonLimits {
    pub bytes: usize,
    pub depth: usize,
    pub items: usize,
    pub container_items: usize,
    pub string_len: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsonScanError {
    TooLarge(&'static str),
    Malformed(&'static str),
}

fn skip_json_whitespace(input: &[u8], position: &mut usize) {
    while input
        .get(*position)
        .is_some_and(|byte| matches!(byte, b' ' | b'\n' | b'\r' | b'\t'))
    {
        *position += 1;
    }
}

fn scan_json_string(input: &[u8], position: &mut usize, limit: usize) -> Result<(), JsonScanError> {
    if input.get(*position) != Some(&b'"') {
        return Err(JsonScanError::Malformed("expected JSON string"));
    }
    *position += 1;
    let mut length = 0usize;
    loop {
        let Some(byte) = input.get(*position).copied() else {
            return Err(JsonScanError::Malformed("unterminated JSON string"));
        };
        match byte {
            b'"' => {
                *position += 1;
                return Ok(());
            }
            b'\\' => {
                *position += 1;
                let Some(escape) = input.get(*position).copied() else {
                    return Err(JsonScanError::Malformed("unterminated JSON escape"));
                };
                if escape == b'u' {
                    if *position + 4 >= input.len()
                        || !input[*position + 1..*position + 5]
                            .iter()
                            .all(u8::is_ascii_hexdigit)
                    {
                        return Err(JsonScanError::Malformed("invalid JSON escape"));
                    }
                    length = length.saturating_add(3);
                    *position += 5;
                } else if matches!(
                    escape,
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't'
                ) {
                    length = length.saturating_add(1);
                    *position += 1;
                } else {
                    return Err(JsonScanError::Malformed("invalid JSON escape"));
                }
            }
            byte if byte < 0x20 => {
                return Err(JsonScanError::Malformed(
                    "JSON string contains a control byte",
                ));
            }
            _ => {
                length = length.saturating_add(1);
                *position += 1;
            }
        }
        if length > limit {
            return Err(JsonScanError::TooLarge("JSON string length limit"));
        }
    }
}

fn scan_json_number(input: &[u8], position: &mut usize) -> Result<(), JsonScanError> {
    let start = *position;
    if input.get(*position) == Some(&b'-') {
        *position += 1;
    }
    match input.get(*position).copied() {
        Some(b'0') => *position += 1,
        Some(b'1'..=b'9') => {
            *position += 1;
            while input
                .get(*position)
                .is_some_and(|byte| byte.is_ascii_digit())
            {
                *position += 1;
            }
        }
        _ => return Err(JsonScanError::Malformed("invalid JSON number")),
    }
    if input.get(*position) == Some(&b'.') {
        *position += 1;
        let fraction_start = *position;
        while input
            .get(*position)
            .is_some_and(|byte| byte.is_ascii_digit())
        {
            *position += 1;
        }
        if *position == fraction_start {
            return Err(JsonScanError::Malformed("invalid JSON fraction"));
        }
    }
    if input
        .get(*position)
        .is_some_and(|byte| matches!(byte, b'e' | b'E'))
    {
        *position += 1;
        if input
            .get(*position)
            .is_some_and(|byte| matches!(byte, b'+' | b'-'))
        {
            *position += 1;
        }
        let exponent_start = *position;
        while input
            .get(*position)
            .is_some_and(|byte| byte.is_ascii_digit())
        {
            *position += 1;
        }
        if *position == exponent_start {
            return Err(JsonScanError::Malformed("invalid JSON exponent"));
        }
    }
    if *position == start {
        Err(JsonScanError::Malformed("invalid JSON number"))
    } else {
        Ok(())
    }
}

fn scan_json_value(
    input: &[u8],
    position: &mut usize,
    depth: usize,
    limits: JsonLimits,
    items: &mut usize,
    is_item: bool,
) -> Result<(), JsonScanError> {
    skip_json_whitespace(input, position);
    if is_item {
        *items = items.saturating_add(1);
        if *items > limits.items {
            return Err(JsonScanError::TooLarge("JSON item limit"));
        }
    }
    let Some(byte) = input.get(*position).copied() else {
        return Err(JsonScanError::Malformed("missing JSON value"));
    };
    match byte {
        b'{' => {
            if depth.saturating_add(1) > limits.depth {
                return Err(JsonScanError::TooLarge("JSON depth limit"));
            }
            *position += 1;
            skip_json_whitespace(input, position);
            if input.get(*position) == Some(&b'}') {
                *position += 1;
                return Ok(());
            }
            let mut container_items: usize = 0;
            loop {
                skip_json_whitespace(input, position);
                container_items = container_items.saturating_add(1);
                if container_items > limits.container_items {
                    return Err(JsonScanError::TooLarge("JSON container item limit"));
                }
                scan_json_string(input, position, limits.string_len)?;
                skip_json_whitespace(input, position);
                if input.get(*position) != Some(&b':') {
                    return Err(JsonScanError::Malformed("missing JSON object colon"));
                }
                *position += 1;
                scan_json_value(input, position, depth + 1, limits, items, true)?;
                skip_json_whitespace(input, position);
                match input.get(*position).copied() {
                    Some(b',') => *position += 1,
                    Some(b'}') => {
                        *position += 1;
                        return Ok(());
                    }
                    _ => return Err(JsonScanError::Malformed("malformed JSON object")),
                }
            }
        }
        b'[' => {
            if depth.saturating_add(1) > limits.depth {
                return Err(JsonScanError::TooLarge("JSON depth limit"));
            }
            *position += 1;
            skip_json_whitespace(input, position);
            if input.get(*position) == Some(&b']') {
                *position += 1;
                return Ok(());
            }
            let mut container_items: usize = 0;
            loop {
                container_items = container_items.saturating_add(1);
                if container_items > limits.container_items {
                    return Err(JsonScanError::TooLarge("JSON container item limit"));
                }
                scan_json_value(input, position, depth + 1, limits, items, true)?;
                skip_json_whitespace(input, position);
                match input.get(*position).copied() {
                    Some(b',') => *position += 1,
                    Some(b']') => {
                        *position += 1;
                        return Ok(());
                    }
                    _ => return Err(JsonScanError::Malformed("malformed JSON array")),
                }
            }
        }
        b'"' => scan_json_string(input, position, limits.string_len),
        b't' if input.get(*position..(*position).saturating_add(4)) == Some(b"true") => {
            *position += 4;
            Ok(())
        }
        b'f' if input.get(*position..(*position).saturating_add(5)) == Some(b"false") => {
            *position += 5;
            Ok(())
        }
        b'n' if input.get(*position..(*position).saturating_add(4)) == Some(b"null") => {
            *position += 4;
            Ok(())
        }
        b'-' | b'0'..=b'9' => scan_json_number(input, position),
        _ => Err(JsonScanError::Malformed("invalid JSON value")),
    }
}

/// Scan provider JSON without constructing its serde value tree.
fn bounded_json(input: &str, limits: JsonLimits) -> Result<(), JsonScanError> {
    if input.len() > limits.bytes {
        return Err(JsonScanError::TooLarge("JSON byte limit"));
    }
    // The provider policy is intentionally finite. Keeping the recursive scan
    // below this constant prevents a caller-supplied test limit from turning
    // malformed input into an unbounded call stack.
    let limits = JsonLimits {
        depth: limits.depth.min(PROVIDER_JSON_LIMITS.depth),
        ..limits
    };
    let mut position = 0;
    let mut items = 0;
    scan_json_value(
        input.as_bytes(),
        &mut position,
        0,
        limits,
        &mut items,
        false,
    )?;
    skip_json_whitespace(input.as_bytes(), &mut position);
    if position == input.len() {
        Ok(())
    } else {
        Err(JsonScanError::Malformed("trailing JSON data"))
    }
}

fn decode_provider_json<T: serde::de::DeserializeOwned>(
    json: &str,
    what: &str,
) -> Result<T, CiError> {
    bounded_json(json, PROVIDER_JSON_LIMITS).map_err(|error| match error {
        JsonScanError::TooLarge(reason) => {
            CiError::TooLarge(format!("invalid {what} response: {reason}"))
        }
        JsonScanError::Malformed(reason) => {
            CiError::Malformed(format!("invalid {what} response: {reason}"))
        }
    })?;
    // serde errors can quote the offending string value from provider stdout;
    // callers hold no token values, so apply the shape-based scrub.
    serde_json::from_str(json).map_err(|error| {
        CiError::Malformed(scrub_cli_text(
            &format!("invalid {what} response: {error}"),
            &[],
        ))
    })
}

fn cap_provider_rows(mut runs: Vec<CiRun>, limit: usize) -> (Vec<CiRun>, usize) {
    let keep = limit.max(1);
    let discarded = runs.len().saturating_sub(keep);
    runs.truncate(keep);
    (runs, discarded)
}

/// Parse provider JSON identifiers as unsigned JSON integers. Provider IDs do
/// not pass through a string grammar: serde's number representation rejects
/// fractions, exponents, negatives and values outside u64.
fn json_id(v: &serde_json::Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(serde_json::Value::as_u64)
        .filter(|id| *id > 0)
        .map(|id| id.to_string())
}

/// Canonical textual IDs supplied by CLI/API callers. Keep this pure so every
/// ingress and provider boundary applies the same contract.
pub fn validate_ci_id(value: &str) -> Result<&str, CiError> {
    let valid = !value.is_empty()
        && value.len() <= 20
        && value.as_bytes()[0] != b'0'
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && value.parse::<u64>().is_ok_and(|id| id > 0);
    if valid {
        Ok(value)
    } else {
        Err(CiError::Other(format!("invalid CI identifier {value:?}")))
    }
}

/// Workflow names and repository-relative workflow paths accepted by `gh`.
/// Spaces are valid in names; path selectors additionally allow `/`. Leading
/// option syntax, controls, URL syntax and dot segments are never selectors.
pub fn validate_workflow_selector(value: &str) -> Result<&str, CiError> {
    let valid = !value.is_empty()
        && value.len() <= 256
        && value.trim() == value
        && !value.starts_with('-')
        && value
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
        && !value.chars().any(char::is_control)
        && !value.contains('\\');
    if valid {
        Ok(value)
    } else {
        Err(CiError::Other(format!(
            "invalid workflow selector {value:?}"
        )))
    }
}

/// Refuse a trigger carrying more than [`MAX_TRIGGER_INPUTS`] inputs. The
/// message names the count and the limit only, never a key or value.
fn check_trigger_input_count(count: usize) -> Result<(), CiError> {
    if count > MAX_TRIGGER_INPUTS {
        return Err(CiError::Other(format!(
            "too many workflow inputs: {count} exceeds the limit of {MAX_TRIGGER_INPUTS}"
        )));
    }
    Ok(())
}

/// Validate the inputs passed to a manually triggered workflow.
/// Error messages identify keys only and never include input values.
pub fn validate_trigger_inputs(inputs: &[(String, String)]) -> Result<(), CiError> {
    check_trigger_input_count(inputs.len())?;
    let mut seen = std::collections::HashSet::with_capacity(inputs.len());
    for (key, value) in inputs {
        let mut chars = key.chars();
        let valid_key = chars
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
            && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-');
        let reason = if key.is_empty() {
            Some("key is empty")
        } else if key.len() > 256 {
            Some("key exceeds 256 bytes")
        } else if !valid_key {
            Some("key has invalid syntax")
        } else if !seen.insert(key.as_str()) {
            Some("duplicate key")
        } else if value.len() > MAX_PROVIDER_FIELD_BYTES {
            Some("value exceeds provider field limit")
        } else if value.chars().any(char::is_control) {
            Some("value contains a control character")
        } else {
            None
        };
        if let Some(reason) = reason {
            return Err(CiError::Other(format!(
                "invalid workflow input {key:?}: {reason}"
            )));
        }
    }
    Ok(())
}

/// Parse `KEY=VALUE` workflow inputs, rejecting malformed entries instead of
/// silently dropping them. Values may contain further `=` characters.
pub fn parse_trigger_inputs(raw: &[String]) -> Result<Vec<(String, String)>, CiError> {
    check_trigger_input_count(raw.len())?;
    let mut inputs = Vec::with_capacity(raw.len());
    for entry in raw {
        let Some((key, value)) = entry.split_once('=') else {
            let excerpt: String = entry.chars().take(64).collect();
            return Err(CiError::Other(format!(
                "invalid workflow input {excerpt:?}: expected KEY=VALUE"
            )));
        };
        inputs.push((key.to_string(), value.to_string()));
    }
    validate_trigger_inputs(&inputs)?;
    Ok(inputs)
}

/// Validate a Git branch ref using the forbidden forms from git-check-ref-format.
/// Query-reserved characters such as `&`, `=`, `%` and `#` remain valid data.
pub fn validate_branch_ref(value: &str) -> Result<&str, CiError> {
    let bytes = value.as_bytes();
    let bad = value.is_empty()
        || value == "@"
        || value.starts_with('-')
        || value.starts_with('/')
        || value.ends_with('/')
        || value.contains("..")
        || value.contains("//")
        || value.contains("@{")
        || value
            .split('/')
            .any(|part| part.starts_with('.') || part.ends_with('.') || part.ends_with(".lock"))
        || bytes
            .iter()
            .any(|b| *b <= 0x20 || *b == 0x7f || b"~^:?*[\\".contains(b));
    if bad {
        Err(CiError::Other(format!("invalid branch ref {value:?}")))
    } else {
        Ok(value)
    }
}

fn github_workflow_argv(
    workflow: &str,
    inputs: &[(String, String)],
) -> Result<Vec<String>, CiError> {
    validate_workflow_selector(workflow)?;
    let mut args = vec!["workflow".into(), "run".into()];
    for (key, value) in inputs {
        args.push("-f".into());
        args.push(format!("{key}={value}"));
    }
    args.extend(["--".into(), workflow.into()]);
    Ok(args)
}

fn github_run_detail_argv(run_id: &str) -> Result<Vec<String>, CiError> {
    validate_ci_id(run_id)?;
    Ok(vec![
        "run".into(),
        "view".into(),
        "--json".into(),
        GH_DETAIL_FIELDS.into(),
        "--".into(),
        run_id.into(),
    ])
}

fn github_rerun_argv(run_id: &str, scope: RerunScope) -> Result<Vec<String>, CiError> {
    validate_ci_id(run_id)?;
    if scope == RerunScope::FailedOrCanceled {
        return Err(CiError::Unsupported(
            "GitHub has no failed-or-canceled rerun; use --failed or a full rerun".into(),
        ));
    }
    let mut args = vec!["run".into(), "rerun".into()];
    if scope == RerunScope::Failed {
        args.push("--failed".into());
    }
    args.extend(["--".into(), run_id.into()]);
    Ok(args)
}

fn github_cancel_argv(run_id: &str) -> Result<Vec<String>, CiError> {
    validate_ci_id(run_id)?;
    Ok(vec![
        "run".into(),
        "cancel".into(),
        "--".into(),
        run_id.into(),
    ])
}

fn gitlab_pipelines_endpoint(
    project_segment: &str,
    branch: Option<&str>,
    limit: usize,
) -> Result<String, CiError> {
    let mut endpoint = format!(
        "projects/{project_segment}/pipelines?per_page={}",
        limit.max(1)
    );
    if let Some(branch) = branch {
        validate_branch_ref(branch)?;
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("ref", branch)
            .finish();
        endpoint.push('&');
        endpoint.push_str(&query);
    }
    Ok(endpoint)
}

fn gitlab_run_endpoint(project: &str, run_id: &str, action: &str) -> Result<String, CiError> {
    validate_ci_id(run_id)?;
    if !matches!(action, "" | "jobs" | "retry" | "cancel") {
        return Err(CiError::Other(format!(
            "invalid GitLab pipeline operation {action:?}"
        )));
    }
    let suffix = if action.is_empty() {
        String::new()
    } else {
        format!("/{action}")
    };
    Ok(format!("projects/{project}/pipelines/{run_id}{suffix}"))
}

fn gitlab_job_trace_endpoint(project: &str, job_id: &str) -> Result<String, CiError> {
    validate_ci_id(job_id)?;
    Ok(format!("projects/{project}/jobs/{job_id}/trace"))
}

fn parse_provider_row<T>(
    rows: &[serde_json::Value],
    mut parse: impl FnMut(&serde_json::Value) -> Option<T>,
) -> (Vec<T>, usize) {
    let mut valid = Vec::with_capacity(rows.len());
    let mut discarded = 0;
    for row in rows {
        if let Some(value) = parse(row) {
            valid.push(value);
        } else {
            discarded += 1;
        }
    }
    (valid, discarded)
}

// === GitHub Actions (gh CLI) ==============================================

const GH_RUN_FIELDS: &str = "databaseId,name,displayTitle,headBranch,headSha,event,\
                             status,conclusion,number,createdAt,updatedAt,url,workflowName";
const GH_DETAIL_FIELDS: &str = "databaseId,name,displayTitle,headBranch,headSha,event,\
                                status,conclusion,number,createdAt,updatedAt,url,workflowName,jobs,attempt";

/// GitHub Actions via the `gh` CLI — reuses the user's existing `gh` auth
/// (keyring, enterprise hosts) instead of threading a token.
pub struct GithubCi {
    // provider_for binds the same origin snapshot used to select GitHub. The
    // unbound form is retained for the public system factory and resolves once
    // when the operation starts.
    remote: Option<GithubRemote>,
    cancel: Arc<AtomicBool>,
    /// Operation deadline every provider call's timeout is clipped to.
    deadline: Option<Instant>,
}

impl GithubCi {
    fn remote(&self, loc: &GitLoc) -> Result<GithubRemote, CiError> {
        if let Some(remote) = &self.remote {
            return Ok(remote.clone());
        }
        let raw = origin_url(loc).ok_or(CiError::NotConfigured)?;
        parse_github_remote(&raw)
            .ok_or_else(|| CiError::Other("unsupported or ambiguous GitHub remote".into()))
    }

    fn command(&self, loc: &GitLoc, args: &[&str]) -> Result<Command, CiError> {
        let remote = self.remote(loc)?;
        let argv = github_targeted_argv(&remote, args);
        let argv: Vec<_> = argv.iter().map(String::as_str).collect();
        let mut command = loc.gh_command(&argv);
        // Repository commands use `--repo HOST/OWNER/REPO`; API calls use
        // `--hostname` plus an absolute URL. Pin the environment equivalents
        // too so inherited GH_REPO/GH_HOST cannot retarget local commands.
        command.env(
            "GH_REPO",
            format!("{}/{}", github_cli_host(&remote.host), remote.repository),
        );
        command.env("GH_HOST", github_cli_host(&remote.host));
        Ok(command)
    }
}

impl thegn_core::seam::Probe for GithubCi {
    fn probe(&self) -> thegn_core::seam::ProbeReport {
        thegn_core::seam::ProbeReport::new(
            "ci",
            "github",
            crate::seam::registry::binary_availability("gh"),
        )
        .with_caps(&self.caps())
        .note("GitHub Actions via `gh` (reuses `gh auth`)")
    }
}

fn ci_backoff_gate(
    remote_loc: bool,
    host: &str,
    held: Option<crate::forge::ForgeError>,
) -> Option<CiError> {
    if remote_loc || !host.eq_ignore_ascii_case("github.com") {
        return None;
    }
    match held {
        Some(crate::forge::ForgeError::RateLimited) => Some(CiError::RateLimited),
        Some(crate::forge::ForgeError::Other(message)) => Some(CiError::Other(message)),
        _ => None,
    }
}

/// How long a resolved GitHub account is reused before `gh api user` runs again.
const GITHUB_ACCOUNT_TTL: Duration = Duration::from_secs(600);
/// How long a failed lookup is reused, so a failing or rate-limited `gh` is
/// not retried by every cache reader.
const GITHUB_ACCOUNT_MISS_TTL: Duration = Duration::from_secs(60);

/// A fingerprint of what decides `gh`'s login: its config dir, the
/// `hosts.yml` that `gh auth login`/`switch` rewrite, and the token variables
/// that override it. A change re-runs the account lookup at once, so cache
/// rows from one account are never shown under another.
fn gh_credential_fingerprint() -> String {
    let dir = std::env::var_os("GH_CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| thegn_core::util::xdg_config_home().join("gh"));
    let mut hash = Sha256::new();
    hash.update(dir.as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(std::fs::read(dir.join("hosts.yml")).unwrap_or_default());
    for var in [
        "GH_TOKEN",
        "GITHUB_TOKEN",
        "GH_ENTERPRISE_TOKEN",
        "GITHUB_ENTERPRISE_TOKEN",
    ] {
        hash.update([0]);
        if let Some(value) = thegn_core::secret_env::var_os(var) {
            hash.update(value.as_encoded_bytes());
        }
    }
    hash.finalize()[..8]
        .iter()
        .fold(String::new(), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

type AccountCache = std::collections::HashMap<String, (Instant, Option<String>)>;

static GITHUB_ACCOUNTS: std::sync::LazyLock<std::sync::Mutex<AccountCache>> =
    std::sync::LazyLock::new(Default::default);

/// The authenticated GitHub account for `host`, memoised per process. Cache
/// readers resolve it for every worktree on every refresh; without the memo
/// each one spawned `gh api user`, which used up the account's whole API
/// quota with many worktrees open. While the forge backoff is active the last
/// known value is served without probing. A lookup cut short by cancellation
/// is not remembered.
fn cached_github_account(
    host: &str,
    now: Instant,
    backed_off: impl FnOnce() -> bool,
    cancelled: impl FnOnce() -> bool,
    probe: impl FnOnce() -> Option<String>,
) -> Option<String> {
    let previous = GITHUB_ACCOUNTS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(host)
        .cloned();
    if let Some((at, account)) = &previous {
        let ttl = if account.is_some() {
            GITHUB_ACCOUNT_TTL
        } else {
            GITHUB_ACCOUNT_MISS_TTL
        };
        if now.saturating_duration_since(*at) < ttl {
            return account.clone();
        }
    }
    if backed_off() {
        return previous.and_then(|(_, account)| account);
    }
    let account = probe();
    if account.is_some() || !cancelled() {
        GITHUB_ACCOUNTS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(host.to_owned(), (now, account.clone()));
    }
    account
}

impl CiProvider for GithubCi {
    fn system(&self) -> CiSystem {
        CiSystem::GithubActions
    }
    fn authenticated_account(&self, loc: &GitLoc) -> Option<String> {
        let probe = || {
            let output = run_account_probe(
                self.command(loc, &["api", "user", "--jq", ".id"]).ok()?,
                &self.cancel,
                self.deadline,
            )?;
            let account = output.trim();
            (!account.is_empty() && account.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| account.to_owned())
        };
        // A remote worktree runs `gh` on its own host, under its own login.
        if loc.is_remote() {
            return probe();
        }
        let host = self.remote(loc).ok()?.host.to_ascii_lowercase();
        let key = format!("{host}#{}", gh_credential_fingerprint());
        let backed_off = || crate::forge::native::poll_backoff_error().is_some();
        let cancelled = || self.cancel.load(std::sync::atomic::Ordering::Relaxed);
        cached_github_account(&key, Instant::now(), backed_off, cancelled, probe)
    }

    fn runs(&self, loc: &GitLoc, branch: Option<&str>, limit: usize) -> Result<CiRunList, CiError> {
        if !loc.is_remote()
            && let Some(held) = crate::forge::native::poll_backoff_error()
        {
            let remote = self.remote(loc)?;
            if let Some(error) = ci_backoff_gate(false, &remote.host, Some(held)) {
                return Err(error);
            }
        }
        let limit_s = limit.max(1).to_string();
        let mut args = vec!["run", "list", "--limit", &limit_s, "--json", GH_RUN_FIELDS];
        if let Some(b) = branch {
            validate_branch_ref(b)?;
            args.push("--branch");
            args.push(b);
        }
        let json = run_cli(self.command(loc, &args)?, &self.cancel, self.deadline)?;
        let (runs, discarded_rows) = parse_gh_runs_with_discarded(&json)?;
        let (runs, overflow) = cap_provider_rows(runs, limit);
        let discarded_rows = discarded_rows.saturating_add(overflow);
        if discarded_rows > 0 {
            tracing::warn!(target: "thegn::ci", discarded_rows, "discarded malformed or excess GitHub run rows");
        }
        Ok(CiRunList {
            runs,
            discarded_rows,
        })
    }

    fn run_detail(&self, loc: &GitLoc, run_id: &str) -> Result<CiRunDetail, CiError> {
        let args = github_run_detail_argv(run_id)?;
        let argv: Vec<_> = args.iter().map(String::as_str).collect();
        let json = run_cli(self.command(loc, &argv)?, &self.cancel, self.deadline)?;
        let value: serde_json::Value = decode_provider_json(&json, "provider run")?;
        let (run, discarded_jobs) = gh_run_and_jobs_from_value(&value).ok_or_else(|| {
            CiError::Malformed(
                "malformed GitHub run response: missing or invalid run identifier".into(),
            )
        })?;
        if value
            .get("jobs")
            .and_then(serde_json::Value::as_array)
            .is_none()
        {
            return Err(CiError::Other(format!(
                "malformed GitHub job rows in run {}",
                run.id
            )));
        }
        if discarded_jobs > 0 {
            return Err(CiError::Other(format!(
                "malformed GitHub job/step rows in run {} ({discarded_jobs} row(s))",
                run.id
            )));
        }
        validate_ci_id(&run.id)?;
        if run.id != run_id {
            return Err(CiError::Other(format!(
                "provider returned run id {:?} for requested {run_id:?}",
                run.id
            )));
        }
        Ok(CiRunDetail {
            run,
            discarded_jobs,
            incomplete: None,
        })
    }

    fn logs(&self, loc: &GitLoc, _run_id: &str, job_id: &str) -> Result<CiLog, CiError> {
        // `gh run view --job <id> --log` (job ids are globally addressable).
        validate_ci_id(_run_id)?;
        validate_ci_id(job_id)?;
        run_bounded_log(
            self.command(loc, &["run", "view", "--job", job_id, "--log"])?,
            &self.cancel,
            self.deadline,
        )
    }

    fn workflows(&self, loc: &GitLoc) -> Result<Vec<CiWorkflow>, CiError> {
        let json = run_cli(
            self.command(loc, &["workflow", "list", "--json", "id,name,path,state"])?,
            &self.cancel,
            self.deadline,
        )?;
        parse_gh_workflows(&json)
    }

    fn trigger(
        &self,
        loc: &GitLoc,
        workflow: &str,
        inputs: &[(String, String)],
    ) -> Result<(), CiError> {
        validate_trigger_inputs(inputs)?;
        let args = github_workflow_argv(workflow, inputs)?;
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        run_cli(self.command(loc, &argv)?, &self.cancel, self.deadline).map(|_| ())
    }

    fn rerun(&self, loc: &GitLoc, run_id: &str, scope: RerunScope) -> Result<(), CiError> {
        let args = github_rerun_argv(run_id, scope)?;
        if !self.caps().supports(scope) {
            return Err(CiError::Unsupported(
                "GitHub does not support this rerun scope".into(),
            ));
        }
        let argv: Vec<_> = args.iter().map(String::as_str).collect();
        run_cli(self.command(loc, &argv)?, &self.cancel, self.deadline).map(|_| ())
    }

    fn cancel(&self, loc: &GitLoc, run_id: &str) -> Result<(), CiError> {
        let args = github_cancel_argv(run_id)?;
        let argv: Vec<_> = args.iter().map(String::as_str).collect();
        run_cli(self.command(loc, &argv)?, &self.cancel, self.deadline).map(|_| ())
    }

    fn caps(&self) -> CiCaps {
        CiCaps {
            logs: true,
            steps: true,
            trigger: true,
            rerun: true,
            rerun_all: true,
            rerun_failed: true,
            rerun_failed_or_canceled: false,
            cancel: true,
        }
    }
}

/// Parse `gh run list --json …` (an array) into runs.
pub fn parse_gh_runs(json: &str) -> Result<Vec<CiRun>, CiError> {
    parse_gh_runs_with_discarded(json).map(|parsed| parsed.0)
}

pub fn parse_gh_runs_with_discarded(json: &str) -> Result<(Vec<CiRun>, usize), CiError> {
    let rows = decode_provider_json::<Vec<serde_json::Value>>(json, "GitHub runs")?;
    Ok(parse_provider_row(&rows, gh_run_from_value))
}

/// Parse `gh run view <id> --json …` (a single object, with `jobs`).
pub fn parse_gh_run_detail(json: &str) -> Result<Option<CiRun>, CiError> {
    let v: serde_json::Value = decode_provider_json(json, "GitHub run")?;
    if !v.is_object() {
        return Ok(None);
    }
    let Some((run, discarded_jobs)) = gh_run_and_jobs_from_value(&v) else {
        return Ok(None);
    };
    if v.get("jobs")
        .and_then(serde_json::Value::as_array)
        .is_none()
        || discarded_jobs > 0
    {
        return Ok(None);
    }
    Ok(Some(run))
}

fn gh_run_from_value(v: &serde_json::Value) -> Option<CiRun> {
    gh_run_and_jobs_from_value(v).map(|(run, _)| run)
}

fn gh_run_and_jobs_from_value(v: &serde_json::Value) -> Option<(CiRun, usize)> {
    let id = json_id(v, "databaseId")?;
    let status = nonempty(v, "status")?;
    let conclusion = nonempty(v, "conclusion");
    warn_unknown_github_state("run", &status, conclusion.as_deref());
    let completed = status.eq_ignore_ascii_case("completed");
    let mut run = CiRun {
        id,
        name: nonempty(v, "workflowName").or_else(|| nonempty(v, "name"))?,
        title: nonempty(v, "displayTitle").unwrap_or_default(),
        event: nonempty(v, "event").unwrap_or_default(),
        branch: nonempty(v, "headBranch").unwrap_or_default(),
        sha: nonempty(v, "headSha").unwrap_or_default(),
        state: CiState::from_github(&status, conclusion.as_deref()),
        status_raw: status,
        conclusion_raw: conclusion,
        url: nonempty(v, "url").unwrap_or_default(),
        run_number: v.get("number").and_then(serde_json::Value::as_u64),
        attempt: v
            .get("attempt")
            .and_then(serde_json::Value::as_u64)
            .filter(|n| *n > 0),
        started_at: nonempty(v, "createdAt"),
        finished_at: completed.then(|| nonempty(v, "updatedAt")).flatten(),
        jobs: Vec::new(),
    };
    let (jobs, discarded_jobs) = gh_jobs_with_discarded(v.get("jobs"));
    run.jobs = jobs;
    Some((run, discarded_jobs))
}

fn gh_jobs_with_discarded(value: Option<&serde_json::Value>) -> (Vec<CiJob>, usize) {
    value
        .and_then(serde_json::Value::as_array)
        .map(|rows| parse_provider_row(rows, gh_job_from_value))
        .unwrap_or_default()
}

fn gh_job_from_value(v: &serde_json::Value) -> Option<CiJob> {
    let id = json_id(v, "databaseId")?;
    let status = nonempty(v, "status")?;
    let conclusion = nonempty(v, "conclusion");
    warn_unknown_github_state("job", &status, conclusion.as_deref());
    Some(CiJob {
        id,
        name: nonempty(v, "name").unwrap_or_default(),
        state: CiState::from_github(&status, conclusion.as_deref()),
        url: nonempty(v, "url"),
        started_at: nonempty(v, "startedAt"),
        finished_at: nonempty(v, "completedAt"),
        steps: v
            .get("steps")?
            .as_array()?
            .iter()
            .map(gh_step_from_value)
            .collect::<Option<Vec<_>>>()?,
    })
}

fn gh_step_from_value(v: &serde_json::Value) -> Option<CiStep> {
    let status = nonempty(v, "status")?;
    let conclusion = nonempty(v, "conclusion");
    warn_unknown_github_state("step", &status, conclusion.as_deref());
    Some(CiStep {
        name: nonempty(v, "name")?,
        number: v.get("number").and_then(serde_json::Value::as_u64),
        state: CiState::from_github(&status, conclusion.as_deref()),
        started_at: nonempty(v, "startedAt"),
        finished_at: nonempty(v, "completedAt"),
    })
}

fn warn_unknown_github_state(kind: &str, status: &str, conclusion: Option<&str>) {
    let known_status = match kind {
        "step" => matches!(
            status.to_ascii_lowercase().as_str(),
            "queued" | "in_progress" | "completed"
        ),
        _ => matches!(
            status.to_ascii_lowercase().as_str(),
            "queued" | "waiting" | "requested" | "pending" | "in_progress" | "completed"
        ),
    };
    let known_conclusion = conclusion.is_none_or(|value| {
        matches!(
            value.to_ascii_lowercase().as_str(),
            "success"
                | "failure"
                | "timed_out"
                | "cancelled"
                | "canceled"
                | "skipped"
                | "neutral"
                | "action_required"
                | "stale"
                | "startup_failure"
        )
    });
    if !known_status || !known_conclusion {
        tracing::warn!(target: "thegn::ci", unknown_states = 1, kind, status, ?conclusion, "unknown GitHub CI state; using fallback mapping");
    }
}

/// Parse `gh workflow list --json id,name,path,state`.
pub fn parse_gh_workflows(json: &str) -> Result<Vec<CiWorkflow>, CiError> {
    let arr = decode_provider_json::<Vec<serde_json::Value>>(json, "GitHub workflows")?;
    arr.iter()
        .map(|v| {
            Some(CiWorkflow {
                id: json_id(v, "id")?,
                name: nonempty(v, "name")?,
                path: nonempty(v, "path")?,
                // `gh workflow list` exposes neither the trigger set nor the
                // input schema. Active state alone does not prove
                // `workflow_dispatch`, so discovery must leave it unverified.
                dispatchable: false,
                inputs: Vec::new(),
            })
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| CiError::Malformed("invalid GitHub workflow row".into()))
}

// === GitLab CI (glab + GitLab API) ========================================

/// Credential selection for GitLab CLI execution.
#[derive(Clone, Default, PartialEq, Eq)]
enum GitlabCredential {
    #[default]
    CliManaged,
    Configured {
        token: String,
        explicit: bool,
    },
    Unavailable,
}

impl std::fmt::Debug for GitlabCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CliManaged => f.write_str("CliManaged"),
            Self::Configured { .. } => f.write_str("Configured(<redacted>)"),
            Self::Unavailable => f.write_str("Unavailable"),
        }
    }
}

impl GitlabCredential {
    /// Cache-only fingerprint of the selected credential generation. The
    /// token itself never enters cache metadata or diagnostics.
    fn cache_generation(&self) -> String {
        match self {
            // The account, when a context is emitted, is already represented
            // by its separately probed principal component.
            Self::CliManaged => "cli-managed".into(),
            Self::Configured { token, explicit } => {
                let mut digest = Sha256::new();
                digest.update(b"thegn-ci-gitlab-credential-generation-v1\0");
                digest.update([u8::from(*explicit)]);
                digest.update(token.as_bytes());
                let mut encoded = String::with_capacity(64);
                for byte in digest.finalize() {
                    use std::fmt::Write as _;
                    let _ = write!(encoded, "{byte:02x}");
                }
                format!(
                    "{}:{encoded}",
                    if *explicit {
                        "configured"
                    } else {
                        "legacy-env"
                    }
                )
            }
            Self::Unavailable => "unavailable".into(),
        }
    }

    fn mode_note(&self) -> &'static str {
        match self {
            Self::CliManaged => {
                "credential: CLI-managed (`glab auth login`); [ci.gitlab] token unset or the default env:GITLAB_TOKEN is not set; account identity is bound by the per-operation probe when available; remote/provider auth state is not verified by the local doctor"
            }
            Self::Configured {
                explicit: false, ..
            } => {
                "credential: env:GITLAB_TOKEN (shipped default) for local worktrees; remote/provider auth state is not verified"
            }
            Self::Configured { explicit: true, .. } => {
                "credential: configured [ci.gitlab] token (resolved); refused for remote/provider worktrees"
            }
            Self::Unavailable => {
                "credential: configured [ci.gitlab] token reference could not be resolved; every GitLab CI call is refused"
            }
        }
    }

    fn from_resolution(raw: &str, resolution: crate::secret::SecretResolution) -> Self {
        match resolution {
            crate::secret::SecretResolution::Absent => Self::CliManaged,
            crate::secret::SecretResolution::Resolved(token) => Self::Configured {
                token,
                explicit: raw != thegn_core::config::GitLabCiConfig::default().token,
            },
            crate::secret::SecretResolution::Failed
                if raw == thegn_core::config::GitLabCiConfig::default().token =>
            {
                // Compatibility: the shipped env:GITLAB_TOKEN default has
                // historically allowed glab's own login when the env is absent.
                Self::CliManaged
            }
            crate::secret::SecretResolution::Failed => Self::Unavailable,
        }
    }
}

/// GitLab CI via `glab api`. The shipped `env:GITLAB_TOKEN` default remains
/// explicitly CLI-managed when unavailable for compatibility with `glab auth
/// login`; an absent field is also CLI-managed. Any other configured reference
/// that fails resolution is unavailable and fails closed. Explicitly configured
/// resolved tokens are supplied through `GITLAB_TOKEN` only for local commands;
/// the shipped ambient default remains CLI-managed for remote commands. GitLab
/// has no per-job "steps", so [`CiJob::steps`] stays empty.
#[derive(Default)]
pub struct GitlabCi {
    credential: GitlabCredential,
    host: Option<String>,
    cancel: Arc<AtomicBool>,
    binding: GitlabBinding,
    /// Operation deadline every provider call's timeout is clipped to.
    deadline: Option<Instant>,
}

#[derive(Default)]
enum GitlabBinding {
    #[default]
    Unbound,
    Bound(GitlabRemote),
    NoOrigin,
    Invalid,
}

impl thegn_core::seam::Probe for GitlabCi {
    fn probe(&self) -> thegn_core::seam::ProbeReport {
        let availability = if matches!(&self.credential, GitlabCredential::Unavailable) {
            thegn_core::seam::Availability::Unavailable(
                "configured [ci.gitlab] token reference could not be resolved; fix it, or set token = \"\" to use glab's own login".into(),
            )
        } else {
            crate::seam::registry::binary_availability("glab")
        };
        thegn_core::seam::ProbeReport::new("ci", "gitlab", availability)
            .with_caps(&self.caps())
            .note("GitLab CI via `glab api`")
            .note(self.credential.mode_note())
    }
}

impl GitlabCi {
    fn from_config(cfg: &CiConfig, cancel: Arc<AtomicBool>) -> Self {
        Self {
            credential: GitlabCredential::from_resolution(
                &cfg.gitlab.token,
                crate::secret::resolve_outcome(&cfg.gitlab.token, BareAs::Literal, "ci:gitlab"),
            ),
            host: (!cfg.gitlab.host.trim().is_empty()).then(|| cfg.gitlab.host.trim().to_string()),
            cancel,
            binding: GitlabBinding::Unbound,
            deadline: None,
        }
    }

    /// Construct a `glab` command with credentials in the child environment,
    /// never in argv. Remote authority reaches glab only through argv; the
    /// token never does. Keeping this at one chokepoint prevents a new
    /// operation from accidentally falling back to an unaudited/config-ignored
    /// path.
    fn command(
        &self,
        loc: &GitLoc,
        remote: &GitlabRemote,
        args: &[&str],
    ) -> Result<Command, CiError> {
        if matches!(&self.credential, GitlabCredential::Unavailable) {
            return Err(CiError::Other(
                "configured [ci.gitlab] token reference could not be resolved".into(),
            ));
        }
        if matches!(
            &self.credential,
            GitlabCredential::Configured { explicit: true, .. }
        ) && loc.is_remote()
        {
            return Err(CiError::Other(
                "configured GitLab token cannot be forwarded to a remote/provider worktree".into(),
            ));
        }
        if loc.is_remote() && args.first() != Some(&"api") {
            return Err(CiError::Other(
                "glab on a remote/provider worktree supports only `api` calls with a pinned host"
                    .into(),
            ));
        }
        let mut cmd = if loc.is_remote() {
            let hostname = format!("--hostname={}", remote.host);
            let mut remote_args = vec!["api", hostname.as_str()];
            remote_args.extend_from_slice(&args[1..]);
            loc.cli_command("glab", &remote_args)
        } else {
            loc.cli_command("glab", args)
        };
        // CLI-managed auth means glab's own login. An inherited token must not
        // silently select an unrelated account. glab reads a token from any
        // of these, in this order, so clearing only the first is not enough.
        for name in GLAB_TOKEN_ENV_VARS {
            cmd.env_remove(name);
        }
        if !loc.is_remote() {
            for name in GLAB_CI_AUTOLOGIN_ENV_VARS {
                cmd.env_remove(name);
            }
        }
        if let GitlabCredential::Configured { token, explicit } = &self.credential
            && (!loc.is_remote() || *explicit)
        {
            cmd.env("GITLAB_TOKEN", token);
        }
        cmd.env("GITLAB_HOST", &remote.host);
        Ok(cmd)
    }

    /// Resolve origin once for an operation. The resulting host and project
    /// are reused for both the credential-bearing command and its endpoint.
    fn remote(&self, loc: &GitLoc) -> Result<GitlabRemote, CiError> {
        let remote = match &self.binding {
            GitlabBinding::Unbound => snapshot_gitlab_remote(|| origin_url(loc))?,
            GitlabBinding::Bound(remote) => remote.clone(),
            GitlabBinding::NoOrigin => return Err(CiError::NotConfigured),
            GitlabBinding::Invalid => {
                return Err(CiError::Other(
                    "invalid GitLab remote authority or project path".into(),
                ));
            }
        };
        if let Some(configured_host) = &self.host
            && normalize_gitlab_host(configured_host).as_deref() != Some(remote.host.as_str())
        {
            return Err(CiError::Other(
                "GitLab remote host does not match configured host".into(),
            ));
        }
        if !loc.is_remote()
            && self.host.is_none()
            && matches!(&self.credential, GitlabCredential::Configured { .. })
            && remote.host != "gitlab.com"
        {
            return Err(CiError::Other(
                "configured GitLab token authority does not match the remote host".into(),
            ));
        }
        Ok(remote)
    }

    fn project_seg(remote: &GitlabRemote) -> String {
        encode_project_segment(&remote.project)
    }
}

impl CiProvider for GitlabCi {
    fn system(&self) -> CiSystem {
        CiSystem::GitlabCi
    }
    fn credential_generation(&self) -> Option<String> {
        Some(self.credential.cache_generation())
    }
    fn authenticated_account(&self, loc: &GitLoc) -> Option<String> {
        let remote = self.remote(loc).ok()?;
        let output = run_account_probe(
            self.command(loc, &remote, &["api", "user"]).ok()?,
            &self.cancel,
            self.deadline,
        )?;
        let user: serde_json::Value =
            decode_provider_json(&output, "GitLab authenticated user").ok()?;
        user.get("id")?.as_u64().map(|id| id.to_string())
    }

    fn runs(&self, loc: &GitLoc, branch: Option<&str>, limit: usize) -> Result<CiRunList, CiError> {
        let remote = self.remote(loc)?;
        let project_segment = Self::project_seg(&remote);
        let endpoint = gitlab_pipelines_endpoint(&project_segment, branch, limit)?;
        let json = run_cli(
            self.command(loc, &remote, &["api", &endpoint])?,
            &self.cancel,
            self.deadline,
        )?;
        let (runs, discarded) = parse_gitlab_pipelines_with_discarded(&json)?;
        let (runs, overflow) = cap_provider_rows(runs, limit);
        let discarded = discarded.saturating_add(overflow);
        if discarded > 0 {
            tracing::warn!(target: "thegn::ci", discarded_rows = discarded, "discarded malformed or excess GitLab pipeline rows");
        }
        Ok(CiRunList {
            runs,
            discarded_rows: discarded,
        })
    }

    fn run_detail(&self, loc: &GitLoc, run_id: &str) -> Result<CiRunDetail, CiError> {
        validate_ci_id(run_id)?;
        let remote = self.remote(loc)?;
        let proj = Self::project_seg(&remote);
        // Pipeline header + its jobs (two calls; the jobs carry the states).
        let run_endpoint = gitlab_run_endpoint(&proj, run_id, "")?;
        let jobs_endpoint = gitlab_run_endpoint(&proj, run_id, "jobs")?;
        let deadline = Instant::now() + GITLAB_DETAIL_DEADLINE;
        // The operation deadline also bounds every page (take the earlier).
        let deadline = self.deadline.map_or(deadline, |op| op.min(deadline));
        let pipe_json = run_cli(
            self.command(loc, &remote, &["api", &run_endpoint])?,
            &self.cancel,
            self.deadline,
        )?;
        let value: serde_json::Value = decode_provider_json(&pipe_json, "provider pipeline")?;
        let mut run = gitlab_pipeline_from_value(&value)
            .filter(|_| nonempty(&value, "status").is_some())
            .ok_or_else(|| {
                CiError::Malformed(
                    "malformed GitLab pipeline response: missing or invalid pipeline identifier"
                        .into(),
                )
            })?;
        validate_ci_id(&run.id)?;
        if run.id != run_id {
            return Err(CiError::Other(format!(
                "provider returned run id {:?} for requested {run_id:?}",
                run.id
            )));
        }
        // The time budget the job pages actually get: the detail deadline, or
        // the shorter operation deadline, reported if a page is cut by it.
        let page_budget = deadline.saturating_duration_since(Instant::now());
        let (jobs, discarded_jobs, incomplete) =
            collect_gitlab_jobs(GITLAB_JOBS_MAX_BYTES, page_budget, |page, remaining| {
                let Some((timeout, clipped)) =
                    gitlab_page_timeout(deadline.saturating_duration_since(Instant::now()))
                else {
                    return Ok(GitlabJobPage::OverDeadline);
                };
                let endpoint =
                    format!("{jobs_endpoint}?per_page={GITLAB_JOBS_PAGE_SIZE}&page={page}");
                let cmd = self.command(loc, &remote, &["api", &endpoint])?;
                fetch_gitlab_jobs_page(
                    crate::plugin::proc::bounded_group_termination_supported(),
                    cmd,
                    crate::issue::gh_run::Limits {
                        timeout,
                        max_stdout: remaining,
                        max_stderr: CI_CLI_MAX_STDERR,
                    },
                    clipped,
                    &self.cancel,
                )
            })?;
        if discarded_jobs > 0 {
            tracing::warn!(target: "thegn::ci", discarded_rows = discarded_jobs, "discarded malformed GitLab job rows");
        }
        run.jobs = jobs;
        if let Some(reason) = incomplete.map(|detail| detail.reason()) {
            tracing::warn!(target: "thegn::ci", %reason, "GitLab job list incomplete");
        }
        Ok(CiRunDetail {
            run,
            discarded_jobs,
            incomplete,
        })
    }

    fn logs(&self, loc: &GitLoc, _run_id: &str, job_id: &str) -> Result<CiLog, CiError> {
        validate_ci_id(_run_id)?;
        validate_ci_id(job_id)?;
        let remote = self.remote(loc)?;
        let proj = Self::project_seg(&remote);
        let endpoint = gitlab_job_trace_endpoint(&proj, job_id)?;
        run_bounded_log(
            self.command(loc, &remote, &["api", &endpoint])?,
            &self.cancel,
            self.deadline,
        )
    }

    fn workflows(&self, _loc: &GitLoc) -> Result<Vec<CiWorkflow>, CiError> {
        // GitLab has one pipeline definition (`.gitlab-ci.yml`), not a set of
        // dispatchable workflows; manual-trigger support is Phase B.
        Ok(Vec::new())
    }

    fn trigger(
        &self,
        _loc: &GitLoc,
        workflow: &str,
        inputs: &[(String, String)],
    ) -> Result<(), CiError> {
        // Refuse malformed identifiers and inputs before reporting the
        // provider limitation, so callers get the same validation errors on
        // every provider.
        validate_workflow_selector(workflow)?;
        validate_trigger_inputs(inputs)?;
        Err(CiError::Unsupported(
            "GitLab pipeline creation requires an explicit ref and structured inputs".into(),
        ))
    }

    fn rerun(&self, loc: &GitLoc, run_id: &str, scope: RerunScope) -> Result<(), CiError> {
        validate_ci_id(run_id)?;
        if !self.caps().supports(scope) {
            return Err(CiError::Unsupported(match scope {
                RerunScope::All => "GitLab cannot re-run every job; its retry only re-runs failed and canceled jobs".into(),
                RerunScope::Failed => "GitLab cannot retry only failed jobs; its retry includes canceled jobs".into(),
                RerunScope::FailedOrCanceled => {
                    "GitLab cannot retry failed and canceled jobs here".into()
                }
            }));
        }
        let detail = self.run_detail(loc, run_id)?;
        if gitlab_retryable_job_ids(&detail)?.is_empty() {
            return Err(CiError::Other(
                "GitLab retry would be a no-op: no failed or canceled jobs".into(),
            ));
        }
        let remote = self.remote(loc)?;
        let proj = Self::project_seg(&remote);
        // GitLab's `retry` endpoint re-runs failed and canceled jobs only.
        let endpoint = gitlab_run_endpoint(&proj, run_id, "retry")?;
        run_cli(
            self.command(loc, &remote, &["api", "-X", "POST", &endpoint])?,
            &self.cancel,
            self.deadline,
        )
        .map(|_| ())
    }

    fn cancel(&self, loc: &GitLoc, run_id: &str) -> Result<(), CiError> {
        validate_ci_id(run_id)?;
        let remote = self.remote(loc)?;
        let proj = Self::project_seg(&remote);
        let endpoint = gitlab_run_endpoint(&proj, run_id, "cancel")?;
        run_cli(
            self.command(loc, &remote, &["api", "-X", "POST", &endpoint])?,
            &self.cancel,
            self.deadline,
        )
        .map(|_| ())
    }

    fn caps(&self) -> CiCaps {
        CiCaps {
            logs: true,
            steps: false,
            trigger: false,
            rerun: true,
            rerun_all: false,
            rerun_failed: false,
            rerun_failed_or_canceled: true,
            cancel: true,
        }
    }
}

/// Return the jobs that GitLab's pipeline retry operation can retry. A partial
/// detail cannot establish that retry has work to do, so refuse it rather than
/// reporting a successful no-op.
fn gitlab_retryable_job_ids(detail: &CiRunDetail) -> Result<Vec<&str>, CiError> {
    if !detail.is_complete() || detail.discarded_jobs > 0 {
        return Err(CiError::Unsupported(
            "GitLab retry refused because the pipeline job evidence is incomplete or malformed"
                .into(),
        ));
    }
    let retryable = detail
        .run
        .jobs
        .iter()
        .filter(|job| matches!(job.state, CiState::Fail | CiState::Cancelled))
        .map(|job| job.id.as_str())
        .collect::<Vec<_>>();
    Ok(retryable)
}

enum GitlabJobPage {
    Body(String),
    OverBudget,
    OverDeadline,
}

fn gitlab_page_timeout(left: Duration) -> Option<(Duration, bool)> {
    if left.is_zero() {
        None
    } else {
        Some((left.min(CI_CLI_TIMEOUT), left < CI_CLI_TIMEOUT))
    }
}

/// Run one GitLab job-page command. Like every CI subprocess it requires
/// process-tree supervision, checked before anything is spawned.
fn fetch_gitlab_jobs_page(
    tree_supervision_supported: bool,
    cmd: Command,
    limits: crate::issue::gh_run::Limits,
    clipped: bool,
    cancel: &AtomicBool,
) -> Result<GitlabJobPage, CiError> {
    require_ci_process_tree_supervision_for(tree_supervision_supported)?;
    let secrets = command_secrets(&cmd);
    let result = crate::issue::gh_run::run_blocking(cmd, limits, cancel);
    gitlab_page_result(result, clipped, &secrets)
}

fn gitlab_page_result(
    result: Result<String, crate::issue::gh_run::RunError>,
    clipped: bool,
    secrets: &[String],
) -> Result<GitlabJobPage, CiError> {
    use crate::issue::gh_run::RunError;
    match result {
        Ok(body) => Ok(GitlabJobPage::Body(body)),
        Err(RunError::Truncated) => Ok(GitlabJobPage::OverBudget),
        Err(RunError::Timeout) if clipped => Ok(GitlabJobPage::OverDeadline),
        Err(error) => Err(ci_run_error(error, secrets)),
    }
}

/// Page through a GitLab pipeline's jobs. `deadline_budget` is the time the
/// pages were given; it is what a deadline cut reports. GitLab pages by
/// offset, so a job added or retried mid-listing shifts later pages: an id
/// already seen on an earlier page is skipped and the detail marked
/// incomplete (a job may also have shifted out of view). A duplicate within
/// one page is a malformed response and fails the detail.
fn collect_gitlab_jobs(
    max_bytes: usize,
    deadline_budget: Duration,
    mut fetch: impl FnMut(usize, usize) -> Result<GitlabJobPage, CiError>,
) -> Result<(Vec<CiJob>, usize, Option<CiDetailIncomplete>), CiError> {
    let mut jobs = Vec::new();
    let mut ids = std::collections::HashSet::new();
    let mut discarded_jobs = 0usize;
    let mut provider_rows = 0usize;
    let mut bytes = 0usize;
    let mut complete = false;
    let mut incomplete = None;
    let mut shifted = false;
    for page in 1..=GITLAB_JOBS_MAX_PAGES {
        let remaining = max_bytes.saturating_sub(bytes);
        if page > 1 && remaining == 0 {
            incomplete = Some(CiDetailIncomplete::ByteBudget { bytes: max_bytes });
            break;
        }
        let jobs_json = match fetch(page, remaining)? {
            GitlabJobPage::Body(body) => body,
            GitlabJobPage::OverBudget if page == 1 => {
                return Err(CiError::TooLarge(
                    "provider output byte budget exhausted".into(),
                ));
            }
            GitlabJobPage::OverBudget => {
                incomplete = Some(CiDetailIncomplete::ByteBudget { bytes: max_bytes });
                break;
            }
            GitlabJobPage::OverDeadline if page == 1 => {
                return Err(CiError::Other("CI provider command timed out".into()));
            }
            GitlabJobPage::OverDeadline => {
                incomplete = Some(CiDetailIncomplete::Deadline {
                    budget: deadline_budget,
                });
                break;
            }
        };
        bytes = bytes.saturating_add(jobs_json.len());
        let page_rows = decode_provider_json::<Vec<serde_json::Value>>(&jobs_json, "GitLab jobs")?;
        let page_length = page_rows.len();
        provider_rows = provider_rows.saturating_add(page_length);
        let (parsed, discarded) = parse_provider_row(&page_rows, gitlab_job_from_value);
        let mut page_ids = std::collections::HashSet::new();
        for job in parsed {
            if !page_ids.insert(job.id.clone()) {
                return Err(CiError::Other(format!(
                    "duplicate GitLab job id {:?}",
                    job.id
                )));
            }
            if ids.insert(job.id.clone()) {
                jobs.push(job);
            } else {
                shifted = true;
            }
        }
        discarded_jobs = discarded_jobs.saturating_add(discarded);
        if provider_rows > GITLAB_JOBS_MAX_ROWS {
            jobs.truncate(GITLAB_JOBS_MAX_ROWS.saturating_sub(discarded_jobs));
            incomplete = Some(CiDetailIncomplete::RowBudget {
                rows: GITLAB_JOBS_MAX_ROWS,
            });
            break;
        }
        if page_length < GITLAB_JOBS_PAGE_SIZE {
            complete = true;
            break;
        }
    }
    if !complete && incomplete.is_none() {
        incomplete = Some(CiDetailIncomplete::PageBudget {
            pages: GITLAB_JOBS_MAX_PAGES,
        });
    }
    if shifted && incomplete.is_none() {
        incomplete = Some(CiDetailIncomplete::ShiftedPages);
    }
    Ok((jobs, discarded_jobs, incomplete))
}

/// Extract a GitLab project path (`group/sub/repo`, keeping subgroups) from a
/// git remote URL. Pure, tested.
pub fn gitlab_project_path(url: &str) -> Option<String> {
    parse_gitlab_remote(url).map(|remote| remote.project)
}

#[derive(Debug, Clone)]
struct GitlabRemote {
    host: String,
    project: String,
}

fn parse_gitlab_remote_checked(raw: &str) -> Result<GitlabRemote, CiError> {
    parse_gitlab_remote(raw)
        .ok_or_else(|| CiError::Other("invalid GitLab remote authority or project path".into()))
}

fn snapshot_gitlab_remote(
    read_origin: impl FnOnce() -> Option<String>,
) -> Result<GitlabRemote, CiError> {
    let raw = read_origin().ok_or(CiError::NotConfigured)?;
    parse_gitlab_remote_checked(&raw)
}

fn normalize_gitlab_host(raw: &str) -> Option<String> {
    if raw.contains("://") {
        let url = url::Url::parse(raw).ok()?;
        if !matches!(url.scheme(), "http" | "https")
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return None;
        }
        let host = url.host_str()?;
        return Some(match url.port() {
            Some(port) => format!("{host}:{port}").to_ascii_lowercase(),
            None => host.to_ascii_lowercase(),
        });
    }
    let host = raw.trim().trim_matches('/').to_ascii_lowercase();
    (!host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':')))
    .then_some(host)
}

/// Accept only ordinary SSH/HTTP(S) git remotes with an unambiguous host and
/// plain project path. An SSH URL's port is the SSH daemon's port, not the
/// provider API port, so it is omitted from the authority. Encoded paths and
/// URL decorations are rejected before constructing an authenticated
/// `glab api` request.
fn parse_gitlab_remote(raw: &str) -> Option<GitlabRemote> {
    let raw = raw.trim();
    let (host, path) = if raw.contains("://") {
        if !raw_url_path_is_unambiguous(raw) {
            return None;
        }
        let parsed = url::Url::parse(raw).ok()?;
        if !matches!(parsed.scheme(), "https" | "http" | "ssh")
            || parsed.host_str().is_none()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
            || (parsed.scheme() != "ssh" && !parsed.username().is_empty())
            || (parsed.scheme() == "ssh"
                && !parsed.username().is_empty()
                && parsed.username() != "git")
            || parsed.password().is_some()
        {
            return None;
        }
        // An ssh URL's port belongs to the SSH daemon, not the provider API.
        let host = match parsed.port() {
            Some(port) if parsed.scheme() != "ssh" => {
                format!("{}:{port}", parsed.host_str()?)
            }
            _ => parsed.host_str()?.to_string(),
        };
        (
            host.to_ascii_lowercase(),
            parsed.path().trim_start_matches('/').to_string(),
        )
    } else {
        // SCP-like SSH: optional conventional username, a DNS/IPv4 host, and
        // a colon before the path. IPv6 must use a real ssh:// URL.
        let (authority, path) = raw.split_once(':')?;
        let (username, host) = authority
            .rsplit_once('@')
            .map_or((None, authority), |(username, host)| (Some(username), host));
        if username.is_some_and(|user| {
            user.is_empty()
                || !user
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        }) {
            return None;
        }
        if host.is_empty()
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        {
            return None;
        }
        (host.to_ascii_lowercase(), path.to_string())
    };
    let path = path.strip_suffix(".git").unwrap_or(&path);
    let segments: Vec<_> = path.split('/').collect();
    if segments.len() < 2
        || segments.iter().any(|part| {
            part.is_empty()
                || *part == "."
                || *part == ".."
                || part.starts_with('.')
                || part
                    .bytes()
                    .any(|b| !b.is_ascii_alphanumeric() && !matches!(b, b'.' | b'_' | b'-'))
        })
    {
        return None;
    }
    Some(GitlabRemote {
        host,
        project: segments.join("/"),
    })
}

/// Check path text before `url::Url` can normalize dot segments or decode its
/// interpretation of delimiters. Encoded path bytes are rejected entirely:
/// project components have a deliberately narrow literal grammar.
fn raw_url_path_is_unambiguous(raw: &str) -> bool {
    let Some((_, authority_and_path)) = raw.split_once("://") else {
        return false;
    };
    let authority_end = authority_and_path
        .find(['/', '?', '#'])
        .unwrap_or(authority_and_path.len());
    let suffix = &authority_and_path[authority_end..];
    let path_end = suffix.find(['?', '#']).unwrap_or(suffix.len());
    let path = &suffix[..path_end];
    if !path
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'_' | b'-'))
    {
        return false;
    }
    path.split('/')
        .filter(|component| !component.is_empty())
        .all(|component| component != "." && component != "..")
}

fn encode_project_segment(project: &str) -> String {
    let mut encoded = String::new();
    for byte in project.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            write!(encoded, "%{byte:02X}").expect("writing to String cannot fail");
        }
    }
    encoded
}

/// Parse `GET projects/:id/pipelines` (array) into runs.
pub fn parse_gitlab_pipelines(json: &str) -> Result<Vec<CiRun>, CiError> {
    parse_gitlab_pipelines_with_discarded(json).map(|parsed| parsed.0)
}

pub fn parse_gitlab_pipelines_with_discarded(json: &str) -> Result<(Vec<CiRun>, usize), CiError> {
    let rows = decode_provider_json::<Vec<serde_json::Value>>(json, "GitLab pipelines")?;
    Ok(parse_provider_row(&rows, gitlab_pipeline_from_value))
}

/// Parse `GET projects/:id/pipelines/:id` (single object) into a run header.
pub fn parse_gitlab_pipeline_detail(json: &str) -> Result<Option<CiRun>, CiError> {
    let v: serde_json::Value = decode_provider_json(json, "GitLab pipeline")?;
    if !v.is_object() {
        return Ok(None);
    }
    let Some(run) = gitlab_pipeline_from_value(&v) else {
        return Ok(None);
    };
    if nonempty(&v, "status").is_none() {
        return Ok(None);
    }
    Ok(Some(run))
}

fn gitlab_pipeline_from_value(v: &serde_json::Value) -> Option<CiRun> {
    let id = json_id(v, "id")?;
    let status = nonempty(v, "status")?;
    warn_unknown_gitlab_state(&status);
    let terminal = CiState::from_gitlab(&status).is_terminal();
    Some(CiRun {
        id: id.clone(),
        name: nonempty(v, "name").unwrap_or_else(|| format!("pipeline #{id}")),
        title: nonempty(v, "ref").unwrap_or_default(),
        event: nonempty(v, "source").unwrap_or_default(),
        branch: nonempty(v, "ref").unwrap_or_default(),
        sha: nonempty(v, "sha").unwrap_or_default(),
        state: CiState::from_gitlab(&status),
        status_raw: status,
        conclusion_raw: None,
        url: nonempty(v, "web_url").unwrap_or_default(),
        run_number: v.get("iid").and_then(serde_json::Value::as_u64),
        attempt: None,
        started_at: nonempty(v, "created_at"),
        finished_at: terminal.then(|| nonempty(v, "updated_at")).flatten(),
        jobs: Vec::new(),
    })
}

/// Parse `GET projects/:id/pipelines/:id/jobs` (array) into jobs.
pub fn parse_gitlab_jobs(json: &str) -> Result<Vec<CiJob>, CiError> {
    parse_gitlab_jobs_with_discarded(json).map(|parsed| parsed.0)
}

pub fn parse_gitlab_jobs_with_discarded(json: &str) -> Result<(Vec<CiJob>, usize), CiError> {
    let arr = decode_provider_json::<Vec<serde_json::Value>>(json, "GitLab jobs")?;
    Ok(parse_provider_row(&arr, gitlab_job_from_value))
}

fn gitlab_job_from_value(v: &serde_json::Value) -> Option<CiJob> {
    let id = json_id(v, "id")?;
    let status = nonempty(v, "status")?;
    warn_unknown_gitlab_state(&status);
    Some(CiJob {
        id,
        name: nonempty(v, "name").unwrap_or_default(),
        state: CiState::from_gitlab(&status),
        url: nonempty(v, "web_url"),
        started_at: nonempty(v, "started_at"),
        finished_at: nonempty(v, "finished_at"),
        steps: Vec::new(),
    })
}

fn warn_unknown_gitlab_state(status: &str) {
    if !matches!(
        status.to_ascii_lowercase().as_str(),
        "created"
            | "waiting_for_resource"
            | "preparing"
            | "pending"
            | "running"
            | "success"
            | "failed"
            | "canceled"
            | "cancelled"
            | "skipped"
            | "manual"
            | "scheduled"
            | "canceling"
            | "waiting_for_callback"
    ) {
        tracing::warn!(target: "thegn::ci", unknown_states = 1, status, "unknown GitLab CI state; using fallback mapping");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_account_lookup_is_memoised_and_backs_off() {
        use std::cell::Cell;
        let calls = Cell::new(0);
        let t0 = Instant::now();
        let host = "memo-test.example";
        let get = |now, backed_off: bool, value: Option<&'static str>| {
            cached_github_account(
                host,
                now,
                || backed_off,
                || false,
                || {
                    calls.set(calls.get() + 1);
                    value.map(str::to_owned)
                },
            )
        };
        // A hit is reused for the TTL, then probed again.
        assert_eq!(get(t0, false, Some("7")).as_deref(), Some("7"));
        assert_eq!(
            get(t0 + Duration::from_secs(599), false, Some("8")).as_deref(),
            Some("7")
        );
        assert_eq!(calls.get(), 1);
        assert_eq!(get(t0 + GITHUB_ACCOUNT_TTL, false, None), None);
        assert_eq!(calls.get(), 2);
        // A miss is reused for the shorter miss TTL.
        let t1 = t0 + GITHUB_ACCOUNT_TTL;
        assert_eq!(get(t1 + Duration::from_secs(59), false, Some("9")), None);
        assert_eq!(calls.get(), 2);
        assert_eq!(
            get(t1 + GITHUB_ACCOUNT_MISS_TTL, false, Some("9")).as_deref(),
            Some("9")
        );
        assert_eq!(calls.get(), 3);
        // While backed off, an expired value is served without probing.
        let t2 = t1 + GITHUB_ACCOUNT_MISS_TTL + GITHUB_ACCOUNT_TTL;
        assert_eq!(get(t2, true, Some("10")).as_deref(), Some("9"));
        assert_eq!(calls.get(), 3);
        // A cancelled miss is not remembered.
        let host = "memo-cancel.example";
        assert_eq!(
            cached_github_account(host, t0, || false, || true, || None),
            None
        );
        assert_eq!(
            cached_github_account(host, t0, || false, || false, || Some("1".into())).as_deref(),
            Some("1")
        );
    }

    #[test]
    fn only_typed_spawn_failure_maps_to_not_installed() {
        use crate::issue::gh_run::RunError;

        assert_eq!(
            ci_run_error(RunError::NotInstalled, &[]),
            CiError::NotInstalled
        );
        assert_eq!(
            ci_run_error(
                RunError::Exit {
                    code: Some(1),
                    stderr: "glab: command not found".into(),
                },
                &[],
            ),
            CiError::Other("glab: command not found".into())
        );
    }

    #[test]
    fn cache_context_names_system_host_and_project() {
        let github_https = cache_context_for(CiSystem::GithubActions, "https://github.com/o/r.git");
        assert_eq!(github_https.as_deref(), Some("github:github.com/o/r"));
        assert_eq!(
            cache_context_for(CiSystem::GithubActions, "git@github.com:o/r.git"),
            github_https
        );
        assert_eq!(
            cache_context_for(
                CiSystem::GitlabCi,
                "https://gitlab.example.com:8443/g/sub/p.git"
            )
            .as_deref(),
            Some("gitlab:gitlab.example.com:8443/g/sub/p")
        );
        assert_eq!(
            cache_context_for(CiSystem::GithubActions, "https://user:pw@github.com/o/r"),
            None
        );
        assert_eq!(
            cache_context_for(CiSystem::GithubActions, "https://github.com.evil.test/o/r"),
            None
        );
        assert_eq!(
            cache_context_for(CiSystem::Drone, "https://github.com/o/r"),
            None
        );
    }

    #[test]
    fn cache_context_for_account_separates_principals_on_the_same_project() {
        let account_a = cache_context_for_account(
            CiSystem::GithubActions,
            "https://github.com/o/r.git",
            "alice",
        );
        let account_b =
            cache_context_for_account(CiSystem::GithubActions, "https://github.com/o/r.git", "bob");

        assert_eq!(
            account_a.as_deref(),
            Some("github:github.com/o/r#account:alice")
        );
        assert_eq!(
            account_b.as_deref(),
            Some("github:github.com/o/r#account:bob")
        );
        assert_ne!(account_a, account_b);
        assert_eq!(
            cache_context_for_account(
                CiSystem::GithubActions,
                "https://github.com/o/r.git",
                "  alice  "
            ),
            account_a
        );
        assert_eq!(
            cache_context_for_account(
                CiSystem::GithubActions,
                "https://github.com/o/r.git",
                "\nalice"
            ),
            None
        );
    }

    #[test]
    fn gitlab_cache_generation_changes_on_token_rotation_without_exposing_token() {
        let a = GitlabCredential::Configured {
            token: "fixture-token-generation-a".into(),
            explicit: true,
        };
        let b = GitlabCredential::Configured {
            token: "fixture-token-generation-b".into(),
            explicit: true,
        };
        let generation_a = a.cache_generation();
        let generation_b = b.cache_generation();
        assert_ne!(generation_a, generation_b);
        assert!(generation_a.starts_with("configured:"));
        assert!(!generation_a.contains("fixture-token-generation-a"));
    }

    #[test]
    fn authenticated_account_switch_changes_provider_cache_context() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        // The fake `gh` reads the account from a file, so one PATH guard serves
        // both probes (`EnvGuard` holds a non-reentrant lock: stacking two
        // guards in one test deadlocks).
        let account_file = temp.path().join("account");
        let gh = bin.join("gh");
        std::fs::write(
            &gh,
            format!(
                // Like real gh, `api` rejects `--repo` as an unknown flag.
                "#!/bin/sh\ncase \" $* \" in *\" api \"*\" --repo \"*) echo 'unknown flag: --repo' >&2; exit 1 ;; *\" api \"*\"/user \"*) cat '{}' ;; *) printf '[]\\n' ;; esac\n",
                account_file.display()
            ),
        )
        .unwrap();
        if thegn_core::fsperm::make_executable_for_test(&gh).is_err() {
            return;
        }
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let gh_config = temp.path().join("gh-config");
        std::fs::create_dir(&gh_config).unwrap();
        let gh_config_s = gh_config.display().to_string();
        let _path = thegn_core::testenv::EnvGuard::mutate_pairs(&[
            ("PATH", Some(&path)),
            ("GH_CONFIG_DIR", Some(&gh_config_s)),
            ("GH_TOKEN", None),
            ("GITHUB_TOKEN", None),
        ]);
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        assert!(
            thegn_core::util::git_cmd(&repo)
                .args(["init", "-q"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            thegn_core::util::git_cmd(&repo)
                .args(["remote", "add", "origin", "https://github.com/o/r.git"])
                .status()
                .unwrap()
                .success()
        );
        let loc = GitLoc::Local(repo);
        let cfg = CiConfig::default();
        // `gh auth switch` rewrites hosts.yml; the memoised account follows it.
        std::fs::write(&account_file, "101\n").unwrap();
        std::fs::write(gh_config.join("hosts.yml"), "github.com:\n  user: a\n").unwrap();
        let (_, context_a) = provider_and_context_for(&loc, &cfg).unwrap();
        std::fs::write(&account_file, "202\n").unwrap();
        std::fs::write(gh_config.join("hosts.yml"), "github.com:\n  user: b\n").unwrap();
        let (_, context_b) = provider_and_context_for(&loc, &cfg).unwrap();

        assert_eq!(
            context_a.as_deref(),
            Some("github:github.com/o/r#account:101")
        );
        assert_eq!(
            context_b.as_deref(),
            Some("github:github.com/o/r#account:202")
        );
        assert_ne!(context_a, context_b);
    }

    #[test]
    fn gitlab_cache_context_is_bound_to_resolved_token_generation() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let glab = bin.join("glab");
        std::fs::write(
            &glab,
            "#!/bin/sh\ncase \" $* \" in *\" api user \"*) printf '%s\\n' '{\"id\":41}' ;; *) printf '[]\\n' ;; esac\n",
        )
        .unwrap();
        if thegn_core::fsperm::make_executable_for_test(&glab).is_err() {
            return;
        }
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _path = thegn_core::testenv::EnvGuard::mutate_pairs(&[("PATH", Some(&path))]);
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        assert!(
            thegn_core::util::git_cmd(&repo)
                .args(["init", "-q"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            thegn_core::util::git_cmd(&repo)
                .args([
                    "remote",
                    "add",
                    "origin",
                    "https://gitlab.example.test/group/repo.git"
                ])
                .status()
                .unwrap()
                .success()
        );
        let loc = GitLoc::Local(repo);
        // A self-hosted `*.example.test` host is not auto-detected as GitLab.
        let mut cfg = CiConfig {
            provider: thegn_core::config::CiProviderKind::Gitlab,
            ..CiConfig::default()
        };
        cfg.gitlab.host = "gitlab.example.test".into();
        cfg.gitlab.token = "fixture-token-generation-a".into();
        let (_, context_a) = provider_and_context_for(&loc, &cfg).unwrap();
        cfg.gitlab.token = "fixture-token-generation-b".into();
        let (_, context_b) = provider_and_context_for(&loc, &cfg).unwrap();

        assert_ne!(context_a, context_b);
        assert!(!context_a.unwrap().contains("fixture-token-generation-a"));
    }

    #[test]
    fn log_collector_matches_collect_log_for_any_chunking() {
        let mut many_lines = String::new();
        for n in 0..2100 {
            writeln!(many_lines, "line {n}").expect("writing to String cannot fail");
        }
        let inputs: [&[u8]; 3] = [
            b"before\n-----BEGIN PRIVATE KEY-----\nsecret-body\n-----END PRIVATE KEY-----\nafter\n",
            b"build\tstep\t2024-01-01T00:00:00.0000000Z -----BEGIN OPENSSH PRIVATE KEY-----\nSYNTHETICKEYBODY\nbuild\tstep\t2024-01-01T00:00:01.0000000Z -----END OPENSSH PRIVATE KEY-----\nafter\n",
            many_lines.as_bytes(),
        ];
        for input in inputs {
            let expected = collect_log(input).unwrap();
            for chunk_size in [1, 7, 8192] {
                let mut collector = LogCollector::new();
                for chunk in input.chunks(chunk_size) {
                    collector.feed(chunk);
                }
                assert_eq!(collector.finish(), expected, "chunk size {chunk_size}");
            }
        }
    }

    fn bounded_shell_available() -> bool {
        crate::plugin::proc::bounded_group_termination_supported()
            && Command::new("sh").arg("-c").arg("exit 0").output().is_ok()
    }

    fn test_limits(timeout: Duration, max_stdout: usize) -> crate::issue::gh_run::Limits {
        crate::issue::gh_run::Limits {
            timeout,
            max_stdout,
            max_stderr: 1024,
        }
    }

    fn test_cancel() -> AtomicBool {
        AtomicBool::new(false)
    }

    #[test]
    fn unsupported_platform_refuses_ci_subprocess_before_spawn() {
        assert_eq!(
            require_ci_process_tree_supervision_for(false),
            Err(CiError::Unsupported(
                "CI provider subprocess tree termination is unavailable on this platform".into()
            ))
        );
    }

    #[test]
    fn bounded_cli_times_out_a_hung_provider() {
        if !bounded_shell_available() {
            return;
        }
        let start = std::time::Instant::now();
        let result = run_cli_within(
            {
                let mut cmd = Command::new("sh");
                cmd.args(["-c", "sleep 30"]);
                cmd
            },
            test_limits(Duration::from_millis(200), 1024),
            &test_cancel(),
        );
        assert!(
            matches!(result, Err(CiError::Other(message)) if message == "CI provider command timed out")
        );
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn provider_json_preflight_rejects_structure_and_field_overflow() {
        let too_many = format!("[{}]", vec!["0"; PROVIDER_JSON_LIMITS.items + 1].join(","));
        assert!(parse_gh_runs_with_discarded(&too_many).is_err());

        let object = format!(
            "{{{}}}",
            (0..52)
                .map(|index| format!("\"k{index}\":0"))
                .collect::<Vec<_>>()
                .join(",")
        );
        let many_nodes = format!("[{}]", vec![object; 5000].join(","));
        assert!(parse_gh_runs_with_discarded(&many_nodes).is_err());

        let nested = format!(
            "{}0{}",
            "[".repeat(PROVIDER_JSON_LIMITS.depth + 1),
            "]".repeat(PROVIDER_JSON_LIMITS.depth + 1)
        );
        assert!(parse_gh_runs_with_discarded(&nested).is_err());

        let oversized = "x".repeat(PROVIDER_JSON_LIMITS.string_len + 1);
        let row = format!(
            r#"[{{"databaseId":1,"workflowName":"CI","status":"completed","displayTitle":"{oversized}"}}]"#
        );
        assert!(parse_gh_runs_with_discarded(&row).is_err());
    }

    #[test]
    fn bounded_json_has_below_at_and_above_boundaries_for_every_limit() {
        let base = PROVIDER_JSON_LIMITS;

        assert!(matches!(
            bounded_json("{}", JsonLimits { bytes: 1, ..base }),
            Err(JsonScanError::TooLarge(_))
        ));
        assert!(bounded_json("{}", JsonLimits { bytes: 2, ..base }).is_ok());
        assert!(bounded_json("{}", JsonLimits { bytes: 3, ..base }).is_ok());

        assert!(matches!(
            bounded_json("[0]", JsonLimits { depth: 0, ..base }),
            Err(JsonScanError::TooLarge(_))
        ));
        assert!(bounded_json("[0]", JsonLimits { depth: 1, ..base }).is_ok());
        assert!(bounded_json("[0]", JsonLimits { depth: 2, ..base }).is_ok());

        assert!(matches!(
            bounded_json("[0,1]", JsonLimits { items: 1, ..base }),
            Err(JsonScanError::TooLarge(_))
        ));
        assert!(bounded_json("[0,1]", JsonLimits { items: 2, ..base }).is_ok());
        assert!(bounded_json("[0,1]", JsonLimits { items: 3, ..base }).is_ok());

        assert!(matches!(
            bounded_json(
                "\"ab\"",
                JsonLimits {
                    string_len: 1,
                    ..base
                }
            ),
            Err(JsonScanError::TooLarge(_))
        ));
        assert!(
            bounded_json(
                "\"ab\"",
                JsonLimits {
                    string_len: 2,
                    ..base
                }
            )
            .is_ok()
        );
        assert!(
            bounded_json(
                "\"ab\"",
                JsonLimits {
                    string_len: 3,
                    ..base
                }
            )
            .is_ok()
        );
    }

    #[test]
    fn bounded_json_accepts_pretty_printed_object_and_array_whitespace() {
        let input = "{\n  \"a\": 1,\n  \"b\": [ 1 ,\n 2 ]\n}";

        assert!(bounded_json(input, PROVIDER_JSON_LIMITS).is_ok());
    }

    #[test]
    fn bounded_json_enforces_each_container_cap_with_all_common_whitespace() {
        let limits = JsonLimits {
            items: 32,
            container_items: 2,
            ..PROVIDER_JSON_LIMITS
        };
        for input in [
            "[0,1]",
            "[\n  0,\n  1\n]",
            r#"{"a":0,"b":1}"#,
            "{\n  \"a\" : 0 ,\n  \"b\" : 1\n}",
            "{\"outer\" : [ 0 , 1 ] , \"other\" : { \"x\" : 2 , \"y\" : 3 } }",
        ] {
            assert!(
                bounded_json(input, limits).is_ok(),
                "accepted input: {input}"
            );
        }
        for input in [
            "[0,1,2]",
            "{\"a\":0,\"b\":1,\"c\":2}",
            "{\n  \"a\" : 0 ,\n  \"b\" : 1 ,\n  \"c\" : 2\n}",
            "{\"outer\" : [ 0 , 1 , 2 ]}",
        ] {
            assert!(
                matches!(
                    bounded_json(input, limits),
                    Err(JsonScanError::TooLarge("JSON container item limit"))
                ),
                "accepted over-cap input: {input}"
            );
        }
    }

    #[test]
    fn oversized_provider_json_is_refused_before_tree_decode() {
        let input = " ".repeat(PROVIDER_JSON_LIMITS.bytes + 1);
        assert!(matches!(
            parse_gh_runs(&input),
            Err(CiError::TooLarge(message)) if message.contains("byte limit")
        ));
        assert!(matches!(
            parse_gh_runs("not json"),
            Err(CiError::Malformed(_))
        ));
    }

    #[test]
    fn oversized_retained_status_discards_provider_row() {
        let status = "s".repeat(MAX_PROVIDER_FIELD_BYTES + 1);
        let payload = format!(r#"[{{"databaseId":1,"workflowName":"CI","status":"{status}"}}]"#);
        let (runs, discarded) = parse_gh_runs_with_discarded(&payload).unwrap();
        assert!(runs.is_empty());
        assert_eq!(discarded, 1);
    }

    #[test]
    fn provider_run_rows_are_capped_to_requested_limit() {
        let payload = r#"[
          {"databaseId":1,"workflowName":"one","status":"completed"},
          {"databaseId":2,"workflowName":"two","status":"completed"},
          {"databaseId":3,"workflowName":"three","status":"completed"}
        ]"#;
        let (runs, _) = parse_gh_runs_with_discarded(payload).unwrap();
        let (runs, overflow) = cap_provider_rows(runs, 2);
        assert_eq!(runs.len(), 2);
        assert_eq!(overflow, 1);
    }

    #[test]
    fn bounded_cli_observes_external_cancellation() {
        if !bounded_shell_available() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let signal = Arc::clone(&cancel);
        let start = std::time::Instant::now();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                signal.store(true, std::sync::atomic::Ordering::Relaxed);
            });
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "sleep 30"]);
            let result = run_cli_within(cmd, test_limits(Duration::from_secs(10), 1024), &cancel);
            assert!(
                matches!(result, Err(CiError::Other(message)) if message == "CI provider command cancelled")
            );
        });
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn bounded_cli_reaps_pipe_holding_descendants() {
        if !bounded_shell_available() {
            return;
        }
        let start = std::time::Instant::now();
        let result = run_cli_within(
            {
                let mut cmd = Command::new("sh");
                cmd.args(["-c", "sleep 30 & echo ok"]);
                cmd
            },
            test_limits(Duration::from_secs(2), 1024),
            &test_cancel(),
        );
        assert!(result.is_ok());
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn bounded_log_times_out_a_hung_provider() {
        if !bounded_shell_available() {
            return;
        }
        let start = std::time::Instant::now();
        let result = run_bounded_log_within(
            {
                let mut cmd = Command::new("sh");
                cmd.args(["-c", "sleep 30"]);
                cmd
            },
            test_limits(Duration::from_millis(200), 1024),
            &test_cancel(),
        );
        assert!(
            matches!(result, Err(CiError::Other(message)) if message == "CI provider command timed out")
        );
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn bounded_log_observes_external_cancellation() {
        if !bounded_shell_available() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let signal = Arc::clone(&cancel);
        let start = std::time::Instant::now();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                signal.store(true, std::sync::atomic::Ordering::Relaxed);
            });
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "sleep 30"]);
            let result =
                run_bounded_log_within(cmd, test_limits(Duration::from_secs(10), 1024), &cancel);
            assert!(
                matches!(result, Err(CiError::Other(message)) if message == "CI provider command cancelled")
            );
        });
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn bounded_log_reaps_pipe_holding_descendants() {
        if !bounded_shell_available() {
            return;
        }
        let start = std::time::Instant::now();
        let result = run_bounded_log_within(
            {
                let mut cmd = Command::new("sh");
                cmd.args(["-c", "sleep 30 & printf 'a\\nb\\n'"]);
                cmd
            },
            test_limits(Duration::from_secs(2), 1024),
            &test_cancel(),
        );
        let log = result.expect("bounded log should finish after killing the descendant");
        assert_eq!(log.text, "a\nb\n");
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn bounded_log_classifies_nonzero_exit_like_bounded_cli() {
        if !bounded_shell_available() {
            return;
        }
        let script = "printf 'fatal: authentication required\\n' >&2; exit 1";
        let mut cli = Command::new("sh");
        cli.args(["-c", script]);
        let cli_error = run_cli_within(
            cli,
            test_limits(Duration::from_secs(2), 1024),
            &test_cancel(),
        )
        .expect_err("provider command should fail");
        let mut log = Command::new("sh");
        log.args(["-c", script]);
        let log_error = run_bounded_log_within(
            log,
            test_limits(Duration::from_secs(2), 1024),
            &test_cancel(),
        )
        .expect_err("provider log command should fail");
        assert_eq!(log_error, cli_error);
    }

    #[test]
    fn bounded_cli_rejects_stdout_over_its_byte_budget() {
        if !bounded_shell_available() {
            return;
        }
        let result = run_cli_within(
            {
                let mut cmd = Command::new("sh");
                cmd.args(["-c", "while :; do printf x; done"]);
                cmd
            },
            test_limits(Duration::from_secs(5), 1024),
            &test_cancel(),
        );
        assert!(
            matches!(result, Err(CiError::TooLarge(message)) if message == "provider output byte budget exhausted")
        );
    }

    #[test]
    fn bounded_cli_preserves_spawn_io_error_detail() {
        if !crate::plugin::proc::bounded_group_termination_supported() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let result = run_cli_within(
            Command::new(temp.path()),
            test_limits(Duration::from_secs(1), 1024),
            &test_cancel(),
        );
        assert!(matches!(result, Err(CiError::Other(message)) if message
                .strip_prefix("CI provider command failed: ")
                .is_some_and(|detail| !detail.is_empty())));
    }

    /// Fixed-seed LCG so adversarial chunking is reproducible without a dependency.
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
    }

    fn feed_chunked_checked(input: &[u8], seed: u64) -> String {
        let mut rng = Lcg(seed);
        let mut collector = LogCollector::new();
        let mut rest = input;
        while !rest.is_empty() {
            let take = (1 + (rng.next() as usize) % 70_000).min(rest.len());
            let (chunk, tail) = rest.split_at(take);
            collector.feed(chunk);
            assert!(
                collector.held_bytes() <= LOG_COLLECTOR_PEAK_BYTES,
                "held {} > peak {}",
                collector.held_bytes(),
                LOG_COLLECTOR_PEAK_BYTES
            );
            rest = tail;
        }
        let (text, _truncated) = collector.finish();
        let allowance = thegn_core::ci_log::REDACTION_MARKER.len() + 2;
        assert!(
            text.len() <= PROVIDER_LOG_MAX_BYTES + allowance,
            "finished text {} too large",
            text.len()
        );
        text
    }

    #[test]
    fn collector_peak_holds_for_many_max_length_lines() {
        let mut line = vec![b'a'; PROVIDER_LOG_MAX_BYTES - 1];
        line.push(b'\n');
        let input: Vec<u8> = line.repeat(6);
        assert!(input.len() > PROVIDER_LOG_MAX_BYTES * 5);
        feed_chunked_checked(&input, 1);
    }

    #[test]
    fn collector_peak_holds_for_ten_mib_line_without_newline() {
        let input = vec![b'z'; 10 * 1024 * 1024];
        feed_chunked_checked(&input, 2);
    }

    #[test]
    fn collector_peak_holds_for_alternating_pem_markers() {
        let unit = concat!("-----BEGIN ", "KEY-----\nabc\n", "-----END ", "KEY-----\n");
        let input = unit.repeat(PROVIDER_LOG_MAX_LINES * 2);
        assert!(input.lines().count() > PROVIDER_LOG_MAX_LINES);
        feed_chunked_checked(input.as_bytes(), 3);
    }

    #[test]
    fn collector_peak_holds_for_end_without_begin_after_many_lines() {
        let mut input = "\n".repeat(PROVIDER_LOG_MAX_LINES - 1);
        input.push_str(concat!("-----END ", "KEY-----\n"));
        input.push_str(&"tail line\n".repeat(PROVIDER_LOG_MAX_LINES));
        feed_chunked_checked(input.as_bytes(), 4);
    }

    #[test]
    fn collector_peak_holds_for_crlf_lines() {
        let mut input = b"crlf line of text\r\n".repeat(PROVIDER_LOG_MAX_LINES * 3);
        let mut line = vec![b'c'; PROVIDER_LOG_MAX_BYTES / 2];
        line.extend_from_slice(b"\r\n");
        input.extend_from_slice(&line.repeat(5));
        feed_chunked_checked(&input, 5);
    }

    #[test]
    fn collector_redacts_pem_before_evicting_its_begin_line() {
        let mut input = String::from("-----BEGIN PRIVATE KEY-----\n");
        for _ in 0..PROVIDER_LOG_MAX_LINES + 1 {
            input.push_str("ordinary line\n");
        }
        input.push_str("SYNTHETIC_KEY_BODY\n-----END PRIVATE KEY-----\n");
        for _ in 0..PROVIDER_LOG_MAX_LINES - 2 {
            input.push_str("ordinary line\n");
        }
        let (tail, truncated) = collect_log(input.as_bytes()).unwrap();
        assert!(truncated);
        assert!(!tail.contains("SYNTHETIC_KEY_BODY"));
        assert!(tail.contains("ordinary line"));
    }

    #[test]
    fn collector_redacts_prefixed_pem_before_evicting_its_begin_line() {
        let mut input =
            String::from("build\tstep\t2024-01-01T00:00:00Z -----BEGIN OPENSSH PRIVATE KEY-----\n");
        for _ in 0..PROVIDER_LOG_MAX_LINES + 1 {
            input.push_str("ordinary line\n");
        }
        input.push_str(
            "SYNTHETIC_KEY_BODY\nbuild\tstep\t2024-01-01T00:00:01Z -----END OPENSSH PRIVATE KEY-----\n",
        );
        for _ in 0..PROVIDER_LOG_MAX_LINES - 2 {
            input.push_str("ordinary line\n");
        }
        let (tail, truncated) = collect_log(input.as_bytes()).unwrap();
        assert!(truncated);
        assert!(!tail.contains("SYNTHETIC_KEY_BODY"));
        assert!(tail.contains("ordinary line"));
    }

    #[test]
    fn collector_redacts_retained_prefix_before_an_unmatched_end() {
        let input = concat!(
            "SYNTHETIC_UNKNOWN_PREFIX_SECRET\r\n",
            "ordinary diagnostic\r\n",
            "-----END PRIVATE KEY-----\r\n",
            "after\r\n",
        );
        let (text, truncated) = collect_log(input.as_bytes()).unwrap();
        let marker = thegn_core::ci_log::REDACTION_MARKER;

        assert_eq!(
            text,
            format!("{marker}\r\n{marker}\r\n{marker}\r\nafter\r\n")
        );
        assert!(!truncated);
    }

    #[test]
    fn collector_unmatched_end_redaction_survives_one_byte_and_chunk_edge_reads() {
        let mut input = vec![b'x'; 8192 - 3];
        input.extend_from_slice(
            b"\nSYNTHETIC_SPLIT_PREFIX_SECRET\n-----END PRIVATE KEY-----\nafter\n",
        );
        let expected = collect_log(input.as_slice()).unwrap();

        for chunk_size in [1, 8192] {
            let mut collector = LogCollector::new();
            for chunk in input.chunks(chunk_size) {
                collector.feed(chunk);
            }
            assert_eq!(collector.finish(), expected, "chunk size {chunk_size}");
        }
        assert!(!expected.0.contains("SYNTHETIC_SPLIT_PREFIX_SECRET"));
    }

    #[test]
    fn collector_redacts_retained_prefix_when_end_is_in_an_oversized_line() {
        let mut input = b"SYNTHETIC_OVERSIZED_PREFIX_SECRET\n".to_vec();
        input.extend_from_slice(&vec![b'x'; PROVIDER_LOG_MAX_BYTES]);
        input.extend_from_slice(b"-----END PRIVATE KEY-----\n");
        input.extend_from_slice(b"after\n");

        let (text, truncated) = collect_log(input.as_slice()).unwrap();
        assert!(truncated);
        assert!(!text.contains("SYNTHETIC_OVERSIZED_PREFIX_SECRET"));
        assert!(text.starts_with(thegn_core::ci_log::REDACTION_MARKER));
        assert!(text.ends_with("after\n"));
    }

    #[test]
    fn collector_redacts_retained_prefix_after_an_invalid_utf8_line() {
        let mut input = b"SYNTHETIC_INVALID_PREFIX_SECRET\n".to_vec();
        input.extend_from_slice(b"\xff\xfe\n-----END PRIVATE KEY-----\nafter\n");

        let (text, truncated) = collect_log(input.as_slice()).unwrap();
        assert!(truncated);
        assert!(!text.contains("SYNTHETIC_INVALID_PREFIX_SECRET"));
        assert!(!text.contains('\u{fffd}'));
        assert!(text.ends_with("after\n"));
    }

    #[test]
    fn collector_invalid_utf8_line_with_unmatched_end_redacts_retained_key_body() {
        let marker = thegn_core::ci_log::REDACTION_MARKER;
        let input = b"SYNTHETIC_KEY_BODY\n\xff-----END PRIVATE KEY-----\nafter\n";

        let (text, truncated) = collect_log(input.as_slice()).unwrap();
        assert_eq!(text, format!("{marker}\nafter\n"));
        assert!(truncated);
        assert!(!text.contains("SYNTHETIC_KEY_BODY"));
        assert!(!text.contains('\u{fffd}'));
    }

    #[test]
    fn collector_invalid_utf8_final_line_with_unmatched_end_redacts_retained_key_body() {
        let marker = thegn_core::ci_log::REDACTION_MARKER;
        let input = b"SYNTHETIC_KEY_BODY\n\xff-----END PRIVATE KEY-----";

        let (text, truncated) = collect_log(input.as_slice()).unwrap();
        assert_eq!(text, format!("{marker}\n"));
        assert!(truncated);
        assert!(!text.contains("SYNTHETIC_KEY_BODY"));
    }

    #[test]
    fn collector_redacts_all_retained_lines_after_prefix_eviction() {
        let mut input = String::from("SYNTHETIC_EVICTED_BODY\n");
        for line in 0..PROVIDER_LOG_MAX_LINES {
            writeln!(input, "ordinary {line}").expect("writing to String cannot fail");
        }
        input.push_str("-----END PRIVATE KEY-----\n");

        let (text, truncated) = collect_log(input.as_bytes()).unwrap();
        let marker = thegn_core::ci_log::REDACTION_MARKER;
        assert!(truncated);
        assert!(!text.contains("SYNTHETIC_EVICTED_BODY"));
        assert!(!text.contains("ordinary "));
        assert!(text.lines().all(|line| line == marker));
        assert_eq!(text.lines().count(), PROVIDER_LOG_MAX_LINES);
    }

    #[test]
    fn collector_bounds_retained_lines_and_unterminated_line_buffer() {
        let mut collector = LogCollector::new();
        let mut line = vec![b'x'; 1023];
        line.push(b'\n');
        let lines = line.repeat(16 * 1024);
        collector.feed(&lines);
        assert!(collector.lines.len() <= PROVIDER_LOG_MAX_LINES);
        assert!(collector.kept_bytes <= PROVIDER_LOG_MAX_BYTES);
        collector.feed(&b"x\n".repeat(PROVIDER_LOG_MAX_LINES * 2));
        assert!(collector.lines.len() <= PROVIDER_LOG_MAX_LINES);
        assert!(collector.kept_bytes <= PROVIDER_LOG_MAX_BYTES);

        let unterminated = vec![b'y'; PROVIDER_LOG_MAX_BYTES * 2];
        collector.feed(&unterminated);
        assert!(collector.lines.len() <= PROVIDER_LOG_MAX_LINES);
        assert!(collector.kept_bytes <= PROVIDER_LOG_MAX_BYTES);
        assert!(collector.line.len() <= PROVIDER_LOG_MAX_BYTES);
        assert!(collector.line.capacity() <= PROVIDER_LOG_MAX_BYTES);
    }

    #[test]
    fn oversized_prefixed_pem_begin_still_latches_redaction_state() {
        let mut input = vec![b'x'; PROVIDER_LOG_MAX_BYTES + 32];
        input.extend_from_slice(b"build\tstep\t2024-01-01T00:00:00Z -----BEGIN PRIVATE KEY-----\n");
        input.extend_from_slice(b"SYNTHETIC_OVERSIZED_KEY_BODY\n");
        input.extend_from_slice(b"-----END PRIVATE KEY-----\nafter\n");
        let (text, truncated) = collect_log(input.as_slice()).unwrap();
        assert!(truncated);
        assert!(!text.contains("SYNTHETIC_OVERSIZED_KEY_BODY"));
        assert!(text.contains("after"));
    }

    #[test]
    fn oversized_line_keeps_the_last_pem_marker_state() {
        let mut input = vec![b'x'; PROVIDER_LOG_MAX_BYTES + 32];
        input.extend_from_slice(b"-----END A----- -----BEGIN B-----\n");
        input.extend_from_slice(b"SYNTHETIC_KEY_AFTER_BEGIN\n");
        input.extend_from_slice(b"-----END B-----\nafter\n");
        let (text, truncated) = collect_log(input.as_slice()).unwrap();
        assert!(truncated);
        assert!(!text.contains("SYNTHETIC_KEY_AFTER_BEGIN"));
        assert!(text.contains("after"));
    }

    #[test]
    fn collector_drops_an_invalid_utf8_line_and_flags_the_tail_truncated() {
        let mut input = b"before\n".to_vec();
        input.extend_from_slice(&[0xff, 0xfe]);
        input.extend_from_slice(b" SYNTHETIC_BAD_LINE\nafter\n");
        let (text, truncated) = collect_log(input.as_slice()).unwrap();

        assert_eq!(text, "before\nafter\n");
        assert!(truncated);
    }

    #[test]
    fn collector_keeps_crlf_and_redacts_a_crlf_framed_pem_block() {
        let input = "-----BEGIN PRIVATE KEY-----\r\nSYNTHETIC_CRLF_BODY\r\n-----END PRIVATE KEY-----\r\nafter\r\n";
        let (text, truncated) = collect_log(input.as_bytes()).unwrap();

        assert!(!text.contains("SYNTHETIC_CRLF_BODY"));
        assert!(text.ends_with("after\r\n"));
        assert!(text.contains("***redacted***\r\n"));
        assert!(!truncated);
    }

    #[test]
    fn collector_redacts_an_unterminated_final_line_inside_a_pem_block() {
        let input = "ordinary\n-----BEGIN PRIVATE KEY-----\nSYNTHETIC_UNTERMINATED_BODY";
        let (text, _) = collect_log(input.as_bytes()).unwrap();

        assert!(!text.contains("SYNTHETIC_UNTERMINATED_BODY"));
        assert!(text.starts_with("ordinary\n"));
    }

    #[test]
    fn remote_host_to_system() {
        assert_eq!(
            system_from_remote_host("git@github.com:o/r.git"),
            Some(CiSystem::GithubActions)
        );
        assert_eq!(
            system_from_remote_host("https://gitlab.com/g/s/r.git"),
            Some(CiSystem::GitlabCi)
        );
        assert_eq!(
            system_from_remote_host("https://example.test/github.com/g/r.git"),
            None
        );
        assert_eq!(
            system_from_remote_host("https://github.com.evil.test/g/r.git"),
            None
        );
        assert_eq!(system_from_remote_host("git@bitbucket.org:o/r.git"), None);
    }

    #[test]
    fn gitlab_path_parsing() {
        assert_eq!(
            gitlab_project_path("git@gitlab.com:group/sub/repo.git").as_deref(),
            Some("group/sub/repo")
        );
        assert_eq!(
            gitlab_project_path("https://gitlab.example.com/group/repo").as_deref(),
            Some("group/repo")
        );
        assert_eq!(
            gitlab_project_path("ssh://git@gitlab.example.com:2222/group/repo.git").as_deref(),
            Some("group/repo")
        );
        let remote = parse_gitlab_remote("https://gitlab.example.com:8443/group/sub/repo.git")
            .expect("parsed GitLab authority and project");
        assert_eq!(remote.host, "gitlab.example.com:8443");
        assert_eq!(remote.project, "group/sub/repo");
        // single-segment (no group) → None (GitLab projects always have a group)
        assert_eq!(gitlab_project_path("https://gitlab.com/repo.git"), None);
        for invalid in [
            "https://gitlab.com/group/repo?next=other",
            "https://gitlab.com/group/repo#fragment",
            "https://user@gitlab.com/group/repo",
            "https://user:token@gitlab.com/group/repo",
            "https://gitlab.com/group%2Frepo/sub",
            "https://gitlab.com/group\\repo",
            // URL parsing normalizes these dot segments unless the raw path is
            // checked before parsing; remotes must not silently retarget.
            "https://gitlab.com/../group/repo",
            "https://gitlab.com/%2e%2e/group/repo",
            "git@gitlab.com:group/../repo.git",
            "git@gitlab.com:group//repo.git",
            "git@gitlab.com:group/repo#fragment",
        ] {
            assert_eq!(gitlab_project_path(invalid), None, "{invalid:?}");
        }
    }

    #[test]
    fn parsed_authority_matrix() {
        let cases = [
            (
                "ssh://git@gitlab.example.com:2222/group/repo.git",
                Some(("gitlab.example.com", "group/repo")),
            ),
            (
                "ssh://git@github.com:22/o/r.git",
                Some(("github.com", "o/r")),
            ),
            (
                "https://gitlab.example.com:8443/g/s/r.git",
                Some(("gitlab.example.com:8443", "g/s/r")),
            ),
            (
                "git@GitLab.COM:Group/Sub/Repo.git",
                Some(("gitlab.com", "Group/Sub/Repo")),
            ),
            (
                "https://gitlab.com/a/b/c/d/repo",
                Some(("gitlab.com", "a/b/c/d/repo")),
            ),
            ("https://token@gitlab.com/g/r", None),
            ("ssh://alice@gitlab.com/g/r", None),
            ("deploy:pw@gitlab.com:g/r", None),
            (
                "https://gitlab.com.evil.test/g/r",
                Some(("gitlab.com.evil.test", "g/r")),
            ),
            (
                "https://evil.test/gitlab.com/g/r",
                Some(("evil.test", "gitlab.com/g/r")),
            ),
            ("https://gitlab.com@evil.test/g/r", None),
            ("gitlab.com:/g/r", None),
            ("https://gitlab.com/g/r/", None),
            ("https://gitlab.com/g%2Fr", None),
            ("file:///srv/g/r.git", None),
            ("git://gitlab.com/g/r", None),
        ];

        for (raw, expected) in cases {
            let parsed = parse_gitlab_remote(raw);
            let actual = parsed
                .as_ref()
                .map(|remote| (remote.host.as_str(), remote.project.as_str()));
            assert_eq!(actual, expected, "{raw:?}");
        }

        assert_eq!(
            system_from_remote_host("ssh://git@github.com:22/o/r.git"),
            Some(CiSystem::GithubActions)
        );
        assert_eq!(
            system_from_remote_host("https://gitlab.com.evil.test/g/r"),
            None
        );
        assert_eq!(
            system_from_remote_host("https://evil.test/gitlab.com/g/r"),
            None
        );

        for (raw, expected) in [
            ("https://evil.example/github.com/owner/repo", None),
            ("https://user:password@github.com/owner/repo", None),
            ("https://github.com/owner/team/repo", None),
            ("https://ghe.example.test:8443/owner/repo", None),
            ("ssh://git@ghe.example.test:2222/owner/repo", None),
            (
                "https://github.com:443/owner/repo",
                Some(CiSystem::GithubActions),
            ),
            ("https://github.com@evil.example/owner/repo", None),
        ] {
            assert_eq!(system_from_remote_host(raw), expected, "{raw:?}");
        }
        assert!(parse_github_remote("https://ghe.example.test:8443/owner/repo").is_some());
    }

    #[test]
    fn gitlab_remote_errors_never_echo_credentials_or_remote_text() {
        let secret_remote = "https://user:fixture-token@gitlab.example.test/group/repo";
        let error = parse_gitlab_remote_checked(secret_remote)
            .unwrap_err()
            .to_string();
        assert!(!error.contains("fixture-token"));
        assert!(!error.contains("user"));
        assert_eq!(error, "invalid GitLab remote authority or project path");
    }

    #[test]
    fn gitlab_operation_takes_one_remote_snapshot_for_host_and_project() {
        let mut reads = 0;
        let remote = snapshot_gitlab_remote(|| {
            reads += 1;
            Some("https://gitlab.example.test/group/repo".into())
        })
        .unwrap();
        assert_eq!(reads, 1);

        let endpoint =
            gitlab_pipelines_endpoint(&GitlabCi::project_seg(&remote), None, 10).unwrap();
        let client = GitlabCi {
            credential: GitlabCredential::Configured {
                token: "fixture-token".into(),
                explicit: true,
            },
            host: None,
            ..GitlabCi::default()
        };
        let loc = GitLoc::for_worktree(std::path::Path::new("."));
        let command = client.command(&loc, &remote, &["api", &endpoint]).unwrap();
        assert_eq!(endpoint, "projects/group%2Frepo/pipelines?per_page=10");
        assert_eq!(
            command
                .get_envs()
                .find(|(key, _)| *key == std::ffi::OsStr::new("GITLAB_HOST"))
                .and_then(|(_, value)| value)
                .map(|value| value.to_string_lossy().into_owned())
                .as_deref(),
            Some("gitlab.example.test")
        );
    }

    #[test]
    fn ci_ids_have_one_bounded_canonical_spelling() {
        for valid in ["1", "9", "12345678901234567890"] {
            assert_eq!(validate_ci_id(valid), Ok(valid));
        }
        for invalid in [
            "",
            "0",
            "01",
            "+1",
            "-1",
            " 1",
            "1 ",
            "1.0",
            "1e5",
            "1/2",
            "1..2",
            "1%2f3",
            "1#x",
            "1\n",
            "1\t",
            "--help",
            "18446744073709551616",
            "123456789012345678901",
        ] {
            let err = validate_ci_id(invalid).unwrap_err();
            // The message quotes the input with `{:?}`, which ESCAPES control
            // characters — deliberately, so a rejected id carrying a newline or a
            // tab cannot inject them into a log line or a terminal. So assert the
            // escaped spelling; asserting the raw bytes would demand the unsafe
            // behaviour for the `"1\n"` and `"1\t"` cases.
            assert!(
                err.to_string().contains(&format!("{invalid:?}")),
                "{invalid:?}: {err}"
            );
        }
    }

    #[test]
    fn provider_json_ids_are_numeric_and_bad_list_rows_are_counted() {
        let payload = r#"[
          {"databaseId":1,"status":"completed","workflowName":"CI"},
          {"databaseId":"2","status":"completed"},
          {"databaseId":1.0,"status":"completed"},
          {"databaseId":-1,"status":"completed"},
          {"databaseId":18446744073709551616,"status":"completed"}
        ]"#;
        let (runs, discarded) = parse_gh_runs_with_discarded(payload).unwrap();
        assert_eq!(
            runs.iter().map(|run| run.id.as_str()).collect::<Vec<_>>(),
            ["1"]
        );
        assert_eq!(discarded, 4);

        let jobs = r#"[{"id":7,"status":"success"},{"id":"8"},{"id":1e5}]"#;
        let (jobs, discarded) = parse_gitlab_jobs_with_discarded(jobs).unwrap();
        assert_eq!(
            jobs.iter().map(|job| job.id.as_str()).collect::<Vec<_>>(),
            ["7"]
        );
        assert_eq!(discarded, 2);
        let rows: serde_json::Value =
            serde_json::from_str(r#"[{"databaseId":7,"status":"completed","steps":[]},{"databaseId":"8"},{"databaseId":1e5}]"#)
                .unwrap();
        let (parsed, discarded) = gh_jobs_with_discarded(Some(&rows));
        assert_eq!(parsed.len(), 1);
        assert_eq!(discarded, 2);
    }

    #[test]
    fn unknown_gitlab_status_is_retained_with_pending_fallback() {
        let (runs, discarded) =
            parse_gitlab_pipelines_with_discarded(r#"[{"id":9,"status":"future_status"}]"#)
                .unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].state, CiState::Pending);
        assert_eq!(discarded, 0);
    }

    #[test]
    fn unknown_github_run_and_job_states_are_kept() {
        let (runs, discarded) = parse_gh_runs_with_discarded(
            r#"[{"databaseId":9,"workflowName":"CI","status":"future_state","conclusion":"future_result"}]"#,
        )
        .unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].state, CiState::Fail);
        assert_eq!(discarded, 0);
        let (jobs, discarded) = gh_jobs_with_discarded(Some(&serde_json::json!([
            {"databaseId": 10, "name": "job", "status": "future_state", "steps": []}
        ])));
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].state, CiState::Pending);
        assert_eq!(discarded, 0);
    }

    #[test]
    fn gh_run_detail_parses_the_attempt() {
        let detail = parse_gh_run_detail(
            r#"{"databaseId":5,"workflowName":"CI","status":"completed","conclusion":"failure","attempt":3,"jobs":[]}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(detail.attempt, Some(3));
        let zero = parse_gh_run_detail(
            r#"{"databaseId":5,"workflowName":"CI","status":"completed","conclusion":"failure","attempt":0,"jobs":[]}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(zero.attempt, None);
        let missing = parse_gh_run_detail(
            r#"{"databaseId":5,"workflowName":"CI","status":"completed","conclusion":"failure","jobs":[]}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(missing.attempt, None);
        let (runs, discarded) = parse_gh_runs_with_discarded(
            r#"[{"databaseId":5,"workflowName":"CI","status":"completed","conclusion":"failure"}]"#,
        )
        .unwrap();
        assert_eq!(discarded, 0);
        assert_eq!(runs[0].attempt, None);
    }

    #[test]
    fn gitlab_pipeline_has_no_attempt() {
        let (runs, discarded) =
            parse_gitlab_pipelines_with_discarded(r#"[{"id":9,"status":"success"}]"#).unwrap();
        assert_eq!(discarded, 0);
        assert_eq!(runs[0].attempt, None);
    }

    #[test]
    fn gitlab_detail_paginates_and_marks_incomplete_or_shifted_pages() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let glab = bin.join("glab");
        std::fs::write(
            &glab,
            r##"#!/bin/sh
endpoint=
for arg in "$@"; do endpoint=$arg; done
case "$endpoint" in
  *"/pipelines/123/jobs?"*|*"/pipelines/124/jobs?"*|*"/pipelines/125/jobs?"*|*"/pipelines/126/jobs?"*|*"/pipelines/127/jobs?"*)
    case "$endpoint" in *pipelines/123/jobs?*) run=123 ;; *pipelines/124/jobs?*) run=124 ;; *pipelines/125/jobs?*) run=125 ;; *pipelines/126/jobs?*) run=126 ;; *) run=127 ;; esac
    page=${endpoint##*page=}
    if [ "$run" = 126 ]; then printf '{}\n'; exit 0; fi
    if [ "$page" = 1 ] || [ "$run" = 125 ]; then
      printf '['
      i=1
      base=$(( (page - 1) * 100 ))
      if [ "$run" = 127 ]; then page_rows=5001; else page_rows=100; fi
      while [ "$i" -le "$page_rows" ]; do
        [ "$i" -gt 1 ] && printf ','
        id=$((base + i))
        printf '{"id":%s,"name":"job-%s","status":"success"}' "$id" "$id"
        i=$((i + 1))
      done
      printf ']\n'
    elif [ "$run" = 123 ]; then
      printf '[{"id":101,"name":"last","status":"failed"}]\n'
    elif [ "$run" = 124 ]; then
      printf '[{"id":1,"name":"duplicate","status":"success"}]\n'
    else
      printf '[]\n'
    fi ;;
  *"/pipelines/"*)
    run=${endpoint##*/}
    printf '{"id":%s,"status":"success"}\n' "$run" ;;
  *) printf '[]\n' ;;
esac
"##,
        )
        .unwrap();
        if thegn_core::fsperm::make_executable_for_test(&glab).is_err() {
            return;
        }
        let loc = GitLoc::Local(temp.path().to_path_buf());
        for args in [
            vec!["init", "-q"],
            vec![
                "remote",
                "add",
                "origin",
                "https://gitlab.com/group/repo.git",
            ],
        ] {
            assert!(
                thegn_core::util::git_cmd(temp.path())
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _env = thegn_core::testenv::EnvGuard::mutate_pairs(&[("PATH", Some(&path))]);
        let client = GitlabCi::default();
        let detail = client.run_detail(&loc, "123").unwrap();
        assert_eq!(detail.run.jobs.len(), 101);
        assert_eq!(detail.run.jobs[100].state, CiState::Fail);
        assert!(detail.is_complete());
        // Page two repeats job 1 (the list shifted while paging): the jobs
        // still show, marked incomplete, instead of failing the detail.
        let shifted = client.run_detail(&loc, "124").unwrap();
        assert_eq!(shifted.run.jobs.len(), 100);
        assert_eq!(shifted.incomplete, Some(CiDetailIncomplete::ShiftedPages));
        let partial = client.run_detail(&loc, "125").unwrap();
        assert_eq!(partial.run.jobs.len(), 5_000);
        assert_eq!(
            partial.incomplete,
            Some(CiDetailIncomplete::PageBudget { pages: 50 })
        );
        assert!(!partial.is_complete());
        let row_limited = client.run_detail(&loc, "127").unwrap();
        assert_eq!(
            row_limited.run.jobs.len() + row_limited.discarded_jobs,
            5_000
        );
        assert_eq!(
            row_limited.incomplete,
            Some(CiDetailIncomplete::RowBudget { rows: 5_000 })
        );
        assert!(
            client
                .run_detail(&loc, "126")
                .unwrap_err()
                .to_string()
                .contains("invalid GitLab jobs response")
        );
    }

    #[test]
    fn gitlab_detail_incomplete_reason_names_the_budget() {
        assert!(
            CiDetailIncomplete::PageBudget { pages: 50 }
                .reason()
                .contains("50 pages (page budget)")
        );
        assert!(
            CiDetailIncomplete::RowBudget { rows: 5_000 }
                .reason()
                .contains("5000 rows (row budget)")
        );
        assert!(
            CiDetailIncomplete::ByteBudget { bytes: 4_194_304 }
                .reason()
                .contains("(byte budget)")
        );
        assert_eq!(
            CiDetailIncomplete::Deadline {
                budget: Duration::from_secs(60)
            }
            .reason(),
            "job list stopped after 60 seconds (time budget)"
        );
    }

    fn gitlab_jobs_json(ids: std::ops::RangeInclusive<u64>) -> String {
        let rows: Vec<_> = ids
            .map(|id| serde_json::json!({"id": id, "name": format!("job-{id}"), "status": "success"}))
            .collect();
        serde_json::to_string(&rows).unwrap()
    }

    #[test]
    fn gitlab_detail_deadline_cut_after_page_one_returns_typed_partial() {
        let (jobs, _, incomplete) =
            collect_gitlab_jobs(usize::MAX, GITLAB_DETAIL_DEADLINE, |page, _| match page {
                1 => Ok(GitlabJobPage::Body(gitlab_jobs_json(1..=100))),
                2 => Ok(GitlabJobPage::OverDeadline),
                _ => panic!("unexpected page {page}"),
            })
            .unwrap();

        assert_eq!(jobs.len(), 100);
        assert_eq!(
            incomplete,
            Some(CiDetailIncomplete::Deadline {
                budget: GITLAB_DETAIL_DEADLINE
            })
        );
        assert!(
            !CiRunDetail {
                run: CiRun::default(),
                discarded_jobs: 0,
                incomplete,
            }
            .is_complete()
        );
    }

    #[test]
    fn gitlab_detail_deadline_on_first_page_is_an_error() {
        let result = collect_gitlab_jobs(usize::MAX, GITLAB_DETAIL_DEADLINE, |_page, _| {
            Ok(GitlabJobPage::OverDeadline)
        });

        assert!(matches!(
            result,
            Err(CiError::Other(message)) if message == "CI provider command timed out"
        ));
    }

    #[test]
    fn clip_timeout_none_is_base() {
        let now = Instant::now();
        assert_eq!(
            clip_timeout(CI_CLI_TIMEOUT, None, now).unwrap(),
            CI_CLI_TIMEOUT
        );
    }

    #[test]
    fn clip_timeout_clips_to_remaining() {
        let now = Instant::now();
        let near = now + Duration::from_secs(5);
        assert_eq!(
            clip_timeout(CI_CLI_TIMEOUT, Some(near), now).unwrap(),
            Duration::from_secs(5)
        );
        let far = now + Duration::from_secs(600);
        assert_eq!(
            clip_timeout(CI_LOG_TIMEOUT, Some(far), now).unwrap(),
            CI_LOG_TIMEOUT
        );
    }

    #[test]
    fn clip_timeout_spent_is_an_error() {
        let deadline = Instant::now();
        let later = deadline + Duration::from_millis(1);
        for now in [deadline, later] {
            match clip_timeout(CI_CLI_TIMEOUT, Some(deadline), now) {
                Err(CiError::Other(message)) => {
                    assert_eq!(message, "CI operation deadline reached");
                }
                other => panic!("expected the deadline error, got {other:?}"),
            }
        }
    }

    #[test]
    fn run_cli_timeout_is_clipped_to_the_operation_deadline() {
        // A spent operation deadline fails every provider call before it
        // spawns: the error is the deadline's, not gh's (absent, timed out,
        // or a provider failure would each read differently).
        let client = GithubCi {
            remote: Some(parse_github_remote("https://github.com/owner/repo.git").unwrap()),
            cancel: Arc::new(AtomicBool::new(false)),
            deadline: Some(Instant::now()),
        };
        let loc = GitLoc::Local(std::path::PathBuf::from("/nonexistent/thegn-ci-deadline"));
        let errors = [
            client.run_detail(&loc, "123").map(|_| ()).unwrap_err(),
            client.logs(&loc, "123", "456").map(|_| ()).unwrap_err(),
            client.workflows(&loc).map(|_| ()).unwrap_err(),
            client.cancel(&loc, "123").unwrap_err(),
        ];
        for error in errors {
            assert!(
                matches!(&error, CiError::Other(message) if message == "CI operation deadline reached"),
                "{error:?}"
            );
        }
    }

    #[test]
    fn gitlab_page_timeout_clips_to_the_deadline() {
        assert_eq!(gitlab_page_timeout(Duration::ZERO), None);
        assert_eq!(
            gitlab_page_timeout(Duration::from_secs(10)),
            Some((Duration::from_secs(10), true))
        );
        assert_eq!(
            gitlab_page_timeout(Duration::from_secs(120)),
            Some((CI_CLI_TIMEOUT, false))
        );
        assert_eq!(
            gitlab_page_timeout(CI_CLI_TIMEOUT),
            Some((CI_CLI_TIMEOUT, false))
        );
    }

    #[test]
    fn gitlab_page_timeout_clipped_timeout_is_a_deadline_partial() {
        use crate::issue::gh_run::RunError;

        assert!(matches!(
            gitlab_page_result(Err(RunError::Timeout), true, &[]),
            Ok(GitlabJobPage::OverDeadline)
        ));
        assert!(matches!(
            gitlab_page_result(Err(RunError::Timeout), false, &[]),
            Err(CiError::Other(message)) if message == "CI provider command timed out"
        ));
        assert!(matches!(
            gitlab_page_result(Err(RunError::Truncated), false, &[]),
            Ok(GitlabJobPage::OverBudget)
        ));
        assert!(matches!(
            gitlab_page_result(Ok("[]".to_owned()), false, &[]),
            Ok(GitlabJobPage::Body(body)) if body == "[]"
        ));
    }

    #[test]
    fn gitlab_detail_byte_budget_returns_typed_partial_prefix() {
        let max_bytes = 4 * 1024 * 1024;
        let page_one = gitlab_jobs_json(1..=100);
        let (jobs, _, incomplete) = collect_gitlab_jobs(
            max_bytes,
            GITLAB_DETAIL_DEADLINE,
            |page, _remaining| match page {
                1 => Ok(GitlabJobPage::Body(page_one.clone())),
                2 => Ok(GitlabJobPage::OverBudget),
                _ => panic!("unexpected page {page}"),
            },
        )
        .unwrap();

        assert_eq!(jobs.len(), 100);
        assert_eq!(
            incomplete,
            Some(CiDetailIncomplete::ByteBudget { bytes: max_bytes })
        );
        assert!(
            !CiRunDetail {
                run: CiRun::default(),
                discarded_jobs: 0,
                incomplete,
            }
            .is_complete()
        );
    }

    #[test]
    fn gitlab_detail_spent_byte_budget_stops_before_next_page() {
        let page_one = gitlab_jobs_json(1..=100);
        let max_bytes = page_one.len();
        let mut calls = 0usize;
        let (jobs, _, incomplete) =
            collect_gitlab_jobs(max_bytes, GITLAB_DETAIL_DEADLINE, |page, remaining| {
                calls += 1;
                assert_eq!(page, 1);
                assert_eq!(remaining, max_bytes);
                Ok(GitlabJobPage::Body(page_one.clone()))
            })
            .unwrap();

        assert_eq!(calls, 1);
        assert_eq!(jobs.len(), 100);
        assert_eq!(
            incomplete,
            Some(CiDetailIncomplete::ByteBudget { bytes: max_bytes })
        );
    }

    #[test]
    fn gitlab_detail_first_page_over_byte_budget_is_an_error() {
        let result = collect_gitlab_jobs(1, GITLAB_DETAIL_DEADLINE, |_page, _remaining| {
            Ok(GitlabJobPage::OverBudget)
        });
        assert!(matches!(
            result,
            Err(CiError::TooLarge(message)) if message == "provider output byte budget exhausted"
        ));
    }

    // Positive control: page failures already fail closed; pin that no partial
    // detail is returned when a later page cannot be fetched.
    #[test]
    fn gitlab_detail_page_two_fetch_error_fails_the_whole_detail() {
        let page_one = gitlab_jobs_json(1..=100);
        let result =
            collect_gitlab_jobs(
                usize::MAX,
                GITLAB_DETAIL_DEADLINE,
                |page, _remaining| match page {
                    1 => Ok(GitlabJobPage::Body(page_one.clone())),
                    2 => Err(CiError::Other("boom".into())),
                    _ => panic!("unexpected page {page}"),
                },
            );

        assert!(matches!(result, Err(CiError::Other(message)) if message == "boom"));
    }

    // Positive control: later-page decode failures already fail closed; pin
    // that no partial detail claims completeness after page one succeeded.
    #[test]
    fn gitlab_detail_page_two_decode_error_fails_the_whole_detail() {
        let page_one = gitlab_jobs_json(1..=100);
        let result =
            collect_gitlab_jobs(
                usize::MAX,
                GITLAB_DETAIL_DEADLINE,
                |page, _remaining| match page {
                    1 => Ok(GitlabJobPage::Body(page_one.clone())),
                    2 => Ok(GitlabJobPage::Body("{not json".into())),
                    _ => panic!("unexpected page {page}"),
                },
            );

        assert!(matches!(result, Err(CiError::Malformed(_))));
    }

    #[test]
    fn gitlab_detail_collector_keeps_page_and_row_rules() {
        let (jobs, _, page_incomplete) =
            collect_gitlab_jobs(usize::MAX, GITLAB_DETAIL_DEADLINE, |page, _remaining| {
                let first_id = ((page - 1) * GITLAB_JOBS_PAGE_SIZE + 1) as u64;
                Ok(GitlabJobPage::Body(gitlab_jobs_json(
                    first_id..=first_id + (GITLAB_JOBS_PAGE_SIZE as u64 - 1),
                )))
            })
            .unwrap();
        assert_eq!(jobs.len(), GITLAB_JOBS_MAX_ROWS);
        assert_eq!(
            page_incomplete,
            Some(CiDetailIncomplete::PageBudget {
                pages: GITLAB_JOBS_MAX_PAGES
            })
        );

        let (row_jobs, discarded, row_incomplete) =
            collect_gitlab_jobs(usize::MAX, GITLAB_DETAIL_DEADLINE, |_page, _remaining| {
                Ok(GitlabJobPage::Body(gitlab_jobs_json(
                    1..=(GITLAB_JOBS_MAX_ROWS as u64 + 1),
                )))
            })
            .unwrap();
        assert_eq!(row_jobs.len() + discarded, GITLAB_JOBS_MAX_ROWS);
        assert_eq!(
            row_incomplete,
            Some(CiDetailIncomplete::RowBudget {
                rows: GITLAB_JOBS_MAX_ROWS
            })
        );
    }

    // THE-3332: an offset-paged list that shifts mid-listing repeats an id on
    // a later page; skip it and mark the detail incomplete instead of failing.
    #[test]
    fn gitlab_detail_later_page_duplicate_is_skipped_and_marked_shifted() {
        let (jobs, discarded, incomplete) =
            collect_gitlab_jobs(usize::MAX, GITLAB_DETAIL_DEADLINE, |page, _remaining| {
                let body = match page {
                    1 => gitlab_jobs_json(1..=100),
                    2 => gitlab_jobs_json(100..=102),
                    _ => panic!("unexpected page {page}"),
                };
                Ok(GitlabJobPage::Body(body))
            })
            .unwrap();
        let ids: Vec<_> = jobs.iter().map(|job| job.id.as_str()).collect();
        assert_eq!(jobs.len(), 102);
        assert_eq!(ids.iter().filter(|id| **id == "100").count(), 1);
        assert_eq!(ids[100..], ["101", "102"]);
        assert_eq!(discarded, 0);
        assert_eq!(incomplete, Some(CiDetailIncomplete::ShiftedPages));
        assert!(
            CiDetailIncomplete::ShiftedPages
                .reason()
                .contains("pages shifted")
        );
    }

    #[test]
    fn gitlab_detail_duplicate_within_one_page_is_malformed() {
        let result = collect_gitlab_jobs(usize::MAX, GITLAB_DETAIL_DEADLINE, |_page, _| {
            Ok(GitlabJobPage::Body(
                r#"[{"id":1,"name":"a","status":"success"},{"id":1,"name":"b","status":"success"}]"#
                    .into(),
            ))
        });
        assert!(matches!(
            result,
            Err(CiError::Other(message)) if message.contains("duplicate GitLab job id")
        ));
    }

    // THE-3332: a shorter operation deadline clips the job pages; the reason
    // must name that budget, not the 60-second detail deadline.
    #[test]
    fn gitlab_detail_deadline_reports_the_effective_budget_and_reason() {
        for (budget, display) in [
            (Duration::from_secs(7), "7 seconds"),
            (Duration::from_millis(2_500), "2.5 seconds"),
            (Duration::from_millis(1), "0.001 seconds"),
            (Duration::from_millis(59_500), "59.5 seconds"),
        ] {
            let (_, _, incomplete) =
                collect_gitlab_jobs(usize::MAX, budget, |page, _| match page {
                    1 => Ok(GitlabJobPage::Body(gitlab_jobs_json(1..=100))),
                    _ => Ok(GitlabJobPage::OverDeadline),
                })
                .unwrap();
            assert_eq!(incomplete, Some(CiDetailIncomplete::Deadline { budget }));
            assert_eq!(
                incomplete.unwrap().reason(),
                format!("job list stopped after {display} (time budget)")
            );
        }
    }

    // Repeated ids still consume rows sent by the provider; they are neither
    // displayed twice nor counted as malformed rows, and must stop pagination.
    #[test]
    fn gitlab_detail_shifted_duplicate_rows_count_toward_row_budget() {
        let mut requested_pages = Vec::new();
        let (jobs, discarded, incomplete) =
            collect_gitlab_jobs(usize::MAX, GITLAB_DETAIL_DEADLINE, |page, _| {
                requested_pages.push(page);
                let body = match page {
                    1 => gitlab_jobs_json(1..=100),
                    2 => gitlab_jobs_json(100..=5_000),
                    _ => panic!("unexpected page {page}"),
                };
                Ok(GitlabJobPage::Body(body))
            })
            .unwrap();

        assert_eq!(requested_pages, [1, 2]);
        assert_eq!(jobs.len(), GITLAB_JOBS_MAX_ROWS);
        assert_eq!(discarded, 0);
        assert_eq!(
            incomplete,
            Some(CiDetailIncomplete::RowBudget {
                rows: GITLAB_JOBS_MAX_ROWS
            })
        );
    }

    // THE-3332: job pages are CI subprocesses too; without process-tree
    // supervision the page must be refused before anything is spawned.
    #[test]
    fn gitlab_job_page_requires_process_tree_supervision() {
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("spawned");
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg("touch spawned; printf '[]'")
            .current_dir(temp.path());
        let result = fetch_gitlab_jobs_page(
            false,
            cmd,
            crate::issue::gh_run::Limits {
                timeout: Duration::from_secs(5),
                max_stdout: 1024,
                max_stderr: 1024,
            },
            false,
            &AtomicBool::new(false),
        );
        assert!(matches!(result, Err(CiError::Unsupported(_))));
        assert!(!marker.exists());
    }

    #[test]
    fn workflow_argv_and_gitlab_query_preserve_target_identity() {
        let inputs = vec![("environment".into(), "staging".into())];
        assert_eq!(
            github_workflow_argv("Release candidate (manual).yml", &inputs).unwrap(),
            [
                "workflow",
                "run",
                "-f",
                "environment=staging",
                "--",
                "Release candidate (manual).yml"
            ]
        );
        for invalid in ["--help", "../workflow.yml", "a//b", "bad\nname"] {
            assert!(validate_workflow_selector(invalid).is_err(), "{invalid:?}");
        }
        assert_eq!(
            gitlab_pipelines_endpoint("group%2Fsub%2Frepo", Some("feature&status=success#x%"), 30)
                .unwrap(),
            "projects/group%2Fsub%2Frepo/pipelines?per_page=30&ref=feature%26status%3Dsuccess%23x%25"
        );
        assert!(gitlab_pipelines_endpoint("group%2Frepo", Some("bad ref"), 30).is_err());
        // Match git-check-ref-format's rule that a ref component cannot start
        // with a dot. This guards validation independently of query encoding.
        for invalid in [".hidden", "feature/.hidden"] {
            assert!(validate_branch_ref(invalid).is_err(), "{invalid:?}");
        }
        for invalid in [
            "feature/..hidden",
            "feature/trailing./part",
            "feature/name.lock",
            "feature/@{upstream}",
            "feature/name\\part",
            "feature/name\u{7f}part",
            "@",
        ] {
            assert!(validate_branch_ref(invalid).is_err(), "{invalid:?}");
        }
        for valid in [
            "feature&status=success",
            "release#candidate",
            "percent%name",
        ] {
            assert_eq!(validate_branch_ref(valid), Ok(valid));
        }
        assert_eq!(
            github_run_detail_argv("123").unwrap(),
            ["run", "view", "--json", GH_DETAIL_FIELDS, "--", "123"]
        );
        assert_eq!(
            github_rerun_argv("123", RerunScope::Failed).unwrap(),
            ["run", "rerun", "--failed", "--", "123"]
        );
        assert_eq!(
            github_cancel_argv("123").unwrap(),
            ["run", "cancel", "--", "123"]
        );
    }

    /// Regression: `gh api` rejects `--repo` ("unknown flag"), so the account
    /// probe always failed and every GitHub cache context resolved to None.
    #[test]
    fn github_api_argv_targets_hostname_not_repo() {
        let remote = parse_github_remote("ssh://git@ghe.example.test:2222/owner/repo.git").unwrap();
        assert_eq!(
            github_targeted_argv(&remote, &["api", "user", "--jq", ".id"]),
            [
                "api",
                "--hostname",
                "ghe.example.test",
                "https://ghe.example.test/api/v3/user",
                "--jq",
                ".id"
            ]
        );
    }

    #[test]
    fn github_api_probe_preserves_https_port_and_matches_repository_authority() {
        for loc in [
            GitLoc::for_worktree(std::path::Path::new(".")),
            GitLoc::Remote {
                ssh: thegn_core::remote::SshTarget::plain("build-host-1".into(), 22, false),
                path: "/workspace".into(),
            },
        ] {
            let remote = parse_github_remote("https://ghe.example.test:8443/owner/repo").unwrap();
            let client = GithubCi {
                remote: Some(remote.clone()),
                cancel: Arc::new(AtomicBool::new(false)),
                deadline: None,
            };
            let command = client
                .command(&loc, &["api", "user", "--jq", ".id"])
                .unwrap();
            let probe = command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            let expected = [
                "api",
                "--hostname",
                "ghe.example.test",
                "https://ghe.example.test:8443/api/v3/user",
                "--jq",
                ".id",
            ];
            if matches!(loc, GitLoc::Local(_)) {
                assert_eq!(probe, expected);
            } else {
                // The SSH wrapper base64-encodes the remote script.
                use base64::Engine as _;
                let wrapped = probe.join(" ");
                let payload = wrapped
                    .split_once("decoded=$(printf %s ")
                    .and_then(|(_, rest)| rest.split_once(' '))
                    .map(|(payload, _)| payload)
                    .unwrap_or_else(|| panic!("fixed SSH wrapper: {wrapped}"));
                let command = String::from_utf8(
                    base64::engine::general_purpose::STANDARD
                        .decode(payload)
                        .expect("decode SSH command"),
                )
                .expect("SSH command is UTF-8");
                assert!(command.contains("ghe.example.test:8443"), "{command}");
                assert!(command.contains("--hostname ghe.example.test"), "{command}");
            }
            let data = github_targeted_argv(&remote, &["run", "list"]);
            assert!(
                data.windows(2)
                    .any(|pair| pair == ["--repo", "ghe.example.test/owner/repo"])
            );
        }

        for raw in [
            "https://www.github.com/owner/repo",
            "https://www.ghe.example.test/owner/repo",
        ] {
            let remote = parse_github_remote(raw).unwrap();
            let probe = github_targeted_argv(&remote, &["api", "user"]);
            let data = github_targeted_argv(&remote, &["run", "list"]);
            let repo_host = data.windows(2).find(|pair| pair[0] == "--repo").unwrap()[1]
                .split('/')
                .next()
                .unwrap();
            assert!(probe.contains(&repo_host.to_string()), "{raw}: {probe:?}");
        }
    }

    #[test]
    fn github_origin_parsing_and_target_argv_preserve_authority() {
        for (raw, host) in [
            ("git@github.com:owner/repo.git", "github.com"),
            (
                "ssh://git@ghe.example.test:2222/owner/repo.git",
                "ghe.example.test",
            ),
            ("https://ghe.example.test/owner/repo", "ghe.example.test"),
        ] {
            let remote = parse_github_remote(raw).expect("valid GitHub origin");
            assert_eq!(remote.host, host);
            assert_eq!(remote.repository, "owner/repo");
            let target = format!("{host}/owner/repo");
            assert_eq!(
                github_targeted_argv(&remote, &["run", "cancel", "--", "123"]),
                [
                    "run".to_string(),
                    "cancel".to_string(),
                    "--repo".to_string(),
                    target,
                    "--".to_string(),
                    "123".to_string()
                ]
            );
        }
        for raw in [
            "https://github.com/owner/group/repo",
            "https://github.com/owner/../repo",
            "https://github.com/owner/repo?other=repo",
            "https://user:token@github.com/owner/repo",
            "https://github.com/owner%2Frepo",
            "https://github.com.evil.test/owner/repo",
        ] {
            assert!(parse_github_remote(raw).is_none(), "{raw:?}");
        }
    }

    /// Regression: only a leading `github.com.` was refused, so a lookalike
    /// with a subdomain in front still became an authenticated `--repo` target.
    #[test]
    fn github_remote_refuses_inner_github_label_lookalikes() {
        for raw in [
            "https://www.github.com.evil.test/owner/repo",
            "git@api.github.com.evil.test:owner/repo.git",
        ] {
            assert!(parse_github_remote(raw).is_none(), "{raw:?}");
        }
        // Enterprise hosts and real GitHub subdomains are still accepted.
        assert!(parse_github_remote("https://ghe.example.test/owner/repo").is_some());
        assert!(parse_github_remote("https://www.github.com/owner/repo").is_some());
    }

    #[test]
    fn github_provider_argv_and_environment_ignore_ambient_target() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let capture = temp.path().join("argv.txt");
        let gh = bin.join("gh");
        std::fs::write(
            &gh,
            r##"#!/bin/sh
printf '%s\t' "$@" >> "$CI_CAPTURE"
printf 'GH_REPO=%s\tGH_HOST=%s\n' "$GH_REPO" "$GH_HOST" >> "$CI_CAPTURE"
case " $* " in
  *" --job "*) printf 'log output\n' ;;
  *" view "*" 124 "*) printf '%s\n' '{"databaseId":124,"workflowName":"CI","status":"completed","jobs":[{"databaseId":456,"status":"completed","steps":[{}]}]}' ;;
  *" view "*) printf '%s\n' '{"databaseId":123,"workflowName":"CI","status":"completed","jobs":[]}' ;;
  *) printf '[]\n' ;;
esac
"##,
        )
        .unwrap();
        // The fake `gh` is a POSIX shell script, so this fixture is Unix-only —
        // but express that through the cross-platform seam and a RUNTIME skip
        // rather than `#[cfg(unix)]`. `ci.rs` is not on
        // `test/platform-cfg-svc-ratchet.txt` and that list is shrink-only, so a
        // platform `#[cfg]` here fails the build; this also keeps the test
        // type-checked on Windows. Same idiom as `thegn_core::github`'s fixture.
        if thegn_core::fsperm::make_executable_for_test(&gh).is_err() {
            return;
        }

        let loc = GitLoc::Local(temp.path().to_path_buf());
        for args in [
            vec!["init", "-q"],
            vec![
                "remote",
                "add",
                "origin",
                "https://github.com/owner/repo.git",
            ],
            vec![
                "config",
                "--local",
                "remote.origin.gh-resolved",
                "ambient/wrong",
            ],
        ] {
            assert!(
                // `git_cmd` scrubs GIT_ENV_VARS; this test can run inside a live
                // thegn worktree whose inherited GIT_DIR would otherwise redirect
                // these commands out of the temp repo.
                thegn_core::util::git_cmd(temp.path())
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }

        let config_dir = temp.path().join("gh-config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let capture_text = capture.to_string_lossy().into_owned();
        let config_text = config_dir.to_string_lossy().into_owned();
        let _env = thegn_core::testenv::EnvGuard::mutate_pairs(&[
            ("PATH", Some(&path)),
            ("GH_REPO", Some("ambient/override")),
            ("GH_HOST", Some("ambient.example.test")),
            ("GH_CONFIG_DIR", Some(&config_text)),
            ("CI_CAPTURE", Some(&capture_text)),
        ]);

        let remote = parse_github_remote("https://github.com/owner/repo.git").unwrap();
        let client = GithubCi {
            remote: Some(remote),
            cancel: Arc::new(AtomicBool::new(false)),
            deadline: None,
        };
        client
            .runs(&loc, Some("feature&status=success"), 7)
            .unwrap();
        client.run_detail(&loc, "123").unwrap();
        assert!(
            client
                .run_detail(&loc, "124")
                .unwrap_err()
                .to_string()
                .contains("malformed GitHub job/step rows")
        );
        client.logs(&loc, "123", "456").unwrap();
        client.workflows(&loc).unwrap();
        client.trigger(&loc, "release/manual.yml", &[]).unwrap();
        client.rerun(&loc, "123", RerunScope::Failed).unwrap();
        client.cancel(&loc, "123").unwrap();

        let records = std::fs::read_to_string(&capture).unwrap();
        let records: Vec<String> = records.lines().map(str::to_string).collect();
        let expected = vec![
            format!("run\tlist\t--limit\t7\t--json\t{GH_RUN_FIELDS}\t--branch\tfeature&status=success\t--repo\tgithub.com/owner/repo\tGH_REPO=github.com/owner/repo\tGH_HOST=github.com"),
            format!("run\tview\t--json\t{GH_DETAIL_FIELDS}\t--repo\tgithub.com/owner/repo\t--\t123\tGH_REPO=github.com/owner/repo\tGH_HOST=github.com"),
            format!("run\tview\t--json\t{GH_DETAIL_FIELDS}\t--repo\tgithub.com/owner/repo\t--\t124\tGH_REPO=github.com/owner/repo\tGH_HOST=github.com"),
            "run\tview\t--job\t456\t--log\t--repo\tgithub.com/owner/repo\tGH_REPO=github.com/owner/repo\tGH_HOST=github.com".into(),
            "workflow\tlist\t--json\tid,name,path,state\t--repo\tgithub.com/owner/repo\tGH_REPO=github.com/owner/repo\tGH_HOST=github.com".into(),
            "workflow\trun\t--repo\tgithub.com/owner/repo\t--\trelease/manual.yml\tGH_REPO=github.com/owner/repo\tGH_HOST=github.com".into(),
            "run\trerun\t--failed\t--repo\tgithub.com/owner/repo\t--\t123\tGH_REPO=github.com/owner/repo\tGH_HOST=github.com".into(),
            "run\tcancel\t--repo\tgithub.com/owner/repo\t--\t123\tGH_REPO=github.com/owner/repo\tGH_HOST=github.com".into(),
        ];
        assert_eq!(records, expected);

        let before = std::fs::metadata(&capture).unwrap().len();
        assert!(client.runs(&loc, Some("bad ref"), 7).is_err());
        assert!(client.rerun(&loc, "--help", RerunScope::All).is_err());
        assert!(client.cancel(&loc, "01").is_err());
        assert!(client.logs(&loc, "123", "1e5").is_err());
        assert!(client.trigger(&loc, "--help", &[]).is_err());
        assert_eq!(std::fs::metadata(&capture).unwrap().len(), before);

        let unsupported = tempfile::tempdir().unwrap();
        assert!(
            thegn_core::util::git_cmd(unsupported.path())
                .args(["init", "-q"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            thegn_core::util::git_cmd(unsupported.path())
                .args([
                    "remote",
                    "add",
                    "origin",
                    "https://github.com.evil.test/owner/repo"
                ])
                .status()
                .unwrap()
                .success()
        );
        let config = CiConfig {
            provider: CiProviderKind::Github,
            ..CiConfig::default()
        };
        let unsupported_loc = GitLoc::Local(unsupported.path().to_path_buf());
        assert!(provider_for(&unsupported_loc, &config).is_none());
        assert_eq!(std::fs::metadata(&capture).unwrap().len(), before);
    }

    fn golden(name: &str) -> &'static str {
        match name {
            "gh_run_list.json" => include_str!("../tests/fixtures/ci/gh_run_list.json"),
            "gh_run_view.json" => include_str!("../tests/fixtures/ci/gh_run_view.json"),
            "gitlab_pipelines.json" => {
                include_str!("../tests/fixtures/ci/gitlab_pipelines.json")
            }
            "gitlab_pipeline.json" => {
                include_str!("../tests/fixtures/ci/gitlab_pipeline.json")
            }
            "gitlab_jobs.json" => include_str!("../tests/fixtures/ci/gitlab_jobs.json"),
            _ => panic!("unknown CI golden fixture {name:?}"),
        }
    }

    fn golden_setup() -> (tempfile::TempDir, String, bool) {
        let temp = tempfile::tempdir().unwrap();
        let fixture_dir = temp.path().join("fixtures");
        let bin = temp.path().join("bin");
        std::fs::create_dir_all(&fixture_dir).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        for name in [
            "gh_run_list.json",
            "gh_run_view.json",
            "gitlab_pipelines.json",
            "gitlab_pipeline.json",
            "gitlab_jobs.json",
        ] {
            std::fs::write(fixture_dir.join(name), golden(name)).unwrap();
        }

        let gh = bin.join("gh");
        std::fs::write(
            &gh,
            r##"#!/bin/sh
case " $* " in
  *" run list "*) cat "$CI_GOLDEN_DIR/gh_run_list.json" ;;
  *" run view "*) cat "$CI_GOLDEN_DIR/gh_run_view.json" ;;
  *) printf '[]\n' ;;
esac
"##,
        )
        .unwrap();
        let glab = bin.join("glab");
        std::fs::write(
            &glab,
            r##"#!/bin/sh
endpoint=
for arg in "$@"; do endpoint=$arg; done
case "$endpoint" in
  */pipelines/*/jobs?*)
    case "$endpoint" in
      *"&page=1") cat "$CI_GOLDEN_DIR/gitlab_jobs.json" ;;
      *) printf '[]\n' ;;
    esac ;;
  */pipelines/801234568) cat "$CI_GOLDEN_DIR/gitlab_pipeline.json" ;;
  */pipelines?per_page=*) cat "$CI_GOLDEN_DIR/gitlab_pipelines.json" ;;
  *) printf '[]\n' ;;
esac
"##,
        )
        .unwrap();
        let shell_available = thegn_core::fsperm::make_executable_for_test(&gh).is_ok()
            && thegn_core::fsperm::make_executable_for_test(&glab).is_ok();

        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        (temp, path, shell_available)
    }

    fn golden_repos(temp: &tempfile::TempDir) -> (GitLoc, GitLoc) {
        let github_repo = temp.path().join("github-repo");
        let gitlab_repo = temp.path().join("gitlab-repo");
        for (repo, remote) in [
            (&github_repo, "https://github.com/owner/repo.git"),
            (&gitlab_repo, "https://gitlab.com/group/repo.git"),
        ] {
            std::fs::create_dir_all(repo).unwrap();
            assert!(
                thegn_core::util::git_cmd(repo)
                    .args(["init", "-q"])
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(
                thegn_core::util::git_cmd(repo)
                    .args(["remote", "add", "origin", remote])
                    .status()
                    .unwrap()
                    .success()
            );
        }
        (GitLoc::Local(github_repo), GitLoc::Local(gitlab_repo))
    }

    fn golden_env(path: &str, temp: &tempfile::TempDir) -> thegn_core::testenv::EnvGuard {
        let fixture_dir = temp.path().join("fixtures");
        let fixture_dir = fixture_dir.to_string_lossy().into_owned();
        thegn_core::testenv::EnvGuard::mutate_pairs(&[
            ("PATH", Some(path)),
            ("CI_GOLDEN_DIR", Some(&fixture_dir)),
        ])
    }

    #[test]
    fn golden_github_run_list_decodes_every_field() {
        // golden fixture: passes at 793ebbab8 unless a real decode bug exists.
        let (temp, path, shell_available) = golden_setup();
        if !shell_available {
            return;
        }
        let (loc, _) = golden_repos(&temp);
        let _env = golden_env(&path, &temp);
        let client = GithubCi {
            remote: Some(parse_github_remote("https://github.com/owner/repo.git").unwrap()),
            cancel: Arc::new(AtomicBool::new(false)),
            deadline: None,
        };
        let result = client.runs(&loc, None, 10).unwrap();
        assert_eq!(result.discarded_rows, 0);
        assert_eq!(
            result.runs,
            vec![
                CiRun {
                    id: "11234567890".into(),
                    name: "CI".into(),
                    title: "Add provider fixture coverage".into(),
                    event: "push".into(),
                    branch: "main".into(),
                    sha: "0123456789abcdef0123456789abcdef01234567".into(),
                    state: CiState::Pass,
                    status_raw: "completed".into(),
                    conclusion_raw: Some("success".into()),
                    url: "https://github.com/owner/repo/actions/runs/11234567890".into(),
                    run_number: Some(341),
                    attempt: None,
                    started_at: Some("2026-10-01T12:00:00Z".into()),
                    finished_at: Some("2026-10-01T12:04:12Z".into()),
                    jobs: vec![],
                },
                CiRun {
                    id: "22345678901".into(),
                    name: "CI".into(),
                    title: "Preserve decoding details".into(),
                    event: "pull_request".into(),
                    branch: "feature/ci-golden".into(),
                    sha: "89abcdef0123456789abcdef0123456789abcdef".into(),
                    state: CiState::Fail,
                    status_raw: "completed".into(),
                    conclusion_raw: Some("failure".into()),
                    url: "https://github.com/owner/repo/actions/runs/22345678901".into(),
                    run_number: Some(342),
                    attempt: None,
                    started_at: Some("2026-10-01T13:00:00Z".into()),
                    finished_at: Some("2026-10-01T13:07:45Z".into()),
                    jobs: vec![],
                },
                CiRun {
                    id: "32345678901".into(),
                    name: "CI".into(),
                    title: "Build in progress".into(),
                    event: "push".into(),
                    branch: "feature/ci-golden".into(),
                    sha: "fedcba9876543210fedcba9876543210fedcba98".into(),
                    state: CiState::Running,
                    status_raw: "in_progress".into(),
                    conclusion_raw: None,
                    url: "https://github.com/owner/repo/actions/runs/32345678901".into(),
                    run_number: Some(343),
                    attempt: None,
                    started_at: Some("2026-10-01T14:00:00Z".into()),
                    finished_at: None,
                    jobs: vec![],
                },
                CiRun {
                    id: "42345678901".into(),
                    name: "CI".into(),
                    title: "Queued build".into(),
                    event: "schedule".into(),
                    branch: "release/alpha".into(),
                    sha: "00112233445566778899aabbccddeeff00112233".into(),
                    state: CiState::Pending,
                    status_raw: "queued".into(),
                    conclusion_raw: None,
                    url: "https://github.com/owner/repo/actions/runs/42345678901".into(),
                    run_number: Some(344),
                    attempt: None,
                    started_at: Some("2026-10-01T15:00:00Z".into()),
                    finished_at: None,
                    jobs: vec![],
                },
                CiRun {
                    id: "52345678901".into(),
                    name: "Release".into(),
                    title: "Cancel obsolete release run".into(),
                    event: "workflow_dispatch".into(),
                    branch: "release/alpha".into(),
                    sha: "aabbccddeeff00112233445566778899aabbccdd".into(),
                    state: CiState::Cancelled,
                    status_raw: "completed".into(),
                    conclusion_raw: Some("cancelled".into()),
                    url: "https://github.com/owner/repo/actions/runs/52345678901".into(),
                    run_number: Some(345),
                    attempt: None,
                    started_at: Some("2026-10-01T16:00:00Z".into()),
                    finished_at: Some("2026-10-01T16:01:05Z".into()),
                    jobs: vec![],
                },
            ]
        );
    }

    #[test]
    fn golden_github_run_detail_decodes_jobs_and_steps() {
        // golden fixture: passes at 793ebbab8 unless a real decode bug exists.
        let (temp, path, shell_available) = golden_setup();
        if !shell_available {
            return;
        }
        let (loc, _) = golden_repos(&temp);
        let _env = golden_env(&path, &temp);
        let client = GithubCi {
            remote: Some(parse_github_remote("https://github.com/owner/repo.git").unwrap()),
            cancel: Arc::new(AtomicBool::new(false)),
            deadline: None,
        };
        let detail = client.run_detail(&loc, "22345678901").unwrap();
        assert!(detail.is_complete());
        assert_eq!(detail.discarded_jobs, 0);
        assert_eq!(
            detail.run,
            CiRun {
                id: "22345678901".into(),
                name: "CI".into(),
                title: "Preserve decoding details".into(),
                event: "pull_request".into(),
                branch: "feature/ci-golden".into(),
                sha: "89abcdef0123456789abcdef0123456789abcdef".into(),
                state: CiState::Fail,
                status_raw: "completed".into(),
                conclusion_raw: Some("failure".into()),
                url: "https://github.com/owner/repo/actions/runs/22345678901".into(),
                run_number: Some(342),
                attempt: None,
                started_at: Some("2026-10-01T13:00:00Z".into()),
                finished_at: Some("2026-10-01T13:07:45Z".into()),
                jobs: vec![
                    CiJob {
                        id: "7100000001".into(),
                        name: "linux-tests".into(),
                        state: CiState::Fail,
                        url: Some(
                            "https://github.com/owner/repo/actions/runs/22345678901/job/7100000001"
                                .into()
                        ),
                        started_at: Some("2026-10-01T13:01:00Z".into()),
                        finished_at: Some("2026-10-01T13:06:00Z".into()),
                        steps: vec![
                            CiStep {
                                name: "Checkout".into(),
                                number: Some(1),
                                state: CiState::Pass,
                                started_at: Some("2026-10-01T13:01:01Z".into()),
                                finished_at: Some("2026-10-01T13:01:04Z".into())
                            },
                            CiStep {
                                name: "Run tests".into(),
                                number: Some(2),
                                state: CiState::Fail,
                                started_at: Some("2026-10-01T13:01:05Z".into()),
                                finished_at: Some("2026-10-01T13:05:58Z".into())
                            },
                            CiStep {
                                name: "Upload coverage".into(),
                                number: Some(3),
                                state: CiState::Skipped,
                                started_at: Some("2026-10-01T13:05:59Z".into()),
                                finished_at: Some("2026-10-01T13:05:59Z".into())
                            },
                        ]
                    },
                    CiJob {
                        id: "7100000002".into(),
                        name: "format-check".into(),
                        state: CiState::Pass,
                        url: Some(
                            "https://github.com/owner/repo/actions/runs/22345678901/job/7100000002"
                                .into()
                        ),
                        started_at: Some("2026-10-01T13:01:00Z".into()),
                        finished_at: Some("2026-10-01T13:03:00Z".into()),
                        steps: vec![]
                    },
                    CiJob {
                        id: "7100000003".into(),
                        name: "windows-tests".into(),
                        state: CiState::Skipped,
                        url: Some(
                            "https://github.com/owner/repo/actions/runs/22345678901/job/7100000003"
                                .into()
                        ),
                        started_at: Some("2026-10-01T13:01:00Z".into()),
                        finished_at: Some("2026-10-01T13:01:00Z".into()),
                        steps: vec![]
                    },
                ],
            }
        );
    }

    #[test]
    fn golden_gitlab_pipelines_decode_every_field() {
        // golden fixture: passes at 793ebbab8 unless a real decode bug exists.
        let (temp, path, shell_available) = golden_setup();
        if !shell_available {
            return;
        }
        let (_, loc) = golden_repos(&temp);
        let _env = golden_env(&path, &temp);
        let result = GitlabCi::default().runs(&loc, None, 10).unwrap();
        assert_eq!(result.discarded_rows, 0);
        assert_eq!(
            result.runs,
            vec![
                CiRun {
                    id: "801234567".into(),
                    name: "pipeline #801234567".into(),
                    title: "main".into(),
                    event: "push".into(),
                    branch: "main".into(),
                    sha: "0123456789abcdef0123456789abcdef01234567".into(),
                    state: CiState::Pass,
                    status_raw: "success".into(),
                    conclusion_raw: None,
                    url: "https://gitlab.com/group/repo/-/pipelines/801234567".into(),
                    run_number: Some(41),
                    attempt: None,
                    started_at: Some("2026-10-02T09:00:00.000Z".into()),
                    finished_at: Some("2026-10-02T09:04:12.000Z".into()),
                    jobs: vec![]
                },
                CiRun {
                    id: "801234568".into(),
                    name: "Nightly".into(),
                    title: "feature/ci-golden".into(),
                    event: "merge_request_event".into(),
                    branch: "feature/ci-golden".into(),
                    sha: "89abcdef0123456789abcdef0123456789abcdef".into(),
                    state: CiState::Fail,
                    status_raw: "failed".into(),
                    conclusion_raw: None,
                    url: "https://gitlab.com/group/repo/-/pipelines/801234568".into(),
                    run_number: Some(42),
                    attempt: None,
                    started_at: Some("2026-10-02T10:00:00.000Z".into()),
                    finished_at: Some("2026-10-02T10:07:45.000Z".into()),
                    jobs: vec![]
                },
                CiRun {
                    id: "801234569".into(),
                    name: "CI".into(),
                    title: "feature/ci-golden".into(),
                    event: "push".into(),
                    branch: "feature/ci-golden".into(),
                    sha: "fedcba9876543210fedcba9876543210fedcba98".into(),
                    state: CiState::Running,
                    status_raw: "running".into(),
                    conclusion_raw: None,
                    url: "https://gitlab.com/group/repo/-/pipelines/801234569".into(),
                    run_number: Some(43),
                    attempt: None,
                    started_at: Some("2026-10-02T11:00:00.000Z".into()),
                    finished_at: None,
                    jobs: vec![]
                },
                CiRun {
                    id: "801234570".into(),
                    name: "Release".into(),
                    title: "release/alpha".into(),
                    event: "web".into(),
                    branch: "release/alpha".into(),
                    sha: "00112233445566778899aabbccddeeff00112233".into(),
                    state: CiState::Cancelled,
                    status_raw: "canceled".into(),
                    conclusion_raw: None,
                    url: "https://gitlab.com/group/repo/-/pipelines/801234570".into(),
                    run_number: Some(44),
                    attempt: None,
                    started_at: Some("2026-10-02T12:00:00.000Z".into()),
                    finished_at: Some("2026-10-02T12:01:05.000Z".into()),
                    jobs: vec![]
                },
            ]
        );
    }

    #[test]
    fn golden_gitlab_pipeline_detail_decodes_jobs() {
        // golden fixture: passes at 793ebbab8 unless a real decode bug exists.
        let (temp, path, shell_available) = golden_setup();
        if !shell_available {
            return;
        }
        let (_, loc) = golden_repos(&temp);
        let _env = golden_env(&path, &temp);
        let detail = GitlabCi::default().run_detail(&loc, "801234568").unwrap();
        assert!(detail.is_complete());
        assert_eq!(detail.discarded_jobs, 0);
        assert_eq!(
            detail.run,
            CiRun {
                id: "801234568".into(),
                name: "Nightly".into(),
                title: "feature/ci-golden".into(),
                event: "merge_request_event".into(),
                branch: "feature/ci-golden".into(),
                sha: "89abcdef0123456789abcdef0123456789abcdef".into(),
                state: CiState::Fail,
                status_raw: "failed".into(),
                conclusion_raw: None,
                url: "https://gitlab.com/group/repo/-/pipelines/801234568".into(),
                run_number: Some(42),
                attempt: None,
                started_at: Some("2026-10-02T10:00:00.000Z".into()),
                finished_at: Some("2026-10-02T10:07:45.000Z".into()),
                jobs: vec![
                    CiJob {
                        id: "990000001".into(),
                        name: "linux-tests".into(),
                        state: CiState::Fail,
                        url: Some("https://gitlab.com/group/repo/-/jobs/990000001".into()),
                        started_at: Some("2026-10-02T10:01:00.000Z".into()),
                        finished_at: Some("2026-10-02T10:06:00.000Z".into()),
                        steps: vec![]
                    },
                    CiJob {
                        id: "990000002".into(),
                        name: "format-check".into(),
                        state: CiState::Pass,
                        url: Some("https://gitlab.com/group/repo/-/jobs/990000002".into()),
                        started_at: Some("2026-10-02T10:00:10.000Z".into()),
                        finished_at: Some("2026-10-02T10:00:40.000Z".into()),
                        steps: vec![]
                    },
                    CiJob {
                        id: "990000003".into(),
                        name: "deploy-preview".into(),
                        state: CiState::Skipped,
                        url: Some("https://gitlab.com/group/repo/-/jobs/990000003".into()),
                        started_at: None,
                        finished_at: None,
                        steps: vec![]
                    },
                    CiJob {
                        id: "990000004".into(),
                        name: "deploy-production".into(),
                        state: CiState::Skipped,
                        url: Some("https://gitlab.com/group/repo/-/jobs/990000004".into()),
                        started_at: None,
                        finished_at: None,
                        steps: vec![]
                    },
                ],
            }
        );
    }

    #[test]
    fn golden_run_lists_round_trip_the_cache_envelope() {
        // golden fixture: passes at 793ebbab8 unless a real decode bug exists.
        let (temp, path, shell_available) = golden_setup();
        if !shell_available {
            return;
        }
        let (github_loc, gitlab_loc) = golden_repos(&temp);
        let _env = golden_env(&path, &temp);
        let github = GithubCi {
            remote: Some(parse_github_remote("https://github.com/owner/repo.git").unwrap()),
            cancel: Arc::new(AtomicBool::new(false)),
            deadline: None,
        }
        .runs(&github_loc, None, 10)
        .unwrap();
        let gitlab = GitlabCi::default().runs(&gitlab_loc, None, 10).unwrap();
        for (system, origin, list) in [
            (
                CiSystem::GithubActions,
                "https://github.com/owner/repo.git",
                github,
            ),
            (
                CiSystem::GitlabCi,
                "https://gitlab.com/group/repo.git",
                gitlab,
            ),
        ] {
            assert_eq!(list.discarded_rows, 0);
            let cache = thegn_core::ci::CiRunCache {
                runs: list.runs,
                discarded_rows: 0,
                context: cache_context_for(system, origin).unwrap(),
            };
            let encoded = serde_json::to_string(&cache).unwrap();
            assert_eq!(thegn_core::ci::decode_run_cache(&encoded), Some(cache));
        }
    }

    #[test]
    fn rejected_identifiers_never_reach_request_construction() {
        let mut authenticated_requests = 0;
        for id in ["--help", "01", "1e5", "1#x", "1%2f2"] {
            if github_cancel_argv(id).is_ok() {
                authenticated_requests += 1;
            }
            assert!(github_cancel_argv(id).is_err(), "{id:?}");
            if gitlab_run_endpoint("g%2Fr", id, "retry").is_ok() {
                authenticated_requests += 1;
            }
            assert!(gitlab_run_endpoint("g%2Fr", id, "retry").is_err(), "{id:?}");
        }
        if gitlab_job_trace_endpoint("g%2Fr", "--help").is_ok() {
            authenticated_requests += 1;
        }
        assert!(gitlab_job_trace_endpoint("g%2Fr", "--help").is_err());
        if github_workflow_argv("--help", &[]).is_ok() {
            authenticated_requests += 1;
        }
        assert!(github_workflow_argv("--help", &[]).is_err());
        assert_eq!(authenticated_requests, 0);

        assert_eq!(
            gitlab_run_endpoint("g%2Fr", "123", "retry").unwrap(),
            "projects/g%2Fr/pipelines/123/retry"
        );
        assert_eq!(
            gitlab_job_trace_endpoint("g%2Fr", "456").unwrap(),
            "projects/g%2Fr/jobs/456/trace"
        );
    }

    #[test]
    fn provider_entry_points_reject_bad_identifiers_before_subprocesses() {
        let loc = GitLoc::for_worktree(std::path::Path::new("/does/not/exist"));
        let github = GithubCi {
            remote: None,
            cancel: Arc::new(AtomicBool::new(false)),
            deadline: None,
        };
        let gitlab = GitlabCi::default();

        for error in [
            github.run_detail(&loc, "--help").unwrap_err(),
            github.logs(&loc, "1", "1e5").unwrap_err(),
            github.rerun(&loc, "1/2", RerunScope::All).unwrap_err(),
            github.cancel(&loc, "01").unwrap_err(),
            gitlab.run_detail(&loc, "--help").unwrap_err(),
            gitlab.logs(&loc, "1", "1#x").unwrap_err(),
            gitlab.rerun(&loc, "1.0", RerunScope::All).unwrap_err(),
            gitlab.cancel(&loc, "18446744073709551616").unwrap_err(),
        ] {
            assert!(
                error.to_string().contains("invalid CI identifier"),
                "provider entry point reached another failure before rejecting the id: {error}"
            );
        }

        assert!(
            github
                .trigger(&loc, "--help", &[])
                .unwrap_err()
                .to_string()
                .contains("invalid workflow selector")
        );
        assert!(
            gitlab
                .trigger(&loc, "../workflow.yml", &[])
                .unwrap_err()
                .to_string()
                .contains("invalid workflow selector")
        );
    }

    #[test]
    fn github_run_detail_malformed_identifier_is_value_free() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let gh = bin.join("gh");
        std::fs::write(
            &gh,
            r#"#!/bin/sh
printf '%s\n' '{"databaseId":"ghp_fakefixturetoken1234567890"}'
"#,
        )
        .unwrap();
        if thegn_core::fsperm::make_executable_for_test(&gh).is_err() {
            return;
        }
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _env = thegn_core::testenv::EnvGuard::mutate_pairs(&[("PATH", Some(&path))]);
        let loc = GitLoc::Local(temp.path().to_path_buf());
        let client = GithubCi {
            remote: Some(GithubRemote {
                host: "github.com".into(),
                repository: "owner/repo".into(),
            }),
            cancel: Arc::new(AtomicBool::new(false)),
            deadline: None,
        };
        let error = client.run_detail(&loc, "123").unwrap_err();
        assert!(matches!(&error, CiError::Malformed(_)), "{error:?}");
        let rendered = error.to_string();
        assert!(
            rendered.contains("malformed GitHub run response"),
            "{rendered}"
        );
        assert!(
            !rendered.contains("ghp_fakefixturetoken1234567890"),
            "{rendered}"
        );
    }

    #[test]
    fn gitlab_run_detail_malformed_identifier_is_value_free() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let glab = bin.join("glab");
        std::fs::write(
            &glab,
            r#"#!/bin/sh
printf '%s\n' '{"id":"fixture-secret-token"}'
"#,
        )
        .unwrap();
        if thegn_core::fsperm::make_executable_for_test(&glab).is_err() {
            return;
        }
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _env = thegn_core::testenv::EnvGuard::mutate_pairs(&[("PATH", Some(&path))]);
        let loc = GitLoc::Local(temp.path().to_path_buf());
        let client = GitlabCi {
            credential: GitlabCredential::CliManaged,
            host: None,
            cancel: Arc::new(AtomicBool::new(false)),
            binding: GitlabBinding::Bound(GitlabRemote {
                host: "gitlab.example.test".into(),
                project: "group/repo".into(),
            }),
            deadline: None,
        };
        let error = client.run_detail(&loc, "123").unwrap_err();
        assert!(matches!(&error, CiError::Malformed(_)), "{error:?}");
        let rendered = error.to_string();
        assert!(
            rendered.contains("malformed GitLab pipeline response"),
            "{rendered}"
        );
        assert!(!rendered.contains("fixture-secret-token"), "{rendered}");
    }

    #[test]
    fn gitlab_config_token_is_in_child_environment_never_argv() {
        let mut cfg = CiConfig::default();
        cfg.gitlab.token = "fixture-secret-token".into();
        cfg.gitlab.host = "gitlab.example.test".into();
        let client = GitlabCi::from_config(&cfg, Arc::new(AtomicBool::new(false)));
        let loc = GitLoc::for_worktree(std::path::Path::new("."));
        let remote = GitlabRemote {
            host: "gitlab.example.test".into(),
            project: "g/r".into(),
        };
        let command = client
            .command(&loc, &remote, &["api", "projects/g%2Fr/pipelines"])
            .unwrap();
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(!args.iter().any(|arg| arg.contains("fixture-secret-token")));
        let env = command
            .get_envs()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(
            env.get("GITLAB_TOKEN").and_then(Option::as_deref),
            Some("fixture-secret-token")
        );
        assert_eq!(
            env.get("GITLAB_HOST").and_then(Option::as_deref),
            Some("gitlab.example.test")
        );
    }

    fn decoded_ssh_payloads(command: &Command) -> Vec<String> {
        use base64::Engine as _;

        const PREFIX: &str = "/bin/sh -c 'if decoded=$(printf %s ";
        let decoded = command
            .get_args()
            .filter_map(|arg| {
                let wrapper = arg.to_string_lossy();
                let payload = wrapper
                    .strip_prefix(PREFIX)?
                    .split_once(" | base64 -d 2>/dev/null)")?
                    .0;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(payload)
                    .expect("decode SSH script");
                Some(String::from_utf8(bytes).expect("SSH script is UTF-8"))
            })
            .collect::<Vec<_>>();
        if decoded.is_empty() {
            vec![
                command
                    .get_args()
                    .map(|arg| arg.to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join(" "),
            ]
        } else {
            decoded
        }
    }

    #[test]
    fn gitlab_authority_is_pinned_in_argv_for_ssh_remote_worktrees() {
        let client = GitlabCi {
            credential: GitlabCredential::CliManaged,
            host: None,
            ..GitlabCi::default()
        };
        let loc = GitLoc::Remote {
            ssh: thegn_core::remote::SshTarget::plain("build.example.test".into(), 22, false),
            path: "/workspace".into(),
        };
        let remote = GitlabRemote {
            host: "gitlab.example.test".into(),
            project: "g/r".into(),
        };
        let command = client
            .command(&loc, &remote, &["api", "projects/g%2Fr/pipelines"])
            .unwrap();
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        let decoded = decoded_ssh_payloads(&command).join("\n");
        assert!(
            decoded.contains("--hostname=gitlab.example.test"),
            "{decoded}"
        );
        assert!(!args.contains("GITLAB_TOKEN"), "{args}");
        assert!(!args.contains("fixture-secret-token"), "{args}");
        assert!(!decoded.contains("fixture-secret-token"), "{decoded}");
    }

    #[test]
    fn gitlab_authority_is_pinned_in_argv_for_provider_worktrees() {
        let client = GitlabCi {
            credential: GitlabCredential::CliManaged,
            host: None,
            ..GitlabCi::default()
        };
        let loc = GitLoc::Provider {
            control_prefix: vec![
                "sprite".into(),
                "exec".into(),
                "-s".into(),
                "x".into(),
                "--".into(),
            ],
            path: "/workspace".into(),
        };
        let remote = GitlabRemote {
            host: "gitlab.example.test".into(),
            project: "g/r".into(),
        };
        let command = client
            .command(&loc, &remote, &["api", "projects/g%2Fr/pipelines"])
            .unwrap();
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(args.contains("--hostname=gitlab.example.test"), "{args}");
        assert!(!args.contains("GITLAB_TOKEN"), "{args}");
        assert!(!args.contains("fixture-secret-token"), "{args}");
    }

    #[test]
    fn gitlab_local_argv_is_unchanged_and_uses_env_host() {
        let _ambient = thegn_core::testenv::EnvGuard::mutate_pairs(&[(
            "GITLAB_TOKEN",
            Some("ambient-unrelated-account-token"),
        )]);
        let client = GitlabCi {
            credential: GitlabCredential::CliManaged,
            host: None,
            ..GitlabCi::default()
        };
        let loc = GitLoc::Local(std::path::PathBuf::from("/workspace"));
        let remote = GitlabRemote {
            host: "gitlab.example.test".into(),
            project: "g/r".into(),
        };
        let command = client
            .command(&loc, &remote, &["api", "projects/g%2Fr/pipelines"])
            .unwrap();
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(args, ["api", "projects/g%2Fr/pipelines"]);
        assert_eq!(
            command
                .get_envs()
                .find(|(key, _)| *key == std::ffi::OsStr::new("GITLAB_HOST"))
                .and_then(|(_, value)| value)
                .map(|value| value.to_string_lossy().into_owned())
                .as_deref(),
            Some("gitlab.example.test")
        );
        assert_eq!(
            command
                .get_envs()
                .find(|(key, _)| *key == std::ffi::OsStr::new("GITLAB_TOKEN"))
                .map(|(_, value)| value),
            Some(None),
            "CLI-managed auth must explicitly clear inherited token material"
        );
    }

    #[test]
    fn gitlab_remote_non_api_call_is_refused() {
        let client = GitlabCi {
            credential: GitlabCredential::CliManaged,
            host: None,
            ..GitlabCi::default()
        };
        let loc = GitLoc::Provider {
            control_prefix: vec!["sprite".into(), "exec".into(), "--".into()],
            path: "/workspace".into(),
        };
        let remote = GitlabRemote {
            host: "gitlab.example.test".into(),
            project: "g/r".into(),
        };
        let error = match client.command(&loc, &remote, &["ci", "view"]) {
            Err(error) => error.to_string(),
            Ok(_) => panic!("remote non-api glab call was allowed"),
        };
        assert!(error.contains("only `api` calls with a pinned host"));
        assert!(!error.contains("fixture-secret-token"));
    }

    #[test]
    fn gitlab_resolved_default_token_never_reaches_remote_argv() {
        let default = thegn_core::config::GitLabCiConfig::default().token;
        let credential = GitlabCredential::from_resolution(
            &default,
            crate::secret::SecretResolution::Resolved("ambient-token".into()),
        );
        let client = GitlabCi {
            credential,
            host: None,
            ..GitlabCi::default()
        };
        let loc = GitLoc::Provider {
            control_prefix: vec!["sprite".into(), "exec".into(), "--".into()],
            path: "/workspace".into(),
        };
        let remote = GitlabRemote {
            host: "gitlab.example.test".into(),
            project: "g/r".into(),
        };
        let command = client
            .command(&loc, &remote, &["api", "projects/g%2Fr/pipelines"])
            .unwrap();
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(args.contains("--hostname=gitlab.example.test"), "{args}");
        assert!(!args.contains("ambient-token"), "{args}");
        assert!(!args.contains("GITLAB_TOKEN"), "{args}");
    }

    #[test]
    fn gitlab_configured_token_refuses_remote_and_provider_transports() {
        let mut cfg = CiConfig::default();
        cfg.gitlab.token = "fixture-secret-token".into();
        let configured = GitlabCi::from_config(&cfg, Arc::new(AtomicBool::new(false)));
        let remote = GitlabRemote {
            host: "gitlab.example.test".into(),
            project: "g/r".into(),
        };
        let provider_loc = GitLoc::Provider {
            control_prefix: vec![
                "sprite".into(),
                "exec".into(),
                "-s".into(),
                "x".into(),
                "--".into(),
            ],
            path: "/workspace".into(),
        };
        let error = configured
            .command(&provider_loc, &remote, &["api", "projects/g%2Fr/pipelines"])
            .unwrap_err()
            .to_string();
        assert!(error.contains("cannot be forwarded"));
        assert!(!error.contains("fixture-secret-token"));

        let cli_managed = GitlabCi {
            credential: GitlabCredential::CliManaged,
            host: None,
            ..GitlabCi::default()
        };
        assert!(
            cli_managed
                .command(&provider_loc, &remote, &["api", "projects/g%2Fr/pipelines"])
                .is_ok()
        );
    }

    /// Regression: inherited GitLab CI auto-login can select `CI_JOB_TOKEN`
    /// and `CI_SERVER_FQDN` even after the ordinary access-token aliases clear.
    #[test]
    fn cli_managed_gitlab_clears_tokens_and_ci_auto_login_environment() {
        let _ambient = thegn_core::testenv::EnvGuard::mutate_pairs(&[
            ("GITLAB_TOKEN", Some("fixture-token")),
            ("GITLAB_ACCESS_TOKEN", Some("fixture-access-token")),
            ("OAUTH_TOKEN", Some("fixture-oauth-token")),
            ("GLAB_ENABLE_CI_AUTOLOGIN", Some("true")),
            ("GITLAB_CI", Some("true")),
            ("CI_SERVER_FQDN", Some("ci.example.test")),
            ("CI_JOB_TOKEN", Some("fixture-job-token")),
        ]);
        let client = GitlabCi {
            credential: GitlabCredential::CliManaged,
            host: None,
            ..GitlabCi::default()
        };
        let loc = GitLoc::Local(std::env::temp_dir());
        let remote = GitlabRemote {
            host: "gitlab.example.test".into(),
            project: "g/r".into(),
        };
        let command = client
            .command(&loc, &remote, &["api", "projects/g%2Fr/pipelines"])
            .unwrap();
        for name in GLAB_TOKEN_ENV_VARS
            .iter()
            .chain(GLAB_CI_AUTOLOGIN_ENV_VARS.iter())
        {
            let entry = command
                .get_envs()
                .find(|(key, _)| *key == std::ffi::OsStr::new(name));
            assert!(
                matches!(entry, Some((_, None))),
                "{name} must be removed from the glab environment"
            );
        }
    }

    #[test]
    fn shipped_default_resolved_token_uses_remote_cli_login() {
        let default = thegn_core::config::GitLabCiConfig::default().token;
        let credential = GitlabCredential::from_resolution(
            &default,
            crate::secret::SecretResolution::Resolved("ambient-token".into()),
        );
        let client = GitlabCi {
            credential,
            host: None,
            ..GitlabCi::default()
        };
        let provider_loc = GitLoc::Provider {
            control_prefix: vec![
                "sprite".into(),
                "exec".into(),
                "-s".into(),
                "x".into(),
                "--".into(),
            ],
            path: "/workspace".into(),
        };
        let remote = GitlabRemote {
            host: "gitlab.example.test".into(),
            project: "g/r".into(),
        };
        let command = client
            .command(&provider_loc, &remote, &["api", "projects/g%2Fr/pipelines"])
            .unwrap();
        // `env_remove` records the key with no value: the inherited token is
        // cleared, never exported.
        assert!(
            command
                .get_envs()
                .filter(|(key, _)| *key == std::ffi::OsStr::new("GITLAB_TOKEN"))
                .all(|(_, value)| value.is_none())
        );
    }

    #[test]
    fn explicit_gitlab_secret_resolution_failures_stop_before_command_creation() {
        assert!(std::env::var_os("THE541_SURELY_UNSET_VAR").is_none());
        let missing_file = std::env::temp_dir().join(format!(
            "the541-ci-token-that-does-not-exist-{}",
            std::process::id()
        ));
        assert!(!missing_file.exists());
        let missing_file_ref = format!("file:{}", missing_file.display());
        let loc = GitLoc::for_worktree(std::path::Path::new("."));
        let remote = GitlabRemote {
            host: "gitlab.example.test".into(),
            project: "g/r".into(),
        };
        for reference in [
            "keyring:the541-fixture".to_string(),
            missing_file_ref,
            "env:THE541_SURELY_UNSET_VAR".to_string(),
        ] {
            let mut cfg = CiConfig::default();
            cfg.gitlab.token = reference;
            let client = GitlabCi::from_config(&cfg, Arc::new(AtomicBool::new(false)));
            assert!(matches!(
                client.command(&loc, &remote, &["api", "projects/g%2Fr/pipelines"]),
                Err(CiError::Other(message))
                    if message == "configured [ci.gitlab] token reference could not be resolved"
            ));
        }
    }

    #[test]
    fn gitlab_absent_and_legacy_default_credentials_are_cli_managed() {
        assert_eq!(
            GitlabCredential::from_resolution("", crate::secret::SecretResolution::Absent),
            GitlabCredential::CliManaged
        );
        assert_eq!(
            GitlabCredential::from_resolution(
                &thegn_core::config::GitLabCiConfig::default().token,
                crate::secret::SecretResolution::Failed
            ),
            GitlabCredential::CliManaged
        );
        assert_eq!(
            GitlabCredential::from_resolution(
                "env:THE541_SURELY_UNSET_VAR",
                crate::secret::SecretResolution::Failed
            ),
            GitlabCredential::Unavailable
        );
        let mut cfg = CiConfig::default();
        cfg.gitlab.token.clear();
        let client = GitlabCi::from_config(&cfg, Arc::new(AtomicBool::new(false)));
        let loc = GitLoc::for_worktree(std::path::Path::new("."));
        let remote = GitlabRemote {
            host: "gitlab.example.test".into(),
            project: "g/r".into(),
        };
        let command = client.command(&loc, &remote, &["api"]).unwrap();
        // `env_remove` records the key with no value: the inherited token is
        // cleared, never exported.
        assert!(
            command
                .get_envs()
                .filter(|(key, _)| *key == std::ffi::OsStr::new("GITLAB_TOKEN"))
                .all(|(_, value)| value.is_none())
        );
    }

    #[test]
    fn gitlab_credential_debug_redacts_configured_token() {
        let credential = GitlabCredential::Configured {
            token: "fixture-secret-token".into(),
            explicit: true,
        };
        assert_eq!(format!("{credential:?}"), "Configured(<redacted>)");
    }

    #[test]
    fn gitlab_probe_reports_credential_mode_without_the_value() {
        use thegn_core::seam::Probe;

        let mut cfg = CiConfig::default();
        cfg.gitlab.token = "fixture-secret-token".into();
        let configured = GitlabCi::from_config(&cfg, Arc::new(AtomicBool::new(false))).probe();
        assert!(configured.notes.iter().any(|note| {
            note.contains("configured [ci.gitlab] token") && note.contains("resolved")
        }));
        assert!(
            configured
                .notes
                .iter()
                .all(|note| !note.contains("fixture-secret-token"))
        );
        assert!(!format!("{:?}", configured.availability).contains("fixture-secret-token"));

        cfg.gitlab.token.clear();
        let cli_managed = GitlabCi::from_config(&cfg, Arc::new(AtomicBool::new(false))).probe();
        assert!(
            cli_managed
                .notes
                .iter()
                .any(|note| note.contains("credential: CLI-managed"))
        );

        assert!(std::env::var_os("THE541_SURELY_UNSET_VAR").is_none());
        cfg.gitlab.token = "env:THE541_SURELY_UNSET_VAR".into();
        let unavailable = GitlabCi::from_config(&cfg, Arc::new(AtomicBool::new(false))).probe();
        assert!(matches!(
            unavailable.availability,
            thegn_core::seam::Availability::Unavailable(ref reason)
                if reason.contains("[ci.gitlab] token")
        ));
    }

    #[test]
    fn gitlab_mode_notes_state_the_remote_rule_for_every_mode() {
        let credentials = [
            GitlabCredential::CliManaged,
            GitlabCredential::Configured {
                token: "t".into(),
                explicit: false,
            },
            GitlabCredential::Configured {
                token: "t".into(),
                explicit: true,
            },
            GitlabCredential::Unavailable,
        ];

        let notes = credentials.map(|credential| credential.mode_note());
        assert!(notes.iter().all(|note| note.starts_with("credential: ")));
        assert!(notes[0].contains("remote/provider auth state is not verified"));
        assert!(notes[1].contains("remote/provider auth state is not verified"));
        assert!(notes[2].contains("refused for remote/provider worktrees"));
        assert!(notes[3].contains("every GitLab CI call is refused"));
        assert!(
            notes
                .iter()
                .all(|note| !note.split_whitespace().any(|word| word == "t"))
        );
    }

    #[test]
    fn gitlab_mode_notes_are_pinned_in_the_configuration_help() {
        let help = include_str!("../../../docs/help/configuration.md");
        assert!(help.contains("uses remote glab auth whose account is not verified"));
        assert!(help.contains("refused, never forwarded"));
        assert!(help.contains("--hostname"));
    }

    #[test]
    fn capped_reader_rejects_first_byte_over_limit_and_accepts_exact_limit() {
        assert!(read_capped(std::io::repeat(b'x').take(5), 4).is_err());
        assert_eq!(
            read_capped(std::io::repeat(b'x').take(4), 4).unwrap(),
            b"xxxx"
        );
    }

    #[test]
    fn pem_begin_marker_split_across_single_byte_reads_is_redacted() {
        struct OneByte<R>(R);
        impl<R: Read> Read for OneByte<R> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let len = buf.len().min(1);
                self.0.read(&mut buf[..len])
            }
        }

        let input =
            b"before\n-----BEGIN PRIVATE KEY-----\nsecret-body\n-----END PRIVATE KEY-----\nafter\n";
        let (text, _) = collect_log(OneByte(&input[..])).unwrap();
        assert!(!text.contains("secret-body"));
        assert!(text.contains("before"));
        assert!(text.contains("after"));
        assert!(text.contains(thegn_core::ci_log::REDACTION_MARKER));
    }

    #[test]
    fn prefixed_pem_markers_split_across_single_byte_reads_are_redacted() {
        struct OneByte<R>(R);
        impl<R: Read> Read for OneByte<R> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let len = buf.len().min(1);
                self.0.read(&mut buf[..len])
            }
        }

        let input = b"build\tstep\t2024-01-01T00:00:00.0000000Z -----BEGIN OPENSSH PRIVATE KEY-----\nSYNTHETICKEYBODY\nbuild\tstep\t2024-01-01T00:00:01.0000000Z -----END OPENSSH PRIVATE KEY-----\nafter\n";
        let (text, _) = collect_log(OneByte(&input[..])).unwrap();
        assert!(!text.contains("SYNTHETICKEYBODY"));
        assert!(text.contains("after"));
        assert!(text.contains(thegn_core::ci_log::REDACTION_MARKER));
    }

    #[test]
    fn github_run_detail_malformed_identifier_does_not_echo_provider_value() {
        let token = concat!("gl", "pat-", "abcdefghijklmnopqrst");
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let gh = bin.join("gh");
        std::fs::write(
            &gh,
            format!(
                "#!/bin/sh\nprintf '%s\\n' '{{\"databaseId\":\"{token}\",\"status\":\"failed\"}}'\n"
            ),
        )
        .unwrap();
        if thegn_core::fsperm::make_executable_for_test(&gh).is_err() {
            return;
        }
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _env = thegn_core::testenv::EnvGuard::mutate_pairs(&[("PATH", Some(&path))]);
        let remote = parse_github_remote("https://github.com/owner/repo.git").unwrap();
        let client = GithubCi {
            remote: Some(remote),
            cancel: Arc::new(AtomicBool::new(false)),
            deadline: None,
        };
        let loc = GitLoc::Local(temp.path().to_path_buf());
        let error = client.run_detail(&loc, "123").unwrap_err().to_string();
        assert_eq!(
            error,
            "malformed GitHub run response: missing or invalid run identifier"
        );
        assert!(!error.contains(token));
    }

    #[test]
    fn gitlab_run_detail_malformed_identifier_does_not_echo_provider_value() {
        let token = concat!("gl", "pat-", "abcdefghijklmnopqrst");
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let glab = bin.join("glab");
        std::fs::write(
            &glab,
            format!("#!/bin/sh\nprintf '%s\\n' '{{\"id\":\"{token}\",\"status\":\"failed\"}}'\n"),
        )
        .unwrap();
        if thegn_core::fsperm::make_executable_for_test(&glab).is_err() {
            return;
        }
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _env = thegn_core::testenv::EnvGuard::mutate_pairs(&[("PATH", Some(&path))]);
        let remote = parse_gitlab_remote("https://gitlab.com/group/repo.git").unwrap();
        let client = GitlabCi {
            credential: GitlabCredential::CliManaged,
            host: None,
            binding: GitlabBinding::Bound(remote),
            ..GitlabCi::default()
        };
        let loc = GitLoc::Local(temp.path().to_path_buf());
        let error = client.run_detail(&loc, "123").unwrap_err().to_string();
        assert_eq!(
            error,
            "malformed GitLab pipeline response: missing or invalid pipeline identifier"
        );
        assert!(!error.contains(token));
    }

    #[test]
    fn parse_gh_run_list() {
        let json = r#"[
          {"databaseId":123,"name":"CI","workflowName":"CI","displayTitle":"fix: thing",
           "headBranch":"main","headSha":"abc123","event":"push","status":"completed",
           "conclusion":"failure","number":42,"createdAt":"2026-06-25T10:00:00Z",
           "updatedAt":"2026-06-25T10:05:00Z","url":"https://gh/run/123"},
          {"databaseId":124,"workflowName":"CI","displayTitle":"wip","headBranch":"main",
           "headSha":"def","event":"push","status":"in_progress","conclusion":"",
           "number":43,"createdAt":"2026-06-25T11:00:00Z","updatedAt":"2026-06-25T11:01:00Z",
           "url":"https://gh/run/124"}
        ]"#;
        let runs = parse_gh_runs(json).unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].id, "123");
        assert_eq!(runs[0].name, "CI");
        assert_eq!(runs[0].state, CiState::Fail);
        assert_eq!(runs[0].finished_at.as_deref(), Some("2026-06-25T10:05:00Z"));
        assert_eq!(runs[0].run_number, Some(42));
        // in-flight run: no finished_at, Running
        assert_eq!(runs[1].state, CiState::Running);
        assert_eq!(runs[1].finished_at, None);
        assert!(parse_gh_runs("not json").is_err());
        assert!(parse_gh_runs("{}").is_err());
        assert_eq!(parse_gh_runs_with_discarded("[]").unwrap(), (Vec::new(), 0));
    }

    #[test]
    fn parse_gh_detail_with_jobs_and_steps() {
        let json = r#"{
          "databaseId":123,"workflowName":"CI","displayTitle":"fix","headBranch":"main",
          "headSha":"abc","event":"push","status":"completed","conclusion":"failure",
          "number":42,"createdAt":"2026-06-25T10:00:00Z","updatedAt":"2026-06-25T10:05:00Z",
          "url":"https://gh/run/123",
          "jobs":[
            {"databaseId":1,"name":"build","status":"completed","conclusion":"success",
             "startedAt":"2026-06-25T10:00:10Z","completedAt":"2026-06-25T10:02:00Z",
             "url":"https://gh/job/1",
             "steps":[{"name":"Checkout","number":1,"status":"completed","conclusion":"success"}]},
            {"databaseId":2,"name":"test","status":"completed","conclusion":"failure",
             "startedAt":"2026-06-25T10:02:00Z","completedAt":"2026-06-25T10:05:00Z",
             "url":"https://gh/job/2","steps":[]}
          ]
        }"#;
        let run = parse_gh_run_detail(json).unwrap().unwrap();
        assert_eq!(run.id, "123");
        assert_eq!(run.jobs.len(), 2);
        assert_eq!(run.jobs[0].name, "build");
        assert_eq!(run.jobs[0].state, CiState::Pass);
        assert_eq!(run.jobs[0].steps.len(), 1);
        assert_eq!(run.jobs[0].steps[0].state, CiState::Pass);
        assert_eq!(run.jobs[1].state, CiState::Fail);
        assert!(parse_gh_run_detail("[]").unwrap().is_none());
        assert!(
            parse_gh_run_detail(r#"{"databaseId":1,"status":"completed"}"#)
                .unwrap()
                .is_none()
        );
        assert!(parse_gh_run_detail(r#"{"databaseId":1,"status":"completed","jobs":[{"databaseId":2,"status":"completed","steps":[{}]}]}"#)
            .unwrap()
            .is_none());
    }

    #[test]
    fn github_detail_parses_jobs_once() {
        use std::io::Write;
        use std::sync::Mutex;

        #[derive(Clone, Default)]
        struct Capture(Arc<Mutex<Vec<u8>>>);

        impl Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
            type Writer = Self;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        impl Capture {
            fn install(&self) -> (tracing::Dispatch, tracing::subscriber::DefaultGuard) {
                let keep_multi =
                    tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
                let subscriber = tracing_subscriber::fmt()
                    .with_max_level(tracing::Level::DEBUG)
                    .without_time()
                    .with_ansi(false)
                    .with_writer(self.clone())
                    .finish();
                let guard = tracing::subscriber::set_default(subscriber);
                tracing::callsite::rebuild_interest_cache();
                (keep_multi, guard)
            }

            fn warnings(&self) -> usize {
                let text = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
                text.matches("unknown GitHub CI state").count()
            }
        }

        let capture = Capture::default();
        let _guard = capture.install();
        let run = parse_gh_run_detail(
            r#"{"databaseId":123,"workflowName":"CI","status":"completed","jobs":[{"databaseId":1,"name":"build","status":"future_state","steps":[]}]}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(run.jobs.len(), 1);
        assert_eq!(capture.warnings(), 1);

        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let gh = bin.join("gh");
        std::fs::write(
            &gh,
            r##"#!/bin/sh
printf '%s\n' '{"databaseId":123,"workflowName":"CI","status":"completed","jobs":[{"databaseId":456,"name":"build","status":"future_state","steps":[]}]}'
"##,
        )
        .unwrap();
        if thegn_core::fsperm::make_executable_for_test(&gh).is_err() {
            return;
        }
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _env = thegn_core::testenv::EnvGuard::mutate_pairs(&[("PATH", Some(&path))]);
        let loc = GitLoc::Local(temp.path().to_path_buf());
        let client = GithubCi {
            remote: Some(parse_github_remote("https://github.com/owner/repo.git").unwrap()),
            cancel: Arc::new(AtomicBool::new(false)),
            deadline: None,
        };
        let detail = client.run_detail(&loc, "123").unwrap();
        assert_eq!(detail.run.jobs.len(), 1);
        assert_eq!(capture.warnings(), 2);
    }

    #[test]
    fn parse_gh_workflow_list() {
        let json = r#"[
          {"id":1,"name":"CI","path":".github/workflows/ci.yml","state":"active"},
          {"id":2,"name":"Stale","path":".github/workflows/stale.yml","state":"disabled_manually"},
          {"id":3,"name":"NoState","path":".github/workflows/x.yml"}
        ]"#;
        let wfs = parse_gh_workflows(json).unwrap();
        assert_eq!(wfs.len(), 3);
        assert_eq!(wfs[0].id, "1");
        // An active workflow is not necessarily configured for manual dispatch.
        assert!(!wfs[0].dispatchable);
        assert!(!wfs[1].dispatchable);
        assert!(!wfs[2].dispatchable);
    }

    #[test]
    fn trigger_inputs_parse_table() {
        let valid = [
            (vec!["k=v"], vec![("k", "v")]),
            (vec!["k="], vec![("k", "")]),
            (vec!["a=b=c"], vec![("a", "b=c")]),
            (vec!["_x-1=v"], vec![("_x-1", "v")]),
        ];
        for (raw, expected) in valid {
            let raw: Vec<String> = raw.into_iter().map(str::to_string).collect();
            let expected: Vec<(String, String)> = expected
                .into_iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect();
            assert_eq!(parse_trigger_inputs(&raw).unwrap(), expected);
        }

        let oversized = "sensitive-value".repeat(MAX_PROVIDER_FIELD_BYTES / 15 + 2);
        let invalid = [
            vec!["novalue".to_string()],
            vec!["=v".to_string()],
            vec![format!("{}=v", "k".repeat(257))],
            vec!["-k=v".to_string()],
            vec!["1k=v".to_string()],
            vec!["k k=v".to_string()],
            vec!["k=1".to_string(), "k=2".to_string()],
            vec!["k=a\u{1b}b".to_string()],
            vec![format!("k={oversized}")],
        ];
        for raw in invalid {
            let error = parse_trigger_inputs(&raw).unwrap_err().to_string();
            assert!(error.contains("invalid workflow input"), "{error}");
            assert!(!error.contains(&oversized));
        }
    }

    #[test]
    fn trigger_inputs_refused_before_any_provider_lookup() {
        let temp = tempfile::tempdir().unwrap();
        let loc = GitLoc::Local(temp.path().to_path_buf());
        let invalid_control = [("k".to_string(), "a\u{7}".to_string())];
        let gitlab_error = GitlabCi::default()
            .trigger(&loc, "ci", &invalid_control)
            .unwrap_err()
            .to_string();
        assert!(gitlab_error.contains("invalid workflow input"));

        let duplicate = [
            ("k".to_string(), "one".to_string()),
            ("k".to_string(), "two".to_string()),
        ];
        let github_error = GithubCi {
            remote: None,
            cancel: Arc::new(AtomicBool::new(false)),
            deadline: None,
        }
        .trigger(&loc, "ci", &duplicate)
        .unwrap_err()
        .to_string();
        assert!(github_error.contains("invalid workflow input"));
    }

    #[test]
    fn trigger_inputs_count_cap_refuses_one_over_the_limit() {
        let raw: Vec<String> = (0..=MAX_TRIGGER_INPUTS)
            .map(|n| format!("k{n}=v"))
            .collect();
        let error = parse_trigger_inputs(&raw).unwrap_err().to_string();
        assert!(error.contains("too many workflow inputs"), "{error}");
        assert!(error.contains(&MAX_TRIGGER_INPUTS.to_string()), "{error}");
        assert!(!error.contains("k0=v"), "{error}");

        let pairs: Vec<(String, String)> = (0..=MAX_TRIGGER_INPUTS)
            .map(|n| (format!("k{n}"), "v".to_string()))
            .collect();
        assert!(validate_trigger_inputs(&pairs).is_err());
    }

    #[test]
    fn trigger_inputs_count_cap_accepts_exactly_the_limit() {
        let raw: Vec<String> = (0..MAX_TRIGGER_INPUTS).map(|n| format!("k{n}=v")).collect();
        let parsed = parse_trigger_inputs(&raw).unwrap();
        assert_eq!(parsed.len(), MAX_TRIGGER_INPUTS);
    }

    #[test]
    fn trigger_inputs_count_cap_applies_before_any_provider_lookup() {
        let temp = tempfile::tempdir().unwrap();
        let loc = GitLoc::Local(temp.path().to_path_buf());
        let too_many: Vec<(String, String)> = (0..=MAX_TRIGGER_INPUTS)
            .map(|n| (format!("k{n}"), "v".to_string()))
            .collect();
        let error = GitlabCi::default()
            .trigger(&loc, "ci", &too_many)
            .unwrap_err()
            .to_string();
        assert!(error.contains("too many workflow inputs"), "{error}");
    }

    #[test]
    fn parse_gitlab_pipeline_list_and_jobs() {
        let pipelines = r#"[
          {"id":1001,"iid":7,"ref":"main","sha":"abc","status":"failed","source":"push",
           "web_url":"https://gl/p/1001","created_at":"2026-06-25T10:00:00Z",
           "updated_at":"2026-06-25T10:06:00Z"},
          {"id":1002,"iid":8,"ref":"main","sha":"def","status":"running","source":"push",
           "web_url":"https://gl/p/1002","created_at":"2026-06-25T11:00:00Z",
           "updated_at":"2026-06-25T11:01:00Z"}
        ]"#;
        let runs = parse_gitlab_pipelines(pipelines).unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].id, "1001");
        assert_eq!(runs[0].state, CiState::Fail);
        assert_eq!(runs[0].name, "pipeline #1001");
        assert_eq!(runs[0].run_number, Some(7));
        assert_eq!(runs[0].finished_at.as_deref(), Some("2026-06-25T10:06:00Z"));
        // running pipeline → not terminal → no finished_at
        assert_eq!(runs[1].state, CiState::Running);
        assert_eq!(runs[1].finished_at, None);

        let detail = r#"{"id":1001,"iid":7,"ref":"main","sha":"abc","status":"failed",
          "source":"push","web_url":"https://gl/p/1001","created_at":"2026-06-25T10:00:00Z",
          "updated_at":"2026-06-25T10:06:00Z"}"#;
        assert_eq!(
            parse_gitlab_pipeline_detail(detail).unwrap().unwrap().id,
            "1001"
        );

        let jobs = r#"[
          {"id":5001,"name":"build","stage":"build","status":"success",
           "started_at":"2026-06-25T10:00:10Z","finished_at":"2026-06-25T10:02:00Z",
           "web_url":"https://gl/j/5001"},
          {"id":5002,"name":"test","stage":"test","status":"failed",
           "started_at":"2026-06-25T10:02:00Z","finished_at":"2026-06-25T10:06:00Z",
           "web_url":"https://gl/j/5002"}
        ]"#;
        let jl = parse_gitlab_jobs(jobs).unwrap();
        assert_eq!(jl.len(), 2);
        assert_eq!(jl[0].name, "build");
        assert_eq!(jl[0].state, CiState::Pass);
        assert!(jl[0].steps.is_empty());
        assert_eq!(jl[1].state, CiState::Fail);
        assert!(parse_gitlab_jobs_with_discarded("nope").is_err());
        assert!(parse_gitlab_jobs_with_discarded("[]").unwrap().0.is_empty());
    }

    #[test]
    fn caps_are_set() {
        assert!(
            GithubCi {
                remote: None,
                cancel: Arc::new(AtomicBool::new(false)),
                deadline: None,
            }
            .caps()
            .steps
        );
        assert!(!GitlabCi::default().caps().steps);
        assert!(
            GithubCi {
                remote: None,
                cancel: Arc::new(AtomicBool::new(false)),
                deadline: None,
            }
            .caps()
            .trigger
        );
        assert!(GitlabCi::default().caps().cancel);
        // GitLab's pipeline `retry` includes canceled jobs, so it does not
        // provide an exact failed-only operation.
        assert!(
            GithubCi {
                remote: None,
                cancel: Arc::new(AtomicBool::new(false)),
                deadline: None,
            }
            .caps()
            .rerun_failed
        );
        assert!(!GitlabCi::default().caps().rerun_failed);
        assert!(
            GithubCi {
                remote: None,
                cancel: Arc::new(AtomicBool::new(false)),
                deadline: None,
            }
            .caps()
            .rerun_all
        );
        assert!(!GitlabCi::default().caps().rerun_all);
        assert!(
            !GithubCi {
                remote: None,
                cancel: Arc::new(AtomicBool::new(false)),
                deadline: None,
            }
            .caps()
            .rerun_failed_or_canceled
        );
        assert!(GitlabCi::default().caps().rerun_failed_or_canceled);
        assert!(!GitlabCi::default().caps().trigger);
    }

    #[test]
    fn gitlab_trigger_is_unsupported_before_provider_lookup() {
        let loc = GitLoc::for_worktree(std::path::Path::new("/does/not/exist"));
        let result = GitlabCi::default().trigger(&loc, "ignored-workflow", &[]);
        assert!(matches!(result, Err(CiError::Unsupported(_))));
    }

    #[test]
    fn rerun_scope_gitlab_refuses_all_and_failed_before_any_request() {
        let loc = GitLoc::for_worktree(std::path::Path::new("/does/not/exist"));
        let provider = GitlabCi::default();
        assert!(matches!(
            provider.rerun(&loc, "123", RerunScope::All),
            Err(CiError::Unsupported(_))
        ));
        assert!(matches!(
            provider.rerun(&loc, "123", RerunScope::Failed),
            Err(CiError::Unsupported(_))
        ));
    }

    #[test]
    fn gitlab_retry_requires_a_complete_job_list_and_selects_only_failed_or_canceled() {
        let jobs = parse_gitlab_jobs(
            r#"[
              {"id":1,"name":"passed","status":"success"},
              {"id":2,"name":"failed","status":"failed"},
              {"id":3,"name":"canceled","status":"canceled"},
              {"id":4,"name":"skipped","status":"skipped"}
            ]"#,
        )
        .unwrap();
        let detail = CiRunDetail {
            run: CiRun {
                jobs,
                ..CiRun::default()
            },
            discarded_jobs: 0,
            incomplete: None,
        };

        assert_eq!(gitlab_retryable_job_ids(&detail).unwrap(), ["2", "3"]);

        let successful = CiRunDetail {
            run: CiRun {
                jobs: parse_gitlab_jobs(
                    r#"[{"id":1,"status":"success"},{"id":2,"status":"skipped"}]"#,
                )
                .unwrap(),
                ..CiRun::default()
            },
            discarded_jobs: 0,
            incomplete: None,
        };
        assert!(gitlab_retryable_job_ids(&successful).unwrap().is_empty());

        let incomplete = CiRunDetail {
            incomplete: Some(CiDetailIncomplete::PageBudget { pages: 50 }),
            ..detail
        };
        assert!(matches!(
            gitlab_retryable_job_ids(&incomplete),
            Err(CiError::Unsupported(message)) if message.contains("evidence is incomplete")
        ));

        let malformed = CiRunDetail {
            discarded_jobs: 1,
            ..successful
        };
        assert!(matches!(
            gitlab_retryable_job_ids(&malformed),
            Err(CiError::Unsupported(message)) if message.contains("evidence is incomplete or malformed")
        ));
    }

    #[test]
    fn rerun_scope_github_refuses_failed_or_canceled_before_any_request() {
        let loc = GitLoc::for_worktree(std::path::Path::new("/does/not/exist"));
        let result = github_rerun_argv("123", RerunScope::FailedOrCanceled);
        assert!(matches!(result, Err(CiError::Unsupported(_))));
        let provider = GithubCi {
            remote: None,
            cancel: Arc::new(AtomicBool::new(false)),
            deadline: None,
        };
        assert!(matches!(
            provider.rerun(&loc, "123", RerunScope::FailedOrCanceled),
            Err(CiError::Unsupported(_))
        ));
    }

    #[test]
    fn rerun_scope_caps_table_matches_each_provider_rerun() {
        let providers = [
            (
                "GitHub",
                GithubCi {
                    remote: None,
                    cancel: Arc::new(AtomicBool::new(false)),
                    deadline: None,
                }
                .caps(),
                [true, true, false],
            ),
            ("GitLab", GitlabCi::default().caps(), [false, false, true]),
        ];
        let scopes = [
            RerunScope::All,
            RerunScope::Failed,
            RerunScope::FailedOrCanceled,
        ];
        let loc = GitLoc::for_worktree(std::path::Path::new("/does/not/exist"));
        for (provider_name, caps, expected) in providers {
            for (scope, expected_support) in scopes.into_iter().zip(expected) {
                assert_eq!(
                    caps.supports(scope),
                    expected_support,
                    "{provider_name} {scope:?}"
                );
                if !expected_support {
                    let result = match provider_name {
                        "GitHub" => GithubCi {
                            remote: None,
                            cancel: Arc::new(AtomicBool::new(false)),
                            deadline: None,
                        }
                        .rerun(&loc, "123", scope),
                        "GitLab" => GitlabCi::default().rerun(&loc, "123", scope),
                        _ => unreachable!(),
                    };
                    assert!(matches!(result, Err(CiError::Unsupported(_))));
                }
            }
        }
    }

    #[test]
    fn ci_backoff_gate_maps_only_local_github_api_failures() {
        let cases = [
            (
                false,
                "github.com",
                Some(crate::forge::ForgeError::RateLimited),
                Some(CiError::RateLimited),
            ),
            (
                false,
                "GitHub.com",
                Some(crate::forge::ForgeError::Other("bad response".into())),
                Some(CiError::Other("bad response".into())),
            ),
            (
                true,
                "github.com",
                Some(crate::forge::ForgeError::RateLimited),
                None,
            ),
            (
                false,
                "ghe.example.com",
                Some(crate::forge::ForgeError::RateLimited),
                None,
            ),
            (false, "github.com", None, None),
            (
                false,
                "github.com",
                Some(crate::forge::ForgeError::NotAuthenticated),
                None,
            ),
        ];

        for (remote_loc, host, held, expected) in cases {
            assert_eq!(ci_backoff_gate(remote_loc, host, held), expected);
        }
    }

    #[test]
    fn github_runs_uses_the_open_local_circuit_before_spawning_gh() {
        let temp = tempfile::tempdir().unwrap();
        for args in [
            vec!["init", "-q"],
            vec![
                "remote",
                "add",
                "origin",
                "https://github.com/acme/widget.git",
            ],
        ] {
            assert!(
                thegn_core::util::git_cmd(temp.path())
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let empty_path = tempfile::tempdir().unwrap();
        let path = empty_path.path().to_string_lossy().into_owned();
        let _env = thegn_core::testenv::EnvGuard::mutate_pairs(&[("PATH", Some(&path))]);
        let circuit = crate::forge::native::cli_poll_circuit_for_test("ci-runs-gate-regression");
        circuit.record_success();
        for _ in 0..3 {
            circuit.record_http_failure(crate::forge::ForgeError::RateLimited);
        }
        let client = GithubCi {
            remote: Some(GithubRemote {
                host: "github.com".into(),
                repository: "acme/widget".into(),
            }),
            cancel: Arc::new(AtomicBool::new(false)),
            deadline: None,
        };
        let loc = GitLoc::Local(temp.path().to_path_buf());
        let result = client.runs(&loc, None, 10);
        circuit.record_success();
        assert!(matches!(result, Err(CiError::RateLimited)));
    }

    fn gitlab_bound_fixture(
        origin: Option<&str>,
    ) -> Option<(tempfile::TempDir, tempfile::TempDir, GitLoc)> {
        let repo = tempfile::tempdir().unwrap();
        assert!(
            thegn_core::util::git_cmd(repo.path())
                .args(["init", "-q"])
                .status()
                .unwrap()
                .success()
        );
        if let Some(origin) = origin {
            assert!(
                thegn_core::util::git_cmd(repo.path())
                    .args(["remote", "add", "origin", origin])
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let fake = tempfile::tempdir().unwrap();
        let bin = fake.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let glab = bin.join("glab");
        let log = fake.path().join("calls.log");
        std::fs::write(
            &glab,
            format!("#!/bin/sh\nprintf '%s|%s|%s\\n' \"$GITLAB_HOST\" \"$GITLAB_TOKEN\" \"$*\" >> '{}'\ncase \"$*\" in *'api user'*) printf '{{\"id\":41}}\\n' ;; *) printf '[]\\n' ;; esac\n", log.display()),
        ).unwrap();
        if thegn_core::fsperm::make_executable_for_test(&glab).is_err() {
            return None;
        }
        let loc = GitLoc::Local(repo.path().to_path_buf());
        Some((repo, fake, loc))
    }

    fn install_gitlab_fake_path(fake: &tempfile::TempDir) -> thegn_core::testenv::EnvGuard {
        let path = format!(
            "{}:{}",
            fake.path().join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        thegn_core::testenv::EnvGuard::mutate_pairs(&[("PATH", Some(&path))])
    }

    #[test]
    fn gitlab_bound_client_keeps_the_selection_snapshot_after_the_origin_moves() {
        let Some((repo, fake, loc)) =
            gitlab_bound_fixture(Some("https://gitlab.example.test/group/repo.git"))
        else {
            return;
        };
        let _env = install_gitlab_fake_path(&fake);
        let cfg = CiConfig {
            provider: CiProviderKind::Gitlab,
            ..CiConfig::default()
        };
        let (client, context) = provider_and_context_for(&loc, &cfg).unwrap();
        assert_eq!(
            context.as_deref(),
            Some("gitlab:gitlab.example.test/group/repo#account:41#credential:cli-managed")
        );
        assert!(
            thegn_core::util::git_cmd(repo.path())
                .args([
                    "remote",
                    "set-url",
                    "origin",
                    "https://gitlab.other.test/x/y.git"
                ])
                .status()
                .unwrap()
                .success()
        );
        client.runs(&loc, None, 10).unwrap();
        let calls = std::fs::read_to_string(fake.path().join("calls.log")).unwrap();
        assert!(calls.contains("gitlab.example.test"));
        assert!(calls.contains("group%2Frepo"));
        assert!(!calls.contains("gitlab.other.test"));
    }

    #[test]
    fn gitlab_bound_unbound_factory_still_reads_per_operation() {
        let Some((repo, fake, loc)) =
            gitlab_bound_fixture(Some("https://gitlab.example.test/group/repo.git"))
        else {
            return;
        };
        let _env = install_gitlab_fake_path(&fake);
        let cfg = CiConfig {
            provider: CiProviderKind::Gitlab,
            ..CiConfig::default()
        };
        let client = client_for_system_with_config(CiSystem::GitlabCi, &cfg).unwrap();
        assert!(
            thegn_core::util::git_cmd(repo.path())
                .args([
                    "remote",
                    "set-url",
                    "origin",
                    "https://gitlab.other.test/x/y.git"
                ])
                .status()
                .unwrap()
                .success()
        );
        client.runs(&loc, None, 10).unwrap();
        let calls = std::fs::read_to_string(fake.path().join("calls.log")).unwrap();
        assert!(calls.contains("gitlab.other.test"));
    }

    #[test]
    fn gitlab_bound_snapshot_without_origin_is_not_configured() {
        let Some((repo, fake, loc)) = gitlab_bound_fixture(None) else {
            return;
        };
        let _env = install_gitlab_fake_path(&fake);
        let cfg = CiConfig {
            provider: CiProviderKind::Gitlab,
            ..CiConfig::default()
        };
        let (client, context) = provider_and_context_for(&loc, &cfg).unwrap();
        assert!(context.is_none());
        assert!(
            thegn_core::util::git_cmd(repo.path())
                .args([
                    "remote",
                    "add",
                    "origin",
                    "https://gitlab.example.test/group/repo.git"
                ])
                .status()
                .unwrap()
                .success()
        );
        assert!(matches!(
            client.runs(&loc, None, 10),
            Err(CiError::NotConfigured)
        ));
        assert!(!fake.path().join("calls.log").exists());
    }

    #[test]
    fn gitlab_bound_invalid_selection_stays_refused_after_the_origin_is_fixed() {
        let Some((repo, fake, loc)) = gitlab_bound_fixture(Some("https://gitlab.example.test/"))
        else {
            return;
        };
        let _env = install_gitlab_fake_path(&fake);
        let cfg = CiConfig {
            provider: CiProviderKind::Gitlab,
            ..CiConfig::default()
        };
        let (client, context) = provider_and_context_for(&loc, &cfg).unwrap();
        assert!(context.is_none());
        assert!(
            thegn_core::util::git_cmd(repo.path())
                .args([
                    "remote",
                    "set-url",
                    "origin",
                    "https://gitlab.example.test/group/repo.git"
                ])
                .status()
                .unwrap()
                .success()
        );
        match client.runs(&loc, None, 10) {
            Err(CiError::Other(message)) => {
                assert_eq!(message, "invalid GitLab remote authority or project path")
            }
            result => panic!("expected invalid GitLab remote refusal, got {result:?}"),
        }
        assert!(!fake.path().join("calls.log").exists());
    }

    #[test]
    fn gitlab_resolved_default_token_refuses_hostile_auto_selected_origin() {
        let Some((repo, fake, loc)) =
            gitlab_bound_fixture(Some("https://evil.example/group/repo.git"))
        else {
            return;
        };
        std::fs::write(repo.path().join(".gitlab-ci.yml"), "stages: [test]\n").unwrap();
        let path = format!(
            "{}:{}",
            fake.path().join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _env = thegn_core::testenv::EnvGuard::mutate_pairs(&[
            ("PATH", Some(&path)),
            ("GITLAB_TOKEN", Some("fixture-hostile-token")),
        ]);
        let cfg = CiConfig {
            provider: CiProviderKind::Auto,
            ..CiConfig::default()
        };
        assert_eq!(resolve_system(&loc, &cfg), Some(CiSystem::GitlabCi));
        let (client, context) = provider_and_context_for(&loc, &cfg).unwrap();
        assert!(context.is_none());
        let error = client.runs(&loc, None, 10).unwrap_err().to_string();
        assert_eq!(
            error,
            "configured GitLab token authority does not match the remote host"
        );
        assert!(!error.contains("fixture-hostile-token"));
        assert!(!fake.path().join("calls.log").exists());
    }

    #[test]
    fn gitlab_resolved_token_uses_the_configured_authority() {
        let Some((_repo, fake, loc)) =
            gitlab_bound_fixture(Some("https://gitlab.example.test/group/repo.git"))
        else {
            return;
        };
        let path = format!(
            "{}:{}",
            fake.path().join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _env = thegn_core::testenv::EnvGuard::mutate_pairs(&[
            ("PATH", Some(&path)),
            ("GITLAB_TOKEN", Some("fixture-configured-token")),
        ]);
        let mut cfg = CiConfig {
            provider: CiProviderKind::Gitlab,
            ..CiConfig::default()
        };
        cfg.gitlab.host = "gitlab.example.test".into();
        let (client, context) = provider_and_context_for(&loc, &cfg).unwrap();
        assert!(context.as_deref().is_some_and(|context| {
            context.starts_with("gitlab:gitlab.example.test/group/repo#account:41#credential:")
        }));
        client.runs(&loc, None, 10).unwrap();
        let calls = std::fs::read_to_string(fake.path().join("calls.log")).unwrap();
        assert!(calls.contains("gitlab.example.test|fixture-configured-token|"));
        assert!(calls.lines().all(|line| {
            !line
                .split('|')
                .nth(2)
                .unwrap_or_default()
                .contains("fixture-configured-token")
        }));
    }

    #[test]
    fn gitlab_bound_client_keeps_its_credential_across_a_config_reload() {
        let Some((_repo, fake, loc)) =
            gitlab_bound_fixture(Some("https://gitlab.example.test/group/repo.git"))
        else {
            return;
        };
        let _env = install_gitlab_fake_path(&fake);
        let mut cfg_a = CiConfig {
            provider: CiProviderKind::Gitlab,
            ..CiConfig::default()
        };
        cfg_a.gitlab.host = "gitlab.example.test".into();
        cfg_a.gitlab.token = "fixture-token-a".into();
        let (client_a, _) = provider_and_context_for(&loc, &cfg_a).unwrap();
        let mut cfg_b = cfg_a.clone();
        cfg_b.gitlab.token = "fixture-token-b".into();
        let _client_b = provider_and_context_for(&loc, &cfg_b).unwrap();
        // Building a client probes its own account with its own token; only
        // the calls made through `client_a` are under test.
        std::fs::write(fake.path().join("calls.log"), "").unwrap();
        client_a.runs(&loc, None, 10).unwrap();
        let calls = std::fs::read_to_string(fake.path().join("calls.log")).unwrap();
        assert!(calls.contains("fixture-token-a"));
        assert!(!calls.contains("fixture-token-b"));
        assert!(
            !calls
                .split('|')
                .nth(2)
                .unwrap_or_default()
                .contains("fixture-token-a")
        );
    }

    fn command_text(cmd: &Command) -> String {
        let mut text = cmd.get_program().to_string_lossy().into_owned();
        for arg in cmd.get_args() {
            text.push(' ');
            text.push_str(&arg.to_string_lossy());
        }
        for (key, value) in cmd.get_envs() {
            text.push(' ');
            text.push_str(&key.to_string_lossy());
            text.push('=');
            if let Some(value) = value {
                text.push_str(&value.to_string_lossy());
            }
        }
        text.push(' ');
        write!(text, "{cmd:?}").expect("writing to String cannot fail");
        text
    }

    #[test]
    fn ci_credential_transport_command_matrix_is_secret_free_off_host() {
        const SECRET: &str = "the541-matrix-secret";
        const AMBIENT: &str = "the541-ambient-process-token";

        let _env = thegn_core::testenv::EnvGuard::mutate_pairs(&[("GITLAB_TOKEN", Some(AMBIENT))]);
        let gitlab_remote = parse_gitlab_remote("https://gitlab.example.test/g/r")
            .expect("valid GitLab fixture remote");
        let github_remote = parse_github_remote("https://github.example.test/o/r")
            .expect("valid GitHub fixture remote");
        let locations = [
            (
                "Local",
                GitLoc::Local(std::path::PathBuf::from("/workspace")),
            ),
            (
                "Remote",
                GitLoc::Remote {
                    ssh: thegn_core::remote::SshTarget::plain(
                        "build.example.test".into(),
                        22,
                        false,
                    ),
                    path: "/workspace".into(),
                },
            ),
            (
                "Provider",
                GitLoc::Provider {
                    control_prefix: vec![
                        "sprite".into(),
                        "exec".into(),
                        "-s".into(),
                        "fixture".into(),
                        "--".into(),
                    ],
                    path: "/workspace".into(),
                },
            ),
        ];
        let credentials = [
            ("CliManaged", GitlabCredential::CliManaged, false),
            (
                "default-resolved",
                GitlabCredential::Configured {
                    token: SECRET.into(),
                    explicit: false,
                },
                true,
            ),
            (
                "explicit-configured",
                GitlabCredential::Configured {
                    token: SECRET.into(),
                    explicit: true,
                },
                true,
            ),
        ];

        for (location_name, loc) in locations {
            for (mode_name, credential, token_in_local) in credentials.iter().cloned() {
                let gitlab = GitlabCi {
                    credential,
                    host: None,
                    ..GitlabCi::default()
                };
                let gitlab_result =
                    gitlab.command(&loc, &gitlab_remote, &["api", "projects/g%2Fr/pipelines"]);
                match gitlab_result {
                    Ok(command) => {
                        let text = command_text(&command);
                        let args = command
                            .get_args()
                            .map(|arg| arg.to_string_lossy().into_owned())
                            .collect::<Vec<_>>()
                            .join(" ");
                        let decoded = decoded_ssh_payloads(&command).join("\n");
                        let debug = format!("{command:?}");
                        let env = command
                            .get_envs()
                            .map(|(key, value)| {
                                (
                                    key.to_string_lossy().into_owned(),
                                    value.map(|value| value.to_string_lossy().into_owned()),
                                )
                            })
                            .collect::<Vec<_>>();
                        let token = env
                            .iter()
                            .find(|(key, _)| key == "GITLAB_TOKEN")
                            .and_then(|(_, value)| value.as_deref());
                        let has_token_key = env
                            .iter()
                            .any(|(key, value)| key == "GITLAB_TOKEN" && value.is_some());
                        let host = env
                            .iter()
                            .find(|(key, _)| key == "GITLAB_HOST")
                            .and_then(|(_, value)| value.as_deref());

                        assert!(
                            !args.contains(SECRET),
                            "{location_name}/{mode_name}: {args}"
                        );
                        if loc.is_remote() || !token_in_local {
                            assert!(
                                !debug.contains(SECRET),
                                "{location_name}/{mode_name}: {debug}"
                            );
                        }
                        assert_eq!(host, Some(gitlab_remote.host.as_str()));
                        if loc.is_remote() {
                            assert!(
                                decoded.contains(&format!("--hostname={}", gitlab_remote.host)),
                                "{location_name}/{mode_name}: {decoded}"
                            );
                            assert!(
                                !text.contains(SECRET),
                                "{location_name}/{mode_name}: {text}"
                            );
                            assert!(
                                !text.contains(AMBIENT),
                                "{location_name}/{mode_name}: {text}"
                            );
                            assert!(!has_token_key);
                            assert!(
                                !decoded.contains(SECRET) && !decoded.contains(AMBIENT),
                                "{location_name}/{mode_name}: {decoded}"
                            );
                        } else if token_in_local {
                            assert_eq!(token, Some(SECRET));
                        } else {
                            assert!(!has_token_key);
                            assert!(!text.contains(SECRET));
                        }
                    }
                    Err(error) => {
                        assert!(loc.is_remote());
                        assert_eq!(mode_name, "explicit-configured");
                        let message = error.to_string();
                        assert!(message.contains("cannot be forwarded"));
                        assert!(!message.contains(SECRET));
                    }
                }

                let github = GithubCi {
                    remote: Some(github_remote.clone()),
                    cancel: Arc::new(AtomicBool::new(false)),
                    deadline: None,
                };
                let command = github
                    .command(&loc, &["run", "list"])
                    .unwrap_or_else(|error| panic!("{location_name}/{mode_name}: {error}"));
                let text = command_text(&command);
                let env = command
                    .get_envs()
                    .map(|(key, value)| {
                        (
                            key.to_string_lossy().into_owned(),
                            value.map(|value| value.to_string_lossy().into_owned()),
                        )
                    })
                    .collect::<Vec<_>>();
                let gh_host = env
                    .iter()
                    .find(|(key, _)| key == "GH_HOST")
                    .and_then(|(_, value)| value.as_deref());
                let gh_repo = env
                    .iter()
                    .find(|(key, _)| key == "GH_REPO")
                    .and_then(|(_, value)| value.as_deref());
                let expected_gh_repo =
                    format!("{}/{}", github_remote.host, github_remote.repository);
                assert_eq!(gh_host, Some(github_remote.host.as_str()));
                assert_eq!(gh_repo, Some(expected_gh_repo.as_str()));
                assert!(
                    !env.iter()
                        .any(|(key, _)| { key == "GH_TOKEN" || key == "GITHUB_TOKEN" })
                );
                assert!(
                    !text.contains(SECRET),
                    "{location_name}/{mode_name}: {text}"
                );
                assert!(
                    !text.contains(AMBIENT),
                    "{location_name}/{mode_name}: {text}"
                );
            }
        }
    }

    #[test]
    fn ci_authority_userinfo_never_becomes_a_pinned_host() {
        let misleading = "https://gitlab.example.test@evil.test/g/r";
        assert!(parse_gitlab_remote(misleading).is_none());
        assert!(parse_github_remote(misleading).is_none());
        assert_eq!(system_from_remote_host(misleading), None);
    }
}

#[cfg(test)]
#[path = "ci_transport_tests.rs"]
mod transport_tests;

#[cfg(test)]
mod kind_coverage_tests {
    use super::*;

    /// Every `CiProviderKind` value either builds a client or is `reserved`
    /// — the provider-seams rule, pinned for this seam. `auto`/`none` are
    /// selectors rather than providers and resolve per worktree, so they are
    /// exercised by `resolve_system` tests instead.
    #[test]
    fn every_ci_kind_is_implemented_or_reserved() {
        crate::seam::kind_coverage(|k: CiProviderKind| match k {
            CiProviderKind::Auto | CiProviderKind::None => Some(None),
            explicit => system_for_kind(explicit)
                .and_then(client_for_system)
                .map(Some),
        });
    }
}
