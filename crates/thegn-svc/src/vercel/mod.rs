//! Vercel Sandbox provider (`provider = "vercel"`): an HTTP control plane,
//! exec over the command API and the `/interactive` WebSocket through the
//! `thegn vercel-exec` self-bridge, and fly-style spend safety (an
//! intent-before-create ledger, an account fingerprint and a lifetime reaper).
//!
//! The thegn sandbox id is the Vercel sandbox **name**; the session id changes
//! on every resume and is resolved per call (cached in-process only).

use std::fmt::Write as _;
pub mod client;
mod egress;
pub mod files;
pub mod job;
pub mod login;
pub mod pty;
pub mod stream;
pub mod usage;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use futures_util::future::BoxFuture;
use thegn_core::vercel::api::{self, SandboxView, Scope, SessionStatus};
use thegn_core::vercel::egress::NetworkLists;
use thegn_core::vercel::usage::{SessionUsage, SnapshotUsage};
use thegn_core::vercel::{admit, policy};

use crate::provider::{
    ExecKind, InventoryReport, PolicyRule, ProviderEgress, RemoteProvider, SandboxHandle,
    SandboxInfo,
};
use crate::vps::registry;
use client::checked_name;

/// The ledger `provider` value and the account-fingerprint kind.
const LEDGER_PROVIDER: &str = "vercel";
/// The stable error text for a stopped sandbox under [`Wake::Never`]; the
/// `vercel-exec` bridge maps it to exit 75.
pub const STOPPED_TEXT: &str = "vercel sandbox stopped";
/// The most list pages one inventory read follows; a hit is `Partial`.
const MAX_LIST_PAGES: usize = 50;
/// How long a resume (or a pending session) may take to reach `running`.
const RESUME_BUDGET: Duration = Duration::from_secs(120);
/// The status poll interval while waiting for `running`.
const POLL_INTERVAL: Duration = Duration::from_secs(2);
/// How long an accepted delete may take to become visible as gone.
const DESTROY_CONFIRM_BUDGET: Duration = Duration::from_secs(30);
/// The captured-output cap of a one-shot command.
const EXEC_OUT_CAP: usize = 4 << 20;

fn append_vercel_stderr(mut out: String, code: i32, stderr: &str) -> String {
    if code == 0 || stderr.is_empty() {
        return out;
    }
    write!(out, "\n[stderr, last {} bytes]\n{}", stderr.len(), stderr)
        .expect("writing to String cannot fail");
    out
}

/// The legal vCPU counts.
const LEGAL_VCPUS: [u32; 6] = [1, 2, 4, 8, 16, 32];

/// Whether a call may resume a stopped sandbox (which buys compute).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wake {
    /// Resume a stopped sandbox if needed (explicit open, interactive panes).
    Allow,
    /// Never resume: a stopped sandbox is an error (chrome reads, reaper).
    Never,
}

/// The Vercel API token. Redacted `Debug`; no `Display`/`Serialize`. Sent only
/// as the `Authorization` header to the validated `api_base` authority.
pub struct VercelToken(zeroize::Zeroizing<String>);

impl VercelToken {
    pub fn new(token: String) -> Self {
        VercelToken(zeroize::Zeroizing::new(token))
    }

    /// The raw token, for the `Authorization` header only.
    pub(crate) fn expose(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Debug for VercelToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("VercelToken(<redacted>)")
    }
}

/// Everything needed to drive one Vercel env.
#[derive(Debug)]
pub struct VercelSpec {
    /// Control-plane base (empty ⇒ [`thegn_core::vercel::api::DEFAULT_API_BASE`]).
    pub api_base: String,
    pub token: VercelToken,
    /// The configured secret ref name (value-free account identity).
    pub credential_ref: String,
    pub scope: Scope,
    /// The sandbox name this provider creates (empty for inventory-only use).
    pub name: String,
    pub vcpus: u32,
    pub image: Option<String>,
    pub region: Option<String>,
    pub max_instances: u32,
    pub max_lifetime_secs: u64,
    /// `[env.<name>.provider] interactive_host_suffixes` (empty ⇒ defaults).
    pub interactive_host_suffixes: Vec<String>,
    /// `[env.<name>.provider] model_credentials` (admitted: `none`/`upload`).
    pub model_credentials: thegn_core::config::ModelCredentials,
    /// The resolved egress allow list ([`thegn_core::vercel::egress::resolve`]):
    /// empty ⇒ deny-all, `["*"]` ⇒ allow-all. Applied on create and resume.
    pub egress: Vec<String>,
}

/// The control-plane calls the provider makes. [`client::VercelClient`] is the
/// production implementation; unit tests substitute an in-memory fake.
trait Api: Send + Sync {
    fn create<'a>(&'a self, body: &'a serde_json::Value) -> BoxFuture<'a, Result<SandboxView>>;
    fn get<'a>(&'a self, name: &'a str, resume: bool)
    -> BoxFuture<'a, Result<Option<SandboxView>>>;
    fn list_page<'a>(
        &'a self,
        cursor: Option<&'a str>,
        name_prefix: &'a str,
    ) -> BoxFuture<'a, Result<(Vec<SandboxView>, Option<String>)>>;
    fn delete<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<()>>;
    fn stop<'a>(&'a self, session: &'a str) -> BoxFuture<'a, Result<()>>;
    fn extend<'a>(
        &'a self,
        session: &'a str,
        ms: u64,
    ) -> BoxFuture<'a, Result<client::ExtendOutcome>>;
    fn set_network_policy<'a>(
        &'a self,
        name: &'a str,
        body: &'a serde_json::Value,
    ) -> BoxFuture<'a, Result<()>>;
    fn network_policy<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFuture<'a, Result<Option<api::ObservedPolicy>>>;
    fn run_wait<'a>(
        &'a self,
        session: &'a str,
        body: &'a serde_json::Value,
        out_cap: usize,
    ) -> BoxFuture<'a, Result<(i32, Vec<u8>)>>;
    fn run_wait_with_stderr<'a>(
        &'a self,
        session: &'a str,
        body: &'a serde_json::Value,
        out_cap: usize,
    ) -> BoxFuture<'a, Result<(i32, Vec<u8>, String)>> {
        Box::pin(async move {
            let (code, out) = self.run_wait(session, body, out_cap).await?;
            Ok((code, out, String::new()))
        })
    }
    fn run_detached<'a>(
        &'a self,
        session: &'a str,
        body: &'a serde_json::Value,
    ) -> BoxFuture<'a, Result<String>>;
    fn logs<'a>(
        &'a self,
        session: &'a str,
        cmd: &'a str,
    ) -> BoxFuture<'a, Result<client::LogStream>>;
    fn interactive<'a>(
        &'a self,
        session: &'a str,
    ) -> BoxFuture<'a, Result<client::InteractiveTicket>>;
    fn fs_write_targz<'a>(
        &'a self,
        session: &'a str,
        cwd: &'a str,
        targz: Vec<u8>,
    ) -> BoxFuture<'a, Result<()>>;
    fn fs_read<'a>(
        &'a self,
        session: &'a str,
        path: &'a str,
        cap: usize,
    ) -> BoxFuture<'a, Result<Option<Vec<u8>>>>;
    fn fs_mkdir<'a>(&'a self, session: &'a str, path: &'a str) -> BoxFuture<'a, Result<()>>;
    fn snapshots_for<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<(Vec<String>, bool)>>;
    fn delete_snapshot<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<()>>;
    /// The current session's usage (a GET; never resumes).
    fn usage<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<SessionUsage>>>;
    /// The sandbox's snapshots with sizes and status.
    fn snapshot_usage<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFuture<'a, Result<(Vec<SnapshotUsage>, bool)>>;
}

impl Api for client::VercelClient {
    fn create<'a>(&'a self, body: &'a serde_json::Value) -> BoxFuture<'a, Result<SandboxView>> {
        Box::pin(client::VercelClient::create(self, body))
    }
    fn get<'a>(
        &'a self,
        name: &'a str,
        resume: bool,
    ) -> BoxFuture<'a, Result<Option<SandboxView>>> {
        Box::pin(client::VercelClient::get(self, name, resume))
    }
    fn list_page<'a>(
        &'a self,
        cursor: Option<&'a str>,
        name_prefix: &'a str,
    ) -> BoxFuture<'a, Result<(Vec<SandboxView>, Option<String>)>> {
        Box::pin(client::VercelClient::list_page(self, cursor, name_prefix))
    }
    fn delete<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(client::VercelClient::delete(self, name))
    }
    fn stop<'a>(&'a self, session: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(client::VercelClient::stop(self, session))
    }
    fn extend<'a>(
        &'a self,
        session: &'a str,
        ms: u64,
    ) -> BoxFuture<'a, Result<client::ExtendOutcome>> {
        Box::pin(client::VercelClient::extend(self, session, ms))
    }
    fn set_network_policy<'a>(
        &'a self,
        name: &'a str,
        body: &'a serde_json::Value,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(client::VercelClient::set_network_policy(self, name, body))
    }
    fn network_policy<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFuture<'a, Result<Option<api::ObservedPolicy>>> {
        Box::pin(client::VercelClient::network_policy(self, name))
    }
    fn run_wait<'a>(
        &'a self,
        session: &'a str,
        body: &'a serde_json::Value,
        out_cap: usize,
    ) -> BoxFuture<'a, Result<(i32, Vec<u8>)>> {
        Box::pin(client::VercelClient::run_wait(self, session, body, out_cap))
    }
    fn run_wait_with_stderr<'a>(
        &'a self,
        session: &'a str,
        body: &'a serde_json::Value,
        out_cap: usize,
    ) -> BoxFuture<'a, Result<(i32, Vec<u8>, String)>> {
        Box::pin(client::VercelClient::run_wait_with_stderr(
            self, session, body, out_cap,
        ))
    }
    fn run_detached<'a>(
        &'a self,
        session: &'a str,
        body: &'a serde_json::Value,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(client::VercelClient::run_detached(self, session, body))
    }
    fn logs<'a>(
        &'a self,
        session: &'a str,
        cmd: &'a str,
    ) -> BoxFuture<'a, Result<client::LogStream>> {
        Box::pin(client::VercelClient::logs(self, session, cmd))
    }
    fn interactive<'a>(
        &'a self,
        session: &'a str,
    ) -> BoxFuture<'a, Result<client::InteractiveTicket>> {
        Box::pin(client::VercelClient::interactive(self, session))
    }
    fn fs_write_targz<'a>(
        &'a self,
        session: &'a str,
        cwd: &'a str,
        targz: Vec<u8>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(client::VercelClient::fs_write_targz(
            self, session, cwd, targz,
        ))
    }
    fn fs_read<'a>(
        &'a self,
        session: &'a str,
        path: &'a str,
        cap: usize,
    ) -> BoxFuture<'a, Result<Option<Vec<u8>>>> {
        Box::pin(client::VercelClient::fs_read(self, session, path, cap))
    }
    fn fs_mkdir<'a>(&'a self, session: &'a str, path: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(client::VercelClient::fs_mkdir(self, session, path))
    }
    fn snapshots_for<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<(Vec<String>, bool)>> {
        Box::pin(client::VercelClient::snapshots_for(self, name))
    }
    fn delete_snapshot<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(client::VercelClient::delete_snapshot(self, id))
    }
    fn usage<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<SessionUsage>>> {
        Box::pin(client::VercelClient::usage(self, name))
    }
    fn snapshot_usage<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFuture<'a, Result<(Vec<SnapshotUsage>, bool)>> {
        Box::pin(client::VercelClient::snapshot_usage(self, name))
    }
}

/// Serializes vercel creates in this process, so two concurrent creates
/// cannot both pass the remote hard-cap count before either reserves.
static CREATE_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

/// Removes a freshly reserved intent unless creation reached the POST (the
/// `_at` twin of `registry::IntentGuard`, bound to this provider's ledger dir).
struct IntentGuard {
    dir: PathBuf,
    name: String,
    armed: bool,
}

impl IntentGuard {
    fn preserve(&mut self) {
        self.armed = false;
    }
}

impl Drop for IntentGuard {
    fn drop(&mut self) {
        if self.armed {
            registry::remove_at(&self.dir, &self.name);
        }
    }
}

/// The admission `VercelProvider::new` runs: scope ids, the sandbox name (when
/// set) and the vCPU count. Errors carry a field and a fixed reason only.
fn admit_spec(spec: &VercelSpec) -> Result<()> {
    if !admit::valid_team_id(spec.scope.team_id.trim()) {
        bail!("vercel: provider.team_id must look like team_<alphanumeric>");
    }
    if !admit::valid_project_id(spec.scope.project_id.trim()) {
        bail!("vercel: provider.project_id must look like prj_<alphanumeric>");
    }
    if !spec.name.is_empty() && !admit::valid_sandbox_name(&spec.name) {
        bail!("vercel: the sandbox name is not a valid vercel sandbox name");
    }
    if !LEGAL_VCPUS.contains(&spec.vcpus) {
        bail!("vercel: provider.size must be one of 1, 2, 4, 8, 16 or 32 vCPUs");
    }
    Ok(())
}

/// A clear message when a refused create names the plan's vCPU limit (Hobby
/// allows at most 4; the API answers `resources.vcpus should be <= 4`), so the
/// operator sees which setting to lower rather than a bare HTTP 400.
fn vcpu_limit_hint(err: &anyhow::Error, configured: u32) -> Option<String> {
    let text = format!("{err:#}");
    let at = text.find("vcpus should be <=")?;
    let limit: String = text[at + "vcpus should be <=".len()..]
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    let limit = limit.parse::<u32>().ok()?;
    Some(format!(
        "vercel: create refused: provider.size = {configured} exceeds this plan's limit of \
         {limit} vCPUs; set provider.size to {limit} or less (or upgrade the Vercel plan)"
    ))
}

/// The HTTP status a control-plane error carries, if it names one: a
/// `reqwest` status in the chain, else a 3-digit code after `(`, `HTTP ` or
/// `status ` in the rendered text (`… failed (422 Unprocessable Entity)`).
fn error_status(err: &anyhow::Error) -> Option<u16> {
    for cause in err.chain() {
        if let Some(status) = cause
            .downcast_ref::<reqwest::Error>()
            .and_then(reqwest::Error::status)
        {
            return Some(status.as_u16());
        }
    }
    let text = format!("{err:#}");
    for marker in ["HTTP ", "(", "status "] {
        let mut rest = text.as_str();
        while let Some(at) = rest.find(marker) {
            rest = &rest[at + marker.len()..];
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            if digits.len() == 3 {
                return Result::ok(digits.parse());
            }
        }
    }
    None
}

/// A definite client-side rejection of a create: the request was refused, so
/// no resource exists. 408/429 are transient (the create may still land) and
/// 409 means a sandbox with this name already exists (perhaps ours), so none of
/// those count.
fn definite_create_rejection(err: &anyhow::Error) -> bool {
    error_status(err)
        .is_some_and(|code| (400..500).contains(&code) && ![408, 409, 429].contains(&code))
}

/// Env keys a sandbox command may receive: terminal identity and `THEGN_*`
/// context, never anything credential-shaped. Everything else is dropped. The
/// one allowlist: every env map entering a sandbox (one-shot and detached
/// commands, the PTY start frame, provisioning steps, and the `vercel-exec`
/// bridge's host env) passes it.
pub fn env_key_allowed(key: &str) -> bool {
    if matches!(key, "TERM" | "LANG" | "LC_ALL" | "LC_CTYPE" | "COLORTERM") {
        return true;
    }
    // The command body's key shape (`[A-Z_][A-Z0-9_]*`): a key it would
    // refuse is dropped here rather than failing the whole command.
    if !key.starts_with("THEGN_")
        || !key
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        return false;
    }
    // `CAPABILITY`: the worker dispatch capability (`THEGN_DISPATCH_CAPABILITY`)
    // is a bearer secret for the host daemon and must never reach a sandbox.
    ![
        "TOKEN",
        "SECRET",
        "KEY",
        "PASSWORD",
        "CREDENTIAL",
        "AUTH",
        "CAPABILITY",
    ]
    .iter()
    .any(|deny| key.contains(deny))
}

/// Whether `key` names the configured token ref (`VERCEL_TOKEN`, or the tail
/// of a scheme-prefixed ref such as `env:MY_VAR`).
fn names_token_ref(key: &str, token_ref: &str) -> bool {
    let token_ref = token_ref.trim();
    !token_ref.is_empty()
        && (key == token_ref || token_ref.rsplit(':').next().is_some_and(|tail| tail == key))
}

/// The allowlisted subset of `env`, also dropping the configured Vercel token
/// ref name (`token_ref`); dropped keys are traced by name only. The one
/// exception: `CLAUDE_CONFIG_DIR`/`CODEX_HOME` pass when the value is a path
/// under `/dev/shm/thegn-login-` (the `upload` login dir; a path, not a
/// secret).
pub(crate) fn env_allowlisted(env: &[(String, String)], token_ref: &str) -> Vec<(String, String)> {
    let mut kept = Vec::new();
    let mut dropped = Vec::new();
    for (key, value) in env {
        if (env_key_allowed(key) || login::login_env_allowed(key, value))
            && !names_token_ref(key, token_ref)
        {
            kept.push((key.clone(), value.clone()));
        } else {
            dropped.push(key.as_str());
        }
    }
    if !dropped.is_empty() {
        tracing::debug!(keys = ?dropped, "vercel: dropped env keys outside the allowlist");
    }
    kept
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

/// Whether `view` carries this controller's ownership tag, read through the
/// same [`policy::tags_prove_ours`] the reaper uses (so the value compared is
/// exactly what `create` wrote via [`policy::tags_for`]). The sandbox name is
/// not part of the proof: env sandbox names are user templates
/// (`{repo}-{worktree}-{hash}` by default), not a fixed prefix.
fn is_ours(view: &SandboxView, controller: &str) -> bool {
    admit::valid_sandbox_name(&view.name) && policy::tags_prove_ours(&view.tags, controller, "")
}

fn status_text(status: SessionStatus) -> String {
    format!("{status:?}").to_ascii_lowercase()
}

/// The fleet row for one listed sandbox. Every network number is checked.
fn sandbox_info(view: &SandboxView) -> SandboxInfo {
    SandboxInfo {
        id: view.name.clone(),
        name: Some(view.name.clone()),
        state: Some(status_text(view.status)),
        size: view
            .vcpus
            .filter(|vcpus| LEGAL_VCPUS.contains(vcpus))
            .map(policy::size_key),
        region: view.region.clone(),
        created_at_ms: view.created_at_ms.filter(|ms| *ms > 0),
    }
}

/// The ledger `created_at` (unix seconds) from a provider `createdAt` in ms.
fn created_at_secs(created_at_ms: Option<i64>) -> i64 {
    created_at_ms
        .filter(|ms| *ms > 0)
        .and_then(|ms| ms.checked_div(1000))
        .filter(|secs| *secs > 0)
        .unwrap_or_else(thegn_core::util::now)
}

/// The Vercel provider. The token lives only in `client`; `spec.token` is
/// emptied at construction.
pub struct VercelProvider {
    spec: VercelSpec,
    client: client::VercelClient,
    owner: Option<String>,
    worktree: Option<String>,
    /// name -> current session id and its plan-ceiling warning state.
    sessions: Mutex<HashMap<String, SessionState>>,
    /// name -> when its current session times out.
    expiry: Mutex<HashMap<String, Expiry>>,
    /// name -> the network policy last applied by this process.
    policies: Mutex<HashMap<String, AppliedPolicy>>,
    /// name -> the resume this process made whose effective policy has not been
    /// accepted yet. A session merely found running is never in here, so a read
    /// cannot replace a policy another process narrowed (THE-4664).
    egress_owed: Mutex<HashMap<String, u64>>,
    /// Numbers the entries of `egress_owed`, so a slow request for an earlier
    /// resume cannot settle a later one.
    resumes: AtomicU64,
    /// The ledger directory (`None` ⇒ `registry::dir()`).
    ledger_dir: Option<PathBuf>,
    poll: Duration,
    destroy_budget: Duration,
    #[cfg(test)]
    fake: Option<std::sync::Arc<dyn Api>>,
}

/// Sandbox absence can be confirmed even when later snapshot cleanup fails.
pub struct DeleteWithSnapshotsReport {
    /// Whether the sandbox was confirmed absent before snapshot cleanup.
    pub confirmed_absent: bool,
    /// Whether this call issued a DELETE and confirmed the sandbox gone.
    /// `false` when it was already absent at the first GET; after an ambiguous
    /// create, that may only mean the create is not visible yet.
    pub delete_confirmed: bool,
    /// Snapshot cleanup status, kept separate so callers can retire local
    /// sandbox state while still reporting cleanup failures.
    pub snapshot_cleanup: Result<()>,
}

/// One applied network policy: the domains sent to Vercel, and the lists they
/// were computed from (what a read-back reports as rules).
#[derive(Clone)]
struct AppliedPolicy {
    domains: Vec<String>,
    lists: NetworkLists,
}

struct SessionState {
    id: String,
    ceiling_warned: bool,
}

/// What is known about when one session times out, in unix ms.
struct Expiry {
    session: String,
    /// Used only until the control plane reports an expiry. A session this
    /// process did not start is guessed as already due, so a keep-alive extends
    /// early rather than late (the lifetime ceiling still bounds it).
    guess_ms: i64,
    /// The latest expiry the control plane reported.
    reported_ms: Option<i64>,
    /// Where this process's acknowledged extensions of a reported expiry lead.
    /// Kept apart from `reported_ms`, because a report may already include an
    /// extension whose reply is still pending.
    extended_ms: Option<i64>,
}

impl Expiry {
    fn at_ms(&self) -> i64 {
        self.reported_ms.map_or(self.guess_ms, |reported| {
            self.extended_ms
                .map_or(reported, |extended| extended.max(reported))
        })
    }
}

impl VercelProvider {
    pub fn new(mut spec: VercelSpec) -> Result<Self> {
        admit_spec(&spec)?;
        let token = std::mem::replace(&mut spec.token, VercelToken::new(String::new()));
        let base = if spec.api_base.trim().is_empty() {
            thegn_core::vercel::api::DEFAULT_API_BASE.to_string()
        } else {
            spec.api_base.trim().to_string()
        };
        let client = client::VercelClient::new(&base, token, spec.scope.clone())?
            .with_interactive_hosts(spec.interactive_host_suffixes.clone());
        Ok(VercelProvider {
            spec,
            client,
            owner: None,
            worktree: None,
            sessions: Mutex::new(HashMap::new()),
            expiry: Mutex::new(HashMap::new()),
            policies: Mutex::new(HashMap::new()),
            egress_owed: Mutex::new(HashMap::new()),
            resumes: AtomicU64::new(0),
            ledger_dir: None,
            poll: POLL_INTERVAL,
            destroy_budget: DESTROY_CONFIRM_BUDGET,
            #[cfg(test)]
            fake: None,
        })
    }

    /// A provider driving `fake` instead of the HTTP client, with its ledger
    /// at `ledger_dir`.
    #[cfg(test)]
    fn with_client_for_test(
        spec: VercelSpec,
        fake: std::sync::Arc<dyn Api>,
        ledger_dir: PathBuf,
    ) -> Result<Self> {
        let mut provider = Self::new(spec)?;
        provider.fake = Some(fake);
        provider.ledger_dir = Some(ledger_dir);
        provider.poll = Duration::from_millis(1);
        provider.destroy_budget = Duration::from_millis(50);
        Ok(provider)
    }

    fn api(&self) -> &dyn Api {
        #[cfg(test)]
        if let Some(fake) = self.fake.as_deref() {
            return fake;
        }
        &self.client
    }

    fn ledger_dir(&self) -> PathBuf {
        self.ledger_dir.clone().unwrap_or_else(registry::dir)
    }

    #[must_use]
    pub fn with_owner(mut self, owner: String) -> Self {
        self.owner = Some(owner);
        self
    }

    /// Bind capacity diagnostics and ledger records to the originating worktree.
    #[must_use]
    pub fn with_worktree(mut self, worktree: String) -> Self {
        self.worktree = Some(worktree);
        self
    }

    pub fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
    }

    fn api_base(&self) -> &str {
        let base = self.spec.api_base.trim();
        if base.is_empty() {
            thegn_core::vercel::api::DEFAULT_API_BASE
        } else {
            base
        }
    }

    /// Value-free account fingerprint for the ledger: the API authority, team
    /// and project, and the credential ref name (never the token).
    pub fn account(&self) -> Result<String> {
        let authority = crate::provider::authority_key(self.api_base())?;
        let scope = format!(
            "{authority}/{}/{}",
            self.spec.scope.team_id.trim(),
            self.spec.scope.project_id.trim()
        );
        Ok(registry::account_fingerprint(
            LEDGER_PROVIDER,
            &scope,
            &self.spec.credential_ref,
        ))
    }

    async fn controller(&self) -> Result<String> {
        tokio::task::spawn_blocking(crate::vps::controller::controller_id)
            .await
            .context("vercel: controller id worker failed")?
    }

    /// Our controller-tagged sandboxes from the paged project listing (no name
    /// prefix: names are user templates). A page cap hit is `Partial`; a
    /// failed or looping listing is `Unknown`.
    async fn listed(&self, controller: &str) -> crate::vps::Inventory<SandboxView> {
        use crate::vps::{Inventory, PartialReason};
        let mut rows: Vec<SandboxView> = Vec::new();
        let mut seen = BTreeSet::new();
        let mut cursors = HashSet::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_LIST_PAGES {
            let (page, next) = match self.api().list_page(cursor.as_deref(), "").await {
                Ok(page) => page,
                Err(error) => {
                    if crate::provider::is_provider_auth_expired(&error) {
                        return Inventory::UnknownError(error);
                    }
                    return Inventory::Unknown(format!(
                        "vercel: sandbox listing failed: {error:#}"
                    ));
                }
            };
            for view in page {
                if !is_ours(&view, controller) {
                    continue;
                }
                if !seen.insert(view.name.clone()) {
                    return Inventory::Partial {
                        rows,
                        reason: PartialReason::DuplicateId,
                    };
                }
                rows.push(view);
            }
            match next {
                None => return Inventory::Complete(rows),
                Some(next) => {
                    if !cursors.insert(next.clone()) {
                        return Inventory::Unknown(
                            "vercel: sandbox listing repeated a cursor".into(),
                        );
                    }
                    cursor = Some(next);
                }
            }
        }
        Inventory::Partial {
            rows,
            reason: PartialReason::PageCap,
        }
    }

    /// Our sandbox names (the `list()` view).
    pub async fn list_inventory(&self) -> crate::vps::Inventory<String> {
        let controller = match self.controller().await {
            Ok(controller) => controller,
            Err(error) => return crate::vps::Inventory::Unknown(format!("{error:#}")),
        };
        self.listed(&controller).await.map_rows(|view| view.name)
    }

    /// `thegn fleet` inventory. Never creates or resumes.
    pub async fn sandbox_inventory(&self) -> Result<InventoryReport> {
        let controller = self.controller().await?;
        let listed = self.listed(&controller).await;
        InventoryReport::from_inventory(listed.map_rows(|view| sandbox_info(&view)))
    }

    /// Track `session` as current. `reported` is the expiry the control plane
    /// gave for it, if any.
    fn remember_session(
        &self,
        name: &str,
        session: &str,
        started_here: bool,
        reported: Option<i64>,
    ) {
        let mut sessions = self.sessions.lock().unwrap();
        let fresh_session = sessions.get(name).is_none_or(|known| known.id != session);
        if fresh_session {
            sessions.insert(
                name.to_string(),
                SessionState {
                    id: session.to_string(),
                    ceiling_warned: false,
                },
            );
        }
        drop(sessions);
        let mut expiry = self.expiry.lock().unwrap();
        match expiry.get_mut(name) {
            // Another process may have extended it. Never move a report back: a
            // reply that predates an extend would buy a second one.
            Some(known) if !started_here && known.session == session => {
                known.reported_ms = known.reported_ms.max(reported);
            }
            _ => {
                let guess_ms = if started_here {
                    now_ms().saturating_add(policy::INITIAL_TIMEOUT_MS as i64)
                } else {
                    now_ms()
                };
                let fresh = Expiry {
                    session: session.to_string(),
                    guess_ms,
                    reported_ms: reported,
                    extended_ms: None,
                };
                expiry.insert(name.to_string(), fresh);
            }
        }
    }

    /// Whether the tracked session has too little time left to wait one
    /// [`policy::EXTEND_CHECK_SECS`] interval before the first keep-alive check.
    fn session_near_expiry(&self, name: &str) -> bool {
        let floor = now_ms().saturating_add(policy::EXTEND_WHEN_REMAINING_MS as i64);
        self.expiry
            .lock()
            .unwrap()
            .get(name)
            .is_none_or(|known| known.at_ms() < floor)
    }

    fn forget_session(&self, name: &str) {
        self.forget_observed_session(name);
        self.egress_owed.lock().unwrap().remove(name);
    }

    /// `forget_session` for a read that saw the sandbox stopped. An owed policy
    /// stays owed: a resume whose answer was lost may still take effect.
    fn forget_observed_session(&self, name: &str) {
        self.sessions.lock().unwrap().remove(name);
        self.expiry.lock().unwrap().remove(name);
    }

    /// Whether a session-scoped request was refused because the session stopped
    /// before the provider accepted the request.
    pub(crate) fn is_session_stopped(error: &anyhow::Error) -> bool {
        error.downcast_ref::<client::SessionStopped>().is_some()
    }

    /// The current session id for `name`, resuming only under
    /// [`Wake::Allow`]. A pending session is waited for (it is already
    /// billing); a stopped one under [`Wake::Never`] is [`STOPPED_TEXT`].
    pub async fn session_for(&self, name: &str, wake: Wake) -> Result<String> {
        checked_name(name)?;
        let deadline = tokio::time::Instant::now() + RESUME_BUDGET;
        let mut resumed = false;
        loop {
            let view = self
                .api()
                .get(name, false)
                .await?
                .ok_or_else(|| anyhow!("vercel: sandbox {name} not found"))?;
            match view.status {
                SessionStatus::Running => {
                    if let Some(session) = view.session_id.as_deref() {
                        self.settle_owed_egress(name).await?;
                        self.remember_session(name, session, resumed, view.expires_at_ms);
                        return Ok(session.to_string());
                    }
                }
                SessionStatus::Pending => {}
                SessionStatus::Stopped | SessionStatus::Failed | SessionStatus::Aborted => {
                    if wake == Wake::Never {
                        self.forget_observed_session(name);
                        bail!(STOPPED_TEXT);
                    }
                    if !resumed {
                        resumed = true;
                        self.forget_session(name);
                        // Owed before the request: it may start the sandbox
                        // even if its answer is lost or this future is dropped.
                        // Settled once the session is seen running.
                        let resume = self.resumes.fetch_add(1, Ordering::Relaxed);
                        self.egress_owed
                            .lock()
                            .unwrap()
                            .insert(name.to_string(), resume);
                        let view = match self.api().get(name, true).await {
                            Ok(Some(view)) => view,
                            Ok(None) => {
                                self.cancel_owed_egress(name, resume);
                                bail!("vercel: sandbox {name} not found on resume");
                            }
                            Err(error) => {
                                if error.downcast_ref::<client::SnapshotExpired>().is_some() {
                                    self.cancel_owed_egress(name, resume);
                                }
                                return Err(error);
                            }
                        };
                        if view.status == SessionStatus::Running
                            && let Some(session) = view.session_id.as_deref()
                        {
                            self.settle_owed_egress(name).await?;
                            self.remember_session(name, session, true, view.expires_at_ms);
                            return Ok(session.to_string());
                        }
                    }
                }
                SessionStatus::Stopping | SessionStatus::Snapshotting | SessionStatus::Unknown => {
                    if wake == Wake::Never {
                        self.forget_observed_session(name);
                        bail!(STOPPED_TEXT);
                    }
                }
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("vercel: sandbox {name} did not reach running within 120s");
            }
            tokio::time::sleep(self.poll).await;
        }
    }

    /// Drop the debt of `resume`, which definitely started nothing.
    fn cancel_owed_egress(&self, name: &str, resume: u64) {
        let mut debts = self.egress_owed.lock().unwrap();
        if debts.get(name) == Some(&resume) {
            debts.remove(name);
        }
    }

    /// Send the effective egress policy of a sandbox this process resumed, once
    /// it is running, so the resumed session never runs on a stale policy. A
    /// failure is an error: the sandbox is not handed out, and the next
    /// `session_for` on this provider tries again until the policy is applied.
    /// A session this process merely found running is left alone: its policy may
    /// be narrower on purpose (a model login, THE-4664).
    async fn settle_owed_egress(&self, name: &str) -> Result<()> {
        if !self.egress_owed.lock().unwrap().contains_key(name) {
            return Ok(());
        }
        let applied = async {
            let lists = self.recorded_lists(name).await?.unwrap_or_default();
            let domains = self.effective_egress(&lists)?;
            self.send_policy(name, domains, lists).await
        };
        applied
            .await
            .context("vercel: applying the egress policy on resume failed")
    }

    /// The one effective egress policy of a sandbox running with `lists`: the
    /// env's `egress` + `egress_allow` + allowed - blocked hosts.
    fn effective_egress(&self, lists: &NetworkLists) -> Result<Vec<String>> {
        lists
            .effective(&self.spec.egress)
            .map_err(|e| anyhow!("vercel: {e}"))
    }

    /// Send `domains` to sandbox `name` and its session (the two stay equal),
    /// and settle the resume it covers.
    async fn send_policy(
        &self,
        name: &str,
        domains: Vec<String>,
        lists: NetworkLists,
    ) -> Result<()> {
        let owed = self.egress_owed.lock().unwrap().get(name).copied();
        let body = api::network_policy_body(&domains);
        if let Err(error) = self.api().set_network_policy(name, &body).await {
            self.policies.lock().unwrap().remove(name);
            return Err(error);
        }
        self.policies
            .lock()
            .unwrap()
            .insert(name.to_string(), AppliedPolicy { domains, lists });
        let mut debts = self.egress_owed.lock().unwrap();
        if owed.is_some() && debts.get(name).copied() == owed {
            debts.remove(name);
        }
        Ok(())
    }

    /// Record the `[sandbox]` network lists sandbox `name` runs with, so every
    /// later resume (from any process on this host) sends them too.
    pub async fn record_network_lists(
        &self,
        name: &str,
        allow: &[String],
        block: &[String],
    ) -> Result<()> {
        self.write_lists(name, NetworkLists::new(allow, block))
            .await
    }

    /// Whether `observed` is the policy of a sandbox running with `lists`: the
    /// effective one, or the narrower one a model-login upload left in place.
    fn runs_with(&self, lists: &NetworkLists, observed: &api::ObservedPolicy) -> Result<bool> {
        let expected =
            observed_from_body(&api::network_policy_body(&self.effective_egress(lists)?))?;
        if observed_matches(observed, &expected) {
            return Ok(true);
        }
        Ok(
            self.spec.model_credentials == thegn_core::config::ModelCredentials::Upload
                && matches!(
                    observed,
                    api::ObservedPolicy::Custom { allowed_domains: Some(domains) }
                        if lists.is_login_narrowed(domains)
                ),
        )
    }

    async fn write_lists(&self, name: &str, lists: NetworkLists) -> Result<()> {
        let (dir, name) = (self.ledger_dir(), name.to_string());
        tokio::task::spawn_blocking(move || egress::write_at(&dir, &name, &lists))
            .await
            .context("vercel: network list worker failed")?
    }

    async fn recorded_lists(&self, name: &str) -> Result<Option<NetworkLists>> {
        let (dir, name) = (self.ledger_dir(), name.to_string());
        tokio::task::spawn_blocking(move || egress::read_at(&dir, &name))
            .await
            .context("vercel: network list worker failed")?
    }

    /// Drop the recorded lists of a sandbox that is gone. A leftover is
    /// harmless: the next create of the same name replaces it.
    async fn forget_lists(&self, name: &str) {
        let (dir, owned) = (self.ledger_dir(), name.to_string());
        let removed = tokio::task::spawn_blocking(move || egress::remove_at(&dir, &owned)).await;
        match removed {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::debug!(sandbox = %name, "vercel: network list removal failed: {error:#}");
            }
            Err(error) => {
                tracing::debug!(sandbox = %name, "vercel: network list worker failed: {error:#}");
            }
        }
    }

    /// Resume a stopped sandbox.
    pub async fn resume(&self, name: &str) -> Result<()> {
        self.session_for(name, Wake::Allow).await.map(|_| ())
    }

    /// The session for an interactive open (PTY or stream). Unlike
    /// `session_for(.., Wake::Allow)`, it never resumes a stopped sandbox past its
    /// lifetime ceiling: an auto-respawned pane would otherwise buy a fresh session
    /// at every timeout, unattended. File transfer (`thegn env pull`) still may.
    pub(crate) async fn interactive_session(&self, name: &str) -> Result<String> {
        checked_name(name)?;
        if let Some(view) = self.api().get(name, false).await?
            && !matches!(view.status, SessionStatus::Running | SessionStatus::Pending)
        {
            let cap_ms = i64::try_from(policy::max_lifetime_secs(self.spec.max_lifetime_secs))
                .unwrap_or(i64::MAX)
                .saturating_mul(1000);
            // An unknown creation time (absent or <= 0, as every other caller
            // reads it) cannot prove the sandbox is past the ceiling, so it is
            // resumed like a sandbox with no createdAt at all.
            if view
                .created_at_ms
                .filter(|c| *c > 0)
                .is_some_and(|c| now_ms().saturating_sub(c) >= cap_ms)
            {
                bail!(
                    "vercel: sandbox {name} is past its max_lifetime_secs ceiling and is not resumed for a terminal; `thegn env pull` to recover work, then destroy it or raise max_lifetime_secs"
                );
            }
        }
        self.session_for(name, Wake::Allow).await
    }

    /// Stop the current session (compute to $0; the filesystem persists).
    /// Never resumes; an already stopped or missing sandbox is success.
    pub async fn stop_session(&self, name: &str) -> Result<()> {
        checked_name(name)?;
        let Some(view) = self.api().get(name, false).await? else {
            self.forget_session(name);
            return Ok(());
        };
        if matches!(view.status, SessionStatus::Running | SessionStatus::Pending)
            && let Some(session) = view.session_id.as_deref()
        {
            self.api().stop(session).await?;
        }
        self.forget_session(name);
        Ok(())
    }

    /// Extend the session timeout when due (bridge and one-shot exec). `Some(ms)` is the
    /// extension made; `None` = not due, not running, unbounded by a known
    /// creation time, or at the plan ceiling (warned once per session).
    pub async fn extend_if_due(&self, name: &str) -> Result<Option<u64>> {
        checked_name(name)?;
        let Some(view) = self.api().get(name, false).await? else {
            return Ok(None);
        };
        let (SessionStatus::Running, Some(session)) = (view.status, view.session_id.as_deref())
        else {
            return Ok(None);
        };
        self.remember_session(name, session, false, view.expires_at_ms);
        if self
            .sessions
            .lock()
            .unwrap()
            .get(name)
            .is_some_and(|state| state.id == session && state.ceiling_warned)
        {
            return Ok(None);
        }
        // Without a creation time the lifetime ceiling cannot bound us.
        let Some(created_at_ms) = view.created_at_ms.filter(|ms| *ms > 0) else {
            return Ok(None);
        };
        let now = now_ms();
        // A GET just saw this session Running, so it has not expired: an estimate in
        // the past is stale bookkeeping, not expiry. The lifetime ceiling still bounds it.
        let (est, reported) = self
            .expiry
            .lock()
            .unwrap()
            .get(name)
            .map_or((now, false), |known| {
                (known.at_ms().max(now), known.reported_ms.is_some())
            });
        let Some(ms) = policy::next_extension(
            now,
            est,
            created_at_ms,
            policy::max_lifetime_secs(self.spec.max_lifetime_secs),
        ) else {
            return Ok(None);
        };
        match self.api().extend(session, ms).await? {
            client::ExtendOutcome::Extended => {
                if let Some(stored) = self.expiry.lock().unwrap().get_mut(name)
                    && stored.session == session
                {
                    // Extend from the same base the due check used: a stale
                    // estimate in the past would stay too early, and concurrent
                    // successful extends must each advance the estimate. An
                    // extend of a mere guess stays a guess, so the next report
                    // replaces it.
                    let step = i64::try_from(ms).unwrap_or(i64::MAX);
                    let advance = |from: i64| from.max(est).saturating_add(step);
                    if reported {
                        stored.extended_ms = Some(advance(stored.extended_ms.unwrap_or(est)));
                    } else {
                        stored.guess_ms = advance(stored.guess_ms);
                    }
                }
                Ok(Some(ms))
            }
            client::ExtendOutcome::AtCeiling => {
                let mut sessions = self.sessions.lock().unwrap();
                let warned = sessions.get_mut(name).is_some_and(|state| {
                    if state.id == session {
                        let first = !state.ceiling_warned;
                        state.ceiling_warned = true;
                        first
                    } else {
                        false
                    }
                });
                if warned {
                    tracing::warn!(
                        sandbox = %name,
                        "vercel: session timeout is at the plan ceiling; no further extensions"
                    );
                }
                Ok(None)
            }
        }
    }

    /// The env map that may enter this provider's sandboxes: `env` through
    /// `env_allowlisted` with this provider's token ref name.
    pub(crate) fn sandbox_env(&self, env: &[(String, String)]) -> Vec<(String, String)> {
        env_allowlisted(env, &self.spec.credential_ref)
    }

    /// A command body (one-shot when `wait`, else detached) with the env
    /// allowlisted. Refuses before any request.
    pub(crate) fn command_body(
        &self,
        argv: &[String],
        cwd: Option<&str>,
        env: &[(String, String)],
        wait: bool,
    ) -> Result<serde_json::Value> {
        api::command_body(argv, cwd, &self.sandbox_env(env), wait)
            .map_err(|e| anyhow!("vercel: command refused: {e}"))
    }

    /// One `/cmd` run on `session`. With `keep_alive`, the session is checked
    /// every [`policy::EXTEND_CHECK_SECS`] and extended when due; the first
    /// check is immediate only when the session is near (or of unknown) expiry.
    /// Without it, the command never extends the session.
    async fn run_exec_once(
        &self,
        name: &str,
        session: &str,
        body: &serde_json::Value,
        keep_alive: bool,
    ) -> Result<(i32, Vec<u8>, String)> {
        let run = self.api().run_wait_with_stderr(session, body, EXEC_OUT_CAP);
        if !keep_alive {
            return run.await;
        }
        tokio::pin!(run);
        let period = Duration::from_secs(policy::EXTEND_CHECK_SECS);
        let mut first = tokio::time::Instant::now();
        if !self.session_near_expiry(name) {
            first += period;
        }
        let mut check = tokio::time::interval_at(first, period);
        check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                result = &mut run => break result,
                _ = check.tick() => {
                    // A long provisioning step must not outlive its session; the
                    // lifetime ceiling inside `extend_if_due` still bounds the spend.
                    match tokio::time::timeout(std::time::Duration::from_secs(30), self.extend_if_due(name)).await {
                        Ok(Ok(_)) => {}
                        Ok(Err(error)) if error.downcast_ref::<client::SessionGone>().is_some() => return Err(error),
                        Ok(Err(error)) => tracing::debug!(target: "thegn::vercel", sandbox = %name, error = %format!("{error:#}"), "vercel: session keep-alive check failed"),
                        Err(_) => tracing::debug!(target: "thegn::vercel", sandbox = %name, "vercel: session keep-alive check timed out"),
                    }
                }
            }
        }
    }

    /// One-shot command: `(exit_code, output)`. The env is allowlisted.
    /// A refusal because the session stopped (`client::SessionStopped`: the command never
    /// started) resolves the session again and retries once under `Wake::Allow` (the SDK's
    /// withResume rule). Only [`Wake::Allow`] keeps the session alive while the command
    /// runs: under [`Wake::Never`] (a chrome read) it buys no session time.
    pub async fn run_exec(
        &self,
        name: &str,
        argv: &[String],
        cwd: Option<&str>,
        env: &[(String, String)],
        wake: Wake,
    ) -> Result<(i32, String)> {
        let body = self.command_body(argv, cwd, env, true)?;
        let keep_alive = wake == Wake::Allow;
        let mut retried = false;
        loop {
            let session = self.session_for(name, wake).await?;
            match self.run_exec_once(name, &session, &body, keep_alive).await {
                Err(error) if error.downcast_ref::<client::SessionStopped>().is_some() => {
                    self.forget_session(name);
                    if wake == Wake::Never {
                        bail!(STOPPED_TEXT);
                    }
                    if retried {
                        return Err(error);
                    }
                    retried = true;
                }
                result => {
                    let (code, out, stderr) = result?;
                    let out = String::from_utf8_lossy(&out).into_owned();
                    return Ok((code, append_vercel_stderr(out, code, &stderr)));
                }
            }
        }
    }

    /// Delete the sandbox, then every snapshot of it (404-tolerant). Never
    /// checkpoints first.
    pub async fn delete_with_snapshots(&self, name: &str) -> Result<()> {
        let report = self.delete_with_snapshots_report(name).await?;
        report.snapshot_cleanup
    }

    /// Delete a sandbox and report its confirmed absence separately from
    /// snapshot cleanup, which may fail after the sandbox is already gone.
    pub async fn delete_with_snapshots_report(
        &self,
        name: &str,
    ) -> Result<DeleteWithSnapshotsReport> {
        let (report, _record) = self.delete_with_snapshots_record(name).await?;
        Ok(report)
    }

    async fn delete_with_snapshots_record(
        &self,
        name: &str,
    ) -> Result<(DeleteWithSnapshotsReport, Option<registry::VpsRecord>)> {
        checked_name(name)?;
        let record = self.checked_ledger_record(name).await?;
        let mut delete_confirmed = false;
        match self.api().get(name, false).await? {
            Some(view) => {
                let controller = self.controller().await?;
                if !is_ours(&view, &controller) {
                    bail!(
                        "vercel: refusing to delete {name}: it does not carry this thegn controller's tag"
                    );
                }
                self.api().delete(name).await?;
                self.confirm_gone(name).await?;
                delete_confirmed = true;
            }
            None => {
                // Already gone: only clear snapshots of a name our ledger holds.
                if record.is_none() {
                    self.forget_session(name);
                    return Ok((
                        DeleteWithSnapshotsReport {
                            confirmed_absent: true,
                            delete_confirmed: false,
                            snapshot_cleanup: Ok(()),
                        },
                        None,
                    ));
                }
            }
        }
        self.forget_session(name);
        self.policies.lock().unwrap().remove(name);
        self.forget_lists(name).await;
        let snapshot_cleanup = async {
            let (snapshots, complete) = self.api().snapshots_for(name).await?;
            let mut failed = 0usize;
            let mut auth_error = None;
            for id in &snapshots {
                if let Err(error) = self.api().delete_snapshot(id).await {
                    tracing::warn!(sandbox = %name, "vercel: snapshot delete failed: {error:#}");
                    if crate::provider::is_provider_auth_expired(&error) && auth_error.is_none() {
                        auth_error = Some(error);
                    }
                    failed = failed.saturating_add(1);
                }
            }
            if let Some(error) = auth_error {
                return Err(error.context(format!(
                    "vercel: snapshot cleanup for {name} was refused; keeping its ledger record"
                )));
            }
            if failed > 0 {
                bail!(
                    "vercel: {failed} of {} snapshots of {name} could not be deleted",
                    snapshots.len()
                );
            }
            if !complete {
                bail!(
                    "vercel: the snapshot listing of {name} did not finish (page cap or repeated cursor); {} listed snapshots were deleted; run thegn env down again to continue",
                    snapshots.len()
                );
            }
            Ok(())
        }
        .await;
        Ok((
            DeleteWithSnapshotsReport {
                confirmed_absent: true,
                delete_confirmed,
                snapshot_cleanup,
            },
            record,
        ))
    }

    /// Read and validate the ledger record before any teardown branch. A
    /// malformed or unreadable record is an error, never absence; another
    /// provider's record or another Vercel account's record is refused so it
    /// survives for its owner. Legacy empty-account records stay eligible.
    async fn checked_ledger_record(&self, name: &str) -> Result<Option<registry::VpsRecord>> {
        let dir = self.ledger_dir();
        let owned = name.to_string();
        let record = tokio::task::spawn_blocking(move || registry::read_checked_at(&dir, &owned))
            .await
            .context("vercel: ledger worker failed")??;
        if let Some(record) = record.as_ref() {
            if record.provider != LEDGER_PROVIDER {
                bail!(
                    "vercel: refusing to clean up {name}: its ledger record belongs to provider {}; the record is kept",
                    record.provider
                );
            }
            let account = self.account()?;
            if !record.account.is_empty() && record.account != account {
                bail!(
                    "vercel: refusing to clean up {name}: its ledger record belongs to another vercel account (team, project or credential ref changed); the record is kept"
                );
            }
        }
        Ok(record)
    }

    async fn confirm_gone(&self, name: &str) -> Result<()> {
        let deadline = tokio::time::Instant::now() + self.destroy_budget;
        let budget_secs = self.destroy_budget.as_secs();
        loop {
            let Some(view) = self.api().get(name, false).await.with_context(|| {
                format!(
                    "vercel: delete of {name} was accepted but its absence could not be confirmed; its ledger record is kept; retry thegn env down or thegn env reap --provider vercel --apply"
                )
            })?
            else {
                return Ok(());
            };
            if tokio::time::Instant::now() >= deadline {
                bail!(
                    "vercel: delete of {name} was accepted but the sandbox is still present after {}s (status {}); its ledger record is kept; retry thegn env down or thegn env reap --provider vercel --apply",
                    budget_secs,
                    status_text(view.status)
                );
            }
            let now = tokio::time::Instant::now();
            tokio::time::sleep(self.poll.min(deadline - now)).await;
        }
    }

    /// The reaper's read of one sandbox (never resumes).
    pub async fn reaper_view(&self, name: &str) -> Result<Option<SandboxView>> {
        checked_name(name)?;
        self.api().get(name, false).await
    }

    /// Ledger records of vercel sandboxes counting against this account.
    async fn ledger_vercel_records(&self, account: &str) -> Result<Vec<registry::VpsRecord>> {
        let dir = self.ledger_dir();
        let account = account.to_string();
        tokio::task::spawn_blocking(move || {
            registry::list_at(&dir)
                .into_iter()
                .filter(|r| r.provider == LEDGER_PROVIDER)
                .filter(|r| r.account.is_empty() || account.is_empty() || r.account == account)
                .collect::<Vec<_>>()
        })
        .await
        .context("vercel: ledger worker failed")
    }

    /// Retire only the exact record captured before remote cleanup, so a
    /// replacement published meanwhile (even under another provider or
    /// account) survives. No record means nothing to remove.
    async fn retire_record(&self, expected: Option<&registry::VpsRecord>) {
        let Some(expected) = expected.cloned() else {
            return;
        };
        let dir = self.ledger_dir();
        match tokio::task::spawn_blocking(move || {
            registry::remove_record_if_matches_at(&dir, &expected)
        })
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => tracing::debug!(
                "vercel: ledger removal failed; the reaper reconciles the stale record: {error:#}"
            ),
            Err(error) => tracing::debug!(
                "vercel: ledger remove worker failed; the reaper reconciles the stale record: {error:#}"
            ),
        }
    }

    fn at_cap(
        occupied: usize,
        cap: usize,
        holders: impl IntoIterator<Item = registry::VpsRecord>,
    ) -> anyhow::Error {
        let holders = holders
            .into_iter()
            .map(|record| {
                let worktree = if record.worktree.is_empty() {
                    "unknown worktree"
                } else {
                    &record.worktree
                };
                format!(
                    "  - {} — worktree: {}; state: {}; age: {}",
                    record.name,
                    worktree,
                    record.state,
                    age_display(record.created_at)
                )
            })
            .collect::<Vec<_>>();
        let holders = if holders.is_empty() {
            "  - holder details unavailable".to_string()
        } else {
            holders.join("\n")
        };
        anyhow!(
            "vercel: {occupied} managed sandboxes already exist (max_instances = {cap}); \
             stopped or parked sandboxes still count. Holders:\n{holders}\
             \nfree a slot with `thegn env down --worktree <path>`, or raise \
             `[env.<name>.provider] max_instances`"
        )
    }
}

fn age_display(created_at: i64) -> String {
    if created_at <= 0 {
        return "unknown".to_string();
    }
    let age = thegn_core::util::now().saturating_sub(created_at).max(0);
    let days = age / 86_400;
    let hours = (age % 86_400) / 3_600;
    let minutes = (age % 3_600) / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m")
    }
}

impl RemoteProvider for VercelProvider {
    fn create<'a>(&'a self) -> BoxFuture<'a, Result<SandboxHandle>> {
        Box::pin(async move {
            self.create_named(&self.spec.name, policy::INITIAL_TIMEOUT_MS)
                .await
        })
    }

    fn destroy<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            checked_name(id)?;
            let (report, record) = self.delete_with_snapshots_record(id).await?;
            report.snapshot_cleanup?;
            self.retire_record(record.as_ref()).await;
            Ok(())
        })
    }

    fn list<'a>(&'a self) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move { self.list_inventory().await.into_complete() })
    }
}

impl VercelProvider {
    /// Create one managed sandbox called `name` whose session lives for
    /// `timeout_ms`. [`RemoteProvider::create`] is this with the provider's own
    /// name and the interactive default; a selected Job attempt passes its own
    /// per-attempt name and a deadline-derived timeout.
    pub(crate) async fn create_named(&self, name: &str, timeout_ms: u64) -> Result<SandboxHandle> {
        self.create_named_with_lists(name, timeout_ms, NetworkLists::default())
            .await
    }

    /// `create_named` with network lists on top of the env's egress
    /// (a selected Job adds its toolchain hosts).
    pub(crate) async fn create_named_with_lists(
        &self,
        name: &str,
        timeout_ms: u64,
        lists: NetworkLists,
    ) -> Result<SandboxHandle> {
        let name = checked_name(name)?.to_string();
        let egress = self.effective_egress(&lists)?;
        // 1. Controller id (refuses before any request when unreadable).
        let controller = self.controller().await?;
        // 2. The plan and its body, rendered before any ledger write.
        let owner = self.owner.clone().unwrap_or_default();
        let plan = policy::CreatePlan {
            name: name.clone(),
            vcpus: self.spec.vcpus,
            image: self.spec.image.clone(),
            region: self.spec.region.clone(),
            timeout_ms,
            tags: policy::tags_for(&controller, &owner, &crate::vps::host_label()),
            egress,
        };
        let body = api::create_body(&self.spec.scope, &plan);
        if !body.is_object() {
            bail!("vercel: could not render the create body");
        }
        let account = self.account()?;
        let cap = policy::max_instances(self.spec.max_instances) as usize;

        let create_lock = CREATE_LOCK.lock().await;
        // The process-global hard cap: the ledger first (no request at
        // all when it is already full), then the union with the
        // controller-tagged sandboxes Vercel lists, which also sees
        // sandboxes another host created.
        let ledger = self.ledger_vercel_records(&account).await?;
        if ledger.len() >= cap {
            return Err(Self::at_cap(ledger.len(), cap, ledger));
        }
        let remote = match self.listed(&controller).await {
            crate::vps::Inventory::Complete(rows) => rows,
            crate::vps::Inventory::Partial { reason, .. } => {
                bail!(
                    "vercel: cannot count existing sandboxes ({}); refusing to create",
                    reason.message()
                );
            }
            crate::vps::Inventory::Unknown(reason) => {
                bail!("vercel: cannot count existing sandboxes ({reason}); refusing to create");
            }
            crate::vps::Inventory::UnknownError(error) => {
                return Err(
                    error.context("vercel: cannot count existing sandboxes; refusing to create")
                );
            }
        };
        let remote_holders = remote
            .iter()
            .map(|view| registry::VpsRecord {
                name: view.name.clone(),
                provider: LEDGER_PROVIDER.into(),
                state: status_text(view.status),
                instance_id: String::new(),
                ip: String::new(),
                created_at: created_at_secs(view.created_at_ms),
                intent_id: None,
                owner: String::new(),
                account: account.clone(),
                worktree: String::new(),
            })
            .collect::<Vec<_>>();
        let occupied: BTreeSet<String> = ledger
            .iter()
            .map(|record| record.name.clone())
            .chain(remote.into_iter().map(|view| view.name))
            .collect();
        if occupied.len() >= cap {
            let mut holders = ledger;
            holders.extend(remote_holders);
            holders.sort_by(|left, right| left.name.cmp(&right.name));
            holders.dedup_by(|left, right| left.name == right.name);
            return Err(Self::at_cap(occupied.len(), cap, holders));
        }

        // 3. Reserve capacity and publish the intent.
        let dir = self.ledger_dir();
        let intent = registry::VpsRecord {
            name: name.clone(),
            provider: LEDGER_PROVIDER.into(),
            state: "creating".into(),
            instance_id: String::new(),
            ip: String::new(),
            created_at: thegn_core::util::now(),
            intent_id: None,
            owner: owner.clone(),
            account: account.clone(),
            worktree: self.worktree.clone().unwrap_or_default(),
        };
        let reserved_intent = intent.clone();
        let reserve_dir = dir.clone();
        let reserve_result = tokio::task::spawn_blocking(move || {
            // An unresolved `creating` intent may belong to an ambiguous POST
            // that has not landed yet: a same-name retry must not overwrite it
            // (and later retire it) until the reaper has reconciled it.
            registry::reserve_checked_at(
                &reserve_dir,
                &intent,
                cap,
                registry::ReserveScope::Provider(LEDGER_PROVIDER),
                |existing| {
                    if existing.state == "creating" {
                        anyhow::bail!(
                            "an earlier create of {} is unresolved; wait for the reaper to reconcile it before retrying",
                            existing.name
                        );
                    }
                    Ok(())
                },
            )
        })
        .await
        .context("vercel: reservation worker failed")?;
        match reserve_result {
            Ok(()) => {}
            Err(registry::ReserveError::AtCap { occupied, cap }) => {
                let holders = self.ledger_vercel_records(&account).await?;
                return Err(Self::at_cap(occupied, cap, holders));
            }
            Err(error @ registry::ReserveError::OwnedByOther { .. }) => {
                return Err(anyhow!(error));
            }
            Err(error @ registry::ReserveError::OtherAccount { .. }) => {
                return Err(anyhow!(error));
            }
            Err(registry::ReserveError::Store(error)) => {
                return Err(
                    error.context("vercel: could not reserve ledger capacity; refusing to create")
                );
            }
        }
        let mut guard = IntentGuard {
            dir: dir.clone(),
            name: name.clone(),
            armed: true,
        };
        drop(create_lock);
        // Recorded before the request, so it holds whatever status the create
        // answers and whichever process resumes the sandbox.
        self.write_lists(&name, lists).await?;

        // 4. The POST. From here the intent survives unless the create was
        // definitively refused or a cleanup DELETE of a listed sandbox landed.
        guard.preserve();
        let created = match self.api().create(&body).await {
            Ok(view) => view,
            Err(error) if error_status(&error) == Some(409) => {
                // The name already exists (perhaps ours from an earlier
                // attempt, perhaps another host's): never delete it, and
                // keep the intent so the reaper can reconcile it. Our own
                // tagged sandbox (an earlier POST landed before a retry)
                // is adopted instead.
                match self
                    .adopt_conflicting(&name, &controller, &owner, &reserved_intent, &plan.egress)
                    .await
                {
                    Ok(Some(view)) => view,
                    Ok(None) => {
                        return Err(
                            error.context("vercel: a sandbox with this name already exists")
                        );
                    }
                    Err(adopt_error) => {
                        return Err(adopt_error.context(
                            "vercel: a sandbox with this name already exists and could not be adopted",
                        ));
                    }
                }
            }
            Err(error) if definite_create_rejection(&error) => {
                self.retire_record(Some(&reserved_intent)).await;
                let context = vcpu_limit_hint(&error, self.spec.vcpus)
                    .unwrap_or_else(|| "vercel: create refused".to_owned());
                return Err(error.context(context));
            }
            Err(error) => {
                self.cleanup_after_failed_create(&name).await;
                return Err(error.context("vercel: create failed"));
            }
        };

        // 5. Record the ready sandbox.
        let ready = registry::VpsRecord {
            name: name.clone(),
            provider: LEDGER_PROVIDER.into(),
            state: "ready".into(),
            instance_id: name.clone(),
            ip: String::new(),
            created_at: created_at_secs(created.created_at_ms),
            intent_id: None,
            owner,
            account,
            worktree: self.worktree.clone().unwrap_or_default(),
        };
        let write_dir = dir.clone();
        let written = tokio::task::spawn_blocking(move || registry::write_at(&write_dir, &ready))
            .await
            .context("vercel: ledger worker failed")
            .and_then(|r| r);
        if let Err(error) = written {
            self.cleanup_after_failed_create(&name).await;
            return Err(error.context("vercel: could not record the created sandbox"));
        }
        if created.status == SessionStatus::Running
            && let Some(session) = created.session_id.as_deref()
        {
            self.remember_session(&name, session, true, created.expires_at_ms);
        }

        // 6. The handle rides the `vercel-exec` self-bridge.
        Ok(SandboxHandle {
            id: name.clone(),
            exec: ExecKind::Command(vec![
                thegn_core::util::self_exe_str(),
                "vercel-exec".into(),
                name,
                "--".into(),
            ]),
        })
    }

    /// A create answered 409 (the name exists; often our own earlier POST that
    /// landed before a transient failure made `send` retry). `Some(view)` only
    /// when the sandbox carries this controller's (and owner's) tag and the
    /// ledger still holds exactly the `creating` intent this call reserved.
    /// The env's egress is re-applied, because the sandbox may predate a config
    /// change. `None` keeps the refusal.
    async fn adopt_conflicting(
        &self,
        name: &str,
        controller: &str,
        owner: &str,
        intent: &registry::VpsRecord,
        egress: &[String],
    ) -> Result<Option<SandboxView>> {
        let Some(view) = self.api().get(name, false).await? else {
            return Ok(None);
        };
        if view.name != name
            || !is_ours(&view, controller)
            || !policy::tags_prove_ours(&view.tags, controller, owner)
        {
            return Ok(None);
        }
        let dir = self.ledger_dir();
        let read_name = name.to_string();
        let current = tokio::task::spawn_blocking(move || registry::read_at(&dir, &read_name))
            .await
            .context("vercel: ledger worker failed")?;
        let ours = current.is_some_and(|r| {
            r.state == "creating"
                && r.provider == LEDGER_PROVIDER
                && r.owner == intent.owner
                && r.account == intent.account
                && r.created_at == intent.created_at
        });
        if !ours {
            return Ok(None);
        }
        self.api()
            .set_network_policy(name, &api::network_policy_body(egress))
            .await
            .context("vercel: applying the egress policy to the adopted sandbox failed")?;
        tracing::info!(sandbox = %name, "vercel: create answered 409 for our own sandbox; adopting it");
        Ok(Some(view))
    }

    /// After a create POST that may have taken effect: best-effort delete,
    /// clearing the intent only when a DELETE of a listed sandbox landed. An
    /// absent sandbox keeps the intent, because the create may still appear;
    /// the reaper's stale-`creating` sweep resolves it. A failed delete keeps
    /// the record so the reaper and `destroy` can reconcile the leak.
    async fn cleanup_after_failed_create(&self, name: &str) {
        match self.delete_with_snapshots_record(name).await {
            Ok((report, record)) if report.delete_confirmed => match report.snapshot_cleanup {
                Ok(()) => self.retire_record(record.as_ref()).await,
                Err(error) => tracing::warn!(
                    sandbox = %name,
                    "vercel: create failed and cleanup DELETE failed; intent record kept for \
                     reconciliation: {error:#}"
                ),
            },
            Ok(_) => tracing::warn!(
                sandbox = %name,
                "vercel: create failed and the sandbox is not visible yet; intent record kept \
                 until the reaper confirms absence"
            ),
            Err(error) => tracing::warn!(
                sandbox = %name,
                "vercel: create failed and cleanup DELETE failed; intent record kept for \
                 reconciliation: {error:#}"
            ),
        }
    }
}

impl ProviderEgress for VercelProvider {
    fn set_network_policy<'a>(
        &'a self,
        id: &'a str,
        allow: &'a [String],
        block: &'a [String],
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            checked_name(id)?;
            let lists = NetworkLists::new(allow, block);
            let domains = self.effective_egress(&lists)?;
            self.send_policy(id, domains, lists).await?;
            self.record_network_lists(id, allow, block).await
        })
    }

    fn get_network_policy<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Vec<PolicyRule>>> {
        Box::pin(async move {
            checked_name(id)?;
            let observed = self
                .api()
                .network_policy(id)
                .await?
                .ok_or_else(|| anyhow!("vercel: sandbox {id} reports no network policy"))?;
            let rules_of = |lists: &NetworkLists| {
                crate::provider::rules_from(&lists.allow, &lists.block).map_err(|e| anyhow!("{e}"))
            };
            let remembered = self.policies.lock().unwrap().get(id).cloned();
            if let Some(applied) = remembered {
                let expected = observed_from_body(&api::network_policy_body(&applied.domains))?;
                if observed_matches(&observed, &expected) {
                    return rules_of(&applied.lists);
                }
                if matches!(
                    (&observed, &expected),
                    (
                        api::ObservedPolicy::Custom {
                            allowed_domains: None
                        },
                        api::ObservedPolicy::Custom { .. }
                    )
                ) {
                    tracing::warn!(
                        sandbox = %id,
                        "vercel: network policy applied, not verified (the provider echoes only the mode)"
                    );
                    return rules_of(&applied.lists);
                }
            }
            if let Some(lists) = self.recorded_lists(id).await?
                && self.runs_with(&lists, &observed)?
            {
                // Another process applied it. Reporting the recorded lists keeps
                // admission from replacing the merged or login-narrowed policy.
                return rules_of(&lists);
            }
            match observed {
                api::ObservedPolicy::DenyAll => Ok(vec![PolicyRule {
                    domain: "*".into(),
                    action: "deny".into(),
                }]),
                api::ObservedPolicy::AllowAll => {
                    crate::provider::rules_from(&["*".into()], &[]).map_err(|e| anyhow!("{e}"))
                }
                api::ObservedPolicy::Custom {
                    allowed_domains: Some(domains),
                } => crate::provider::rules_from(&domains, &[]).map_err(|e| anyhow!("{e}")),
                api::ObservedPolicy::Custom {
                    allowed_domains: None,
                } => Err(anyhow!(
                    "vercel: the provider reports only the policy mode (custom) for {id}; its domain list cannot be read back"
                )),
            }
        })
    }
}

fn observed_from_body(body: &serde_json::Value) -> Result<api::ObservedPolicy> {
    api::parse_policy_value(body).map_err(|error| anyhow!("{error}"))
}

fn observed_matches(observed: &api::ObservedPolicy, expected: &api::ObservedPolicy) -> bool {
    match (observed, expected) {
        (
            api::ObservedPolicy::Custom {
                allowed_domains: Some(observed),
            },
            api::ObservedPolicy::Custom {
                allowed_domains: Some(expected),
            },
        ) => {
            fn canonical_domains(domains: &[String]) -> Option<Vec<String>> {
                let rules = crate::provider::rules_from(domains, &[]).ok()?;
                let mut domains = rules
                    .into_iter()
                    .filter(|rule| rule.action == "allow")
                    .map(|rule| rule.domain)
                    .collect::<Vec<_>>();
                domains.sort();
                Some(domains)
            }
            canonical_domains(observed) == canonical_domains(expected)
        }
        _ => observed == expected,
    }
}

/// The exact domains of a model-login policy: `allow` (already narrowed) minus
/// `block`, in the same grammar as the effective policy but never merged with
/// the env's egress. Refuses a block that Vercel cannot represent beneath an
/// allowed wildcard, and a list that leaves the agent no model host (such as
/// `network_block = ["*"]`): that login could not work.
fn vercel_policy_domains(allow: &[String], block: &[String]) -> Result<Vec<String>> {
    // Entry validation only (IP literals, malformed names).
    crate::provider::rules_from(allow, block).map_err(|e| anyhow!("{e}"))?;
    let domains = NetworkLists::new(&[], block)
        .effective(allow)
        .map_err(|e| anyhow!("vercel: {e}"))?;
    if !domains
        .iter()
        .any(|host| thegn_core::vercel::creds::is_model_egress_host(host))
    {
        bail!(
            "vercel: network_block blocks every model host the agent needs, so its login could \
             not work"
        );
    }
    Ok(domains)
}

#[cfg(test)]
mod conformance_tests;
#[cfg(test)]
mod provider_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vcpu_limit_hint_names_setting_and_limit() {
        let err = anyhow!("create failed (400 Bad Request): resources.vcpus should be <= 4");
        let hint = vcpu_limit_hint(&err, 8).expect("hint");
        assert!(hint.contains("provider.size = 8"), "{hint}");
        assert!(hint.contains("limit of 4 vCPUs"), "{hint}");
        assert!(vcpu_limit_hint(&anyhow!("HTTP 400: bad name"), 8).is_none());
    }

    #[test]
    fn token_debug_is_redacted() {
        let token = VercelToken::new("vcp_secret_value".into());
        let shown = format!("{token:?}");
        assert!(!shown.contains("vcp_secret_value"), "{shown}");
        assert!(shown.contains("redacted"), "{shown}");
    }

    #[test]
    fn listed_build_failure_reaches_remote_row_as_failed() {
        let (views, _) = api::parse_list_page(&serde_json::json!({
            "sandboxes": [{"name": "failed-build", "status": "build_failed"}]
        }))
        .expect("the provider list response parses");
        let info = sandbox_info(&views[0]);
        assert_eq!(info.state.as_deref(), Some("failed"));
        assert_eq!(
            thegn_core::remote_table::RowState::from_provider(info.state.as_deref()),
            thegn_core::remote_table::RowState::Failed
        );
    }

    #[test]
    fn spec_token_is_emptied_into_the_client() {
        let provider = VercelProvider::new(VercelSpec {
            api_base: String::new(),
            token: VercelToken::new("vcp_secret_value".into()),
            credential_ref: "VERCEL_TOKEN".into(),
            scope: Scope {
                team_id: "team_a".into(),
                project_id: "prj_a".into(),
            },
            name: "tg-a".into(),
            vcpus: 2,
            image: None,
            region: None,
            max_instances: 2,
            max_lifetime_secs: 3600,
            interactive_host_suffixes: Vec::new(),
            model_credentials: thegn_core::config::ModelCredentials::None,
            egress: Vec::new(),
        })
        .expect("a valid spec constructs");
        assert_eq!(provider.spec.token.expose(), "");
        assert!(!format!("{:?}", provider.spec).contains("vcp_secret_value"));
        let owned = provider.with_owner("wt-1".into());
        assert_eq!(owned.owner(), Some("wt-1"));
    }

    #[test]
    fn append_vercel_stderr_only_on_failure() {
        assert_eq!(append_vercel_stderr("out".into(), 0, "err"), "out");
        assert_eq!(append_vercel_stderr("out".into(), 1, ""), "out");
        assert_eq!(
            append_vercel_stderr("out".into(), 1, "err"),
            "out\n[stderr, last 3 bytes]\nerr"
        );
    }
}
