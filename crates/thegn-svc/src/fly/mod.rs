//! Fly.io as a managed-sandbox **provider** — CLI-free (no `flyctl`).
//!
//! A Fly machine is container-native with **no plain public-IP ssh**, so Fly is
//! its own [`crate::provider::Provider`] variant (not a `VpsKind`). But once it
//! is *reachable*, it behaves like a VPS, so this provider deliberately reuses
//! the VPS reachability stack:
//!
//! - **Lifecycle** ([`machines`]) — the Machines REST API drives one app per
//!   sandbox: create app → allocate a dedicated public **IPv4** (via
//!   [`graphql`], the one thing Machines REST lacks) → create a machine whose
//!   [`machines::SSHD_INIT`] brings up sshd with thegn's managed key on a
//!   `tcp/22` service. Destroy deletes the app (cascading the machine + IP).
//! - **Reachability** — plain ssh to the app's IPv4:22, so exec/files reuse the
//!   VPS [`crate::vps::ssh_shim`] and the leak-safety
//!   [`crate::vps::registry`] **verbatim**. No WireGuard, no vendor CLI.
//!
//! A Fly machine is a real Firecracker VM (its own kernel), so the standard
//! provisioning pipeline — nix, direnv, **docker** (with the `vfs` storage driver
//! [`machines::SSHD_INIT`] preconfigures) — runs over ssh exactly as on a VPS.
//! Scale-to-zero is real (a stopped machine bills only for rootfs).

pub mod graphql;
pub mod machines;

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use base64::Engine;
use futures_util::future::BoxFuture;

use crate::provider::{ExecKind, FileEntry, ProviderFiles, RemoteProvider, SandboxHandle};
use crate::vps::{host_label, registry, ssh_shim};
use thegn_core::remote::SshTarget;

/// The ledger `provider` tag for Fly records (kept apart from VPS records that
/// share the same on-disk registry).
const LEDGER_PROVIDER: &str = "fly";
/// The remote user (Fly machines boot as root; sshd admits the injected key).
const FLY_USER: &str = "root";
const FLY_DESTROY_CONFIRM_BUDGET: Duration = Duration::from_secs(30);
const FLY_DESTROY_CONFIRM_POLL: Duration = Duration::from_secs(2);
const FLY_ACCOUNT_KEY: &str = "tg-account";

#[derive(Debug)]
enum FlyGetError {
    Status(reqwest::StatusCode),
    Transport(String),
}

impl fmt::Display for FlyGetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Status(status) => write!(f, "fly GET request failed ({status})"),
            Self::Transport(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for FlyGetError {}

pub(crate) fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[cfg(test)]
pub(crate) fn b64_decode(s: &str) -> Result<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(s)
        .map_err(Into::into)
}

/// Test hook: which thread ran each ledger/custody operation, keyed by sandbox.
#[cfg(test)]
static LEDGER_IO_THREADS: Mutex<Vec<(String, &'static str, std::thread::ThreadId)>> =
    Mutex::new(Vec::new());

#[cfg(test)]
type CustodyRecordPause = (
    String,
    std::sync::Arc<std::sync::Barrier>,
    std::sync::Arc<std::sync::Barrier>,
    std::sync::Arc<std::sync::Barrier>,
);

#[cfg(test)]
static CUSTODY_RECORD_PAUSE: Mutex<Option<CustodyRecordPause>> = Mutex::new(None);

#[cfg(test)]
fn note_ledger_io(name: &str, op: &'static str) {
    LEDGER_IO_THREADS
        .lock()
        .unwrap()
        .push((name.to_string(), op, std::thread::current().id()));
    let pause = CUSTODY_RECORD_PAUSE.lock().unwrap().clone();
    if let Some((target, started, resume, finished)) = pause
        && target == name
    {
        match op {
            "record_authorized" => {
                started.wait();
                resume.wait();
            }
            "record_authorized_complete" => {
                finished.wait();
            }
            _ => {}
        }
    }
}

#[cfg(not(test))]
fn note_ledger_io(_name: &str, _op: &'static str) {}

/// Ledger and custody writes take file locks and fsync: run them on the
/// blocking pool, never on a runtime worker.
async fn off_runtime<T: Send + 'static>(
    what: &'static str,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .with_context(|| format!("fly: {what} worker failed"))?
}

/// The Fly app that hosts one sandbox's machine: one app **per sandbox** so its
/// dedicated IPv4 unambiguously addresses that machine (and destroy = delete the
/// app, releasing the IP). Globally unique (Fly app names are), host- + name-
/// scoped so two hosts never collide.
pub fn app_name(sandbox: &str) -> String {
    format!(
        "tg-{}",
        thegn_core::util::short_hash(&format!("{}-{sandbox}", host_label()), 12)
    )
}

fn ledger_names_for(authority: &str, account: &str, controller: &str) -> Result<Vec<String>> {
    Ok(scoped_fleet_targets_for(authority, account, controller)?
        .into_iter()
        .map(|row| row.id)
        .collect())
}

fn scoped_fleet_targets_for(
    authority: &str,
    account: &str,
    controller: &str,
) -> Result<Vec<FleetTarget>> {
    let scoped = registry::list_scoped_at(&registry::dir())?;
    let legacy = registry::list_checked()?;
    anyhow::ensure!(
        legacy.unreadable.is_empty(),
        "fly: legacy registry inventory contains unreadable evidence"
    );
    let mut rows = scoped
        .into_iter()
        .filter(|row| {
            row.key.provider() == LEDGER_PROVIDER
                && row.key.authority() == authority
                && row.key.account() == account
                && row.key.controller() == controller
        })
        .map(|row| FleetTarget {
            id: row.record.name,
            app: row.key.name().to_owned(),
            ledgered: true,
        })
        .collect::<Vec<_>>();
    rows.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(rows)
}

/// Everything needed to drive one named Fly machine.
#[derive(Clone)]
pub struct FlySpec {
    /// Machines API base (empty ⇒ [`machines::DEFAULT_API_BASE`]).
    pub api_base: String,
    /// Fly GraphQL endpoint (empty ⇒ [`graphql::DEFAULT_GRAPHQL_URL`]).
    pub graphql_url: String,
    pub token: String,
    /// Fly organization slug (empty ⇒ `"personal"`).
    pub org_slug: String,
    /// The machine/sandbox name to manage (the resolved sandbox id).
    pub name: String,
    /// Fly region (empty ⇒ kind default).
    pub region: String,
    /// Fly size preset (empty ⇒ kind default; see [`machines::guest_for_size`]).
    pub size: String,
    /// Image ref (empty ⇒ default stock image; `image:<ref>` or a bare ref).
    pub image: String,
    /// Hard cap on concurrently-managed machines (0 ⇒ default 5).
    pub max_instances: u32,
    /// Ceiling on machine lifetime in seconds (0 ⇒ off).
    pub max_lifetime_secs: u64,
    /// Managed private key path + its OpenSSH public line (as for the VPS shim).
    pub key_path: std::path::PathBuf,
    pub pubkey: String,
    /// Optional iroh call-home injection: when `Some`, the created machine gets
    /// the three `THEGN_*` env vars the baked `tg-agent` reads on boot to dial
    /// home over iroh. `None` ⇒ today's ssh/IPv4-only behavior, unchanged.
    pub iroh: Option<IrohInject>,
    /// Test hook: skip the post-create ssh-readiness wait. Never set outside tests.
    #[doc(hidden)]
    pub skip_ready_wait: bool,
}

impl fmt::Debug for FlySpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlySpec")
            .field("name", &"<redacted>")
            .field("region", &"<redacted>")
            .field("size", &"<redacted>")
            .field("image", &"<redacted>")
            .field("api_base", &"<redacted>")
            .field("graphql_url", &"<redacted>")
            .field("org_slug", &"<redacted>")
            .field("max_instances", &self.max_instances)
            .field("max_lifetime_secs", &self.max_lifetime_secs)
            .field("key_path", &"<redacted>")
            .field("pubkey", &"<redacted>")
            .field("iroh", &self.iroh.as_ref().map(|_| "<redacted>"))
            .field("skip_ready_wait", &self.skip_ready_wait)
            .finish()
    }
}

/// The three iroh call-home values injected into a Fly machine's environment so
/// the baked `tg-agent` (see `nix/fly-sandbox-image.nix`) can reach the
/// compositor. The env-var *keys* come from `thegn_core::iroh_wire`; these are
/// the per-sandbox *values* the host mints at provision time.
#[derive(Clone)]
pub struct IrohInject {
    /// The compositor's stable home EndpointId (the agent's dial target).
    pub home_node: String,
    /// This sandbox's minted, short-lived auth token.
    pub sandbox_auth: String,
    /// Which sandbox the agent serves (the home registry key).
    pub sandbox_id: String,
}

impl fmt::Debug for IrohInject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IrohInject")
            .field("home_node", &"<redacted>")
            .field("sandbox_auth", &"<redacted>")
            .field("sandbox_id", &"<redacted>")
            .finish()
    }
}

impl FlySpec {
    fn api_base(&self) -> Result<String> {
        let b = self.api_base.trim().trim_end_matches('/');
        let base = if b.is_empty() {
            machines::DEFAULT_API_BASE
        } else {
            b
        };
        crate::provider::validate_api_base(base)
            .map_err(|error| anyhow!("fly: api_base refused: {error}"))
    }

    fn graphql_url(&self) -> Result<String> {
        let g = self.graphql_url.trim();
        let base = if g.is_empty() {
            graphql::DEFAULT_GRAPHQL_URL
        } else {
            g
        };
        crate::provider::validate_api_base(base)
            .map_err(|error| anyhow!("fly: graphql_url refused: {error}"))
    }

    fn max_instances(&self) -> usize {
        if self.max_instances == 0 {
            5
        } else {
            self.max_instances as usize
        }
    }

    fn metadata(&self) -> BTreeMap<String, String> {
        let mut m = BTreeMap::new();
        m.insert(machines::MANAGED_KEY.into(), machines::MANAGED_VAL.into());
        m.insert(machines::HOST_KEY.into(), host_label());
        m
    }

    /// Admit every local create input (endpoints, name, region, org, size,
    /// image, guardrails, public key, metadata and iroh injection) through the
    /// shared core grammar. It runs before any ledger write or request, so an
    /// invalid value makes zero remote calls. The admitted spec resolves the
    /// documented defaults and whether the template names a **prebaked** thegn
    /// image (`image:<ref>`, which runs its own sshd) or a stock distro that
    /// gets [`machines::SSHD_INIT`].
    fn admit_static(
        &self,
        metadata: &BTreeMap<String, String>,
    ) -> Result<thegn_core::provider_admission::FlyStaticSpec> {
        let key_path = self
            .key_path
            .to_str()
            .ok_or_else(|| anyhow!("fly: managed key path is not valid UTF-8"))?;
        if key_path.is_empty() || key_path.len() > 4_096 || key_path.chars().any(char::is_control) {
            return Err(anyhow!("fly: managed key path is invalid"));
        }
        thegn_core::provider_admission::admit_fly(thegn_core::provider_admission::FlyInput {
            api_base: &self.api_base,
            graphql_url: &self.graphql_url,
            org_slug: &self.org_slug,
            name: Some(&self.name),
            region: &self.region,
            size: &self.size,
            image: &self.image,
            max_instances: self.max_instances,
            max_lifetime_secs: self.max_lifetime_secs,
            pubkey: Some(&self.pubkey),
            metadata: Some(metadata),
            iroh: self.iroh.as_ref().map(|inject| {
                thegn_core::provider_admission::IrohInjectionInput {
                    home_node: &inject.home_node,
                    sandbox_auth: &inject.sandbox_auth,
                    sandbox_id: &inject.sandbox_id,
                }
            }),
        })
        .map_err(|error| anyhow!("fly: provider spec refused: {error}"))
    }
}

/// The async driver: Machines REST lifecycle + ssh reachability for one machine.
pub struct FlyProvider {
    spec: FlySpec,
    client: reqwest::Client,
    owner: Option<String>,
    credential_ref: Option<String>,
    ips: Mutex<HashMap<String, String>>,
    destroy_budget: Duration,
    destroy_poll: Duration,
}

impl FlyProvider {
    pub fn new(spec: FlySpec) -> Self {
        FlyProvider {
            spec,
            client: crate::provider::provider_http_client(),
            owner: None,
            credential_ref: None,
            ips: Mutex::new(HashMap::new()),
            destroy_budget: FLY_DESTROY_CONFIRM_BUDGET,
            destroy_poll: FLY_DESTROY_CONFIRM_POLL,
        }
    }

    pub fn spec(&self) -> &FlySpec {
        &self.spec
    }

    #[must_use]
    pub fn with_owner(mut self, owner: String) -> Self {
        self.owner = Some(owner);
        self
    }

    pub fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
    }

    #[must_use]
    pub fn with_credential_ref(mut self, credential_ref: &str) -> Self {
        self.credential_ref = Some(credential_ref.to_owned());
        self
    }

    #[must_use]
    pub fn with_destroy_confirm(mut self, budget: Duration, poll: Duration) -> Self {
        self.destroy_budget = budget;
        self.destroy_poll = poll;
        self
    }

    pub fn account(&self) -> Result<String> {
        let authority = crate::provider::authority_key(&self.spec.api_base()?)?;
        let credential_ref = self.credential_ref.as_deref().unwrap_or(&self.spec.token);
        anyhow::ensure!(
            !credential_ref.is_empty(),
            "fly: provider account identity is unavailable"
        );
        Ok(registry::account_fingerprint(
            LEDGER_PROVIDER,
            &authority,
            credential_ref,
        ))
    }

    async fn scoped_key(&self, name: &str) -> Result<registry::ScopedKey> {
        registry::checked_name(name)?;
        let account = self.account()?;
        anyhow::ensure!(
            !account.is_empty(),
            "fly: provider account identity is unavailable"
        );
        let api_base = self.spec.api_base()?;
        let authority = crate::provider::authority_key(&api_base)?;
        let controller = tokio::task::spawn_blocking(crate::vps::controller::controller_id)
            .await
            .context("fly: controller id worker failed")??;
        registry::ScopedKey::new(
            LEDGER_PROVIDER,
            &authority,
            &account,
            &controller,
            &app_name(name),
        )
    }

    async fn check_scoped_owner(
        &self,
        key: &registry::ScopedKey,
        name: &str,
        owner: Option<&str>,
    ) -> Result<()> {
        let owner = owner.map(str::to_owned);
        let key = key.clone();
        let legacy_name = name.to_owned();
        let read_legacy_name = legacy_name.clone();
        let path = registry::dir();
        let read_key = key.clone();
        let (scoped, legacy) = off_runtime("owner check", move || {
            let scoped = registry::read_scoped_at(&path, &read_key)?;
            let legacy = registry::read_checked_at(&path, &read_legacy_name)?;
            Ok::<_, anyhow::Error>((scoped, legacy))
        })
        .await?;
        if let (Some(row), Some(owner)) = (scoped, owner.as_deref()) {
            anyhow::ensure!(
                row.record.owner.is_empty() || row.record.owner == owner,
                "vps registry: sandbox name {legacy_name} is bound to a different worktree; refusing to reuse it"
            );
        }
        let relevant_legacy = legacy.as_ref().filter(|record| {
            record.provider == LEDGER_PROVIDER
                && (record.account.is_empty() || record.account == key.account())
        });
        if let (Some(row), Some(owner)) = (relevant_legacy, owner.as_deref()) {
            anyhow::ensure!(
                row.owner.is_empty() || row.owner == owner,
                "vps registry: sandbox name {legacy_name} is bound to a different worktree; refusing to reuse it"
            );
        }
        if legacy.as_ref().is_some_and(|record| {
            record.provider == LEDGER_PROVIDER
                && (record.account.is_empty() || record.account == key.account())
        }) {
            anyhow::bail!(
                "fly: legacy ledger row for {legacy_name} has ambiguous provider scope; refusing to reuse it"
            );
        }
        Ok(())
    }

    /// Ensure the sandbox exists and is running: the reopen path. An existing
    /// Machine the idle policy parked is started before this returns.
    pub(crate) async fn ensure_exists_scoped(&self, name: &str) -> Result<(bool, String)> {
        let key = self.scoped_key(name).await?;
        let read_key = key.clone();
        let legacy_name = name.to_owned();
        let (scoped, legacy) = off_runtime("ensure ownership read", move || {
            Ok((
                registry::read_scoped_at(&registry::dir(), &read_key)?,
                registry::read_checked(&legacy_name)?,
            ))
        })
        .await?;
        if let (Some(row), Some(owner)) = (scoped.as_ref(), self.owner.as_deref()) {
            anyhow::ensure!(
                row.record.owner.is_empty() || row.record.owner == owner,
                "vps registry: sandbox name {name} is bound to a different worktree; refusing to reuse it"
            );
        }
        let relevant_legacy = legacy.as_ref().filter(|record| {
            record.provider == LEDGER_PROVIDER
                && (record.account.is_empty() || record.account == key.account())
        });
        if let (Some(row), Some(owner)) = (relevant_legacy, self.owner.as_deref()) {
            anyhow::ensure!(
                row.owner.is_empty() || row.owner == owner,
                "vps registry: sandbox name {name} is bound to a different worktree; refusing to reuse it"
            );
        }
        if let Some(row) = scoped {
            anyhow::ensure!(
                row.record.state == "ready",
                "fly: scoped create for {name} is unresolved; refusing duplicate creation"
            );
            let machine = self.owned_machine(name, &key, &row).await?;
            self.wake(name, &machine).await?;
            return Ok((false, name.to_owned()));
        }
        let account = self.account()?;
        anyhow::ensure!(
            legacy
                .as_ref()
                .is_none_or(|record| record.provider != LEDGER_PROVIDER
                    || (!record.account.is_empty() && record.account != account)),
            "fly: legacy ledger row for {name} has ambiguous provider scope; refusing to reuse it"
        );
        anyhow::ensure!(
            self.spec.name == name,
            "fly: configured sandbox name does not match ensure_exists name"
        );
        let handle = self.create().await?;
        Ok((true, handle.id))
    }

    /// The live Machine behind a scoped row, proven to be the recorded one.
    async fn owned_machine(
        &self,
        name: &str,
        key: &registry::ScopedKey,
        row: &registry::ScopedRecord,
    ) -> Result<machines::FlyMachine> {
        let machine = self
            .verify_app_identity(&app_name(name), key.controller())
            .await?;
        anyhow::ensure!(
            machine.id == row.record.instance_id,
            "fly: scoped record for {name} does not match the live provider Machine"
        );
        Ok(machine)
    }

    /// Wake-only reopen for an attach that skips provisioning: bring the
    /// recorded Machine to `started`, and never create one. A sandbox without a
    /// ready scoped record is left alone, with no request sent. `on_wake` runs
    /// before the wait when the Machine is not already running.
    pub async fn wake_existing(&self, name: &str, on_wake: impl FnOnce()) -> Result<()> {
        let key = self.scoped_key(name).await?;
        let read_key = key.clone();
        let row = off_runtime("wake ownership read", move || {
            registry::read_scoped_at(&registry::dir(), &read_key)
        })
        .await?;
        let Some(row) = row.filter(|row| row.record.state == "ready") else {
            return Ok(());
        };
        if let Some(owner) = self.owner.as_deref() {
            anyhow::ensure!(
                row.record.owner.is_empty() || row.record.owner == owner,
                "vps registry: sandbox name {name} is bound to a different worktree; refusing to wake it"
            );
        }
        let machine = self.owned_machine(name, &key, &row).await?;
        if !machine.is_started() {
            on_wake();
        }
        self.wake(name, &machine).await
    }

    /// Whether the sandbox's Machine exists but is neither running nor booting.
    /// Reads the Machines API only: an ssh probe could itself start a parked
    /// Machine. A missing app or Machine is not parked.
    pub async fn is_parked(&self, name: &str) -> Result<bool> {
        registry::checked_name(name)?;
        match self.first_machine(&app_name(name)).await {
            Ok(machine) => Ok(machine
                .is_some_and(|machine| !matches!(machine.state.as_str(), "starting" | "started"))),
            Err(error)
                if matches!(
                    error.downcast_ref::<FlyGetError>(),
                    Some(FlyGetError::Status(status)) if *status == reqwest::StatusCode::NOT_FOUND
                ) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    async fn get_json(&self, url: &str) -> Result<serde_json::Value> {
        self.get_json_timeout(url, crate::provider::CONTROL_TIMEOUT)
            .await
    }

    async fn get_json_priority(&self, url: &str) -> Result<serde_json::Value> {
        self.get_json_timeout_priority(url, crate::provider::CONTROL_TIMEOUT)
            .await
    }

    async fn get_json_timeout(
        &self,
        url: &str,
        timeout: std::time::Duration,
    ) -> Result<serde_json::Value> {
        self.get_json_timeout_with_priority(url, timeout, false)
            .await
    }

    async fn get_json_timeout_priority(
        &self,
        url: &str,
        timeout: std::time::Duration,
    ) -> Result<serde_json::Value> {
        self.get_json_timeout_with_priority(url, timeout, true)
            .await
    }

    async fn get_json_timeout_with_priority(
        &self,
        url: &str,
        timeout: std::time::Duration,
        priority: bool,
    ) -> Result<serde_json::Value> {
        let authority = crate::provider::authority_key(url)?;
        let _permit = if priority {
            crate::provider::CONTROL_GATE
                .acquire_priority(&authority)
                .await?
        } else {
            crate::provider::CONTROL_GATE.acquire(&authority).await?
        };
        let resp = self
            .client
            .get(url)
            .bearer_auth(&self.spec.token)
            .timeout(timeout)
            .send()
            .await
            .map_err(|error| {
                FlyGetError::Transport(
                    crate::provider::redacted_transport_error("fly", "GET", &error).to_string(),
                )
            })?;
        let status = resp.status();
        if !status.is_success() {
            // The remote error body is neither read nor echoed: it can reflect
            // request values, and allocating it only to discard it is waste.
            // 401 keeps its typed auth-expired error; other statuses stay
            // typed so the start-wait loop can tell transient from fatal.
            if status == reqwest::StatusCode::UNAUTHORIZED {
                return Err(crate::provider::lifecycle_status_error(
                    "fly", "GET", status,
                ));
            }
            return Err(FlyGetError::Status(status).into());
        }
        crate::provider::response_json(resp, "fly", "GET").await
    }

    async fn post_json(&self, url: &str, body: &serde_json::Value) -> Result<serde_json::Value> {
        self.post_json_timeout(url, body, crate::provider::CONTROL_TIMEOUT)
            .await
    }

    async fn post_json_timeout(
        &self,
        url: &str,
        body: &serde_json::Value,
        timeout: std::time::Duration,
    ) -> Result<serde_json::Value> {
        let _permit = crate::provider::CONTROL_GATE
            .acquire(&crate::provider::authority_key(url)?)
            .await?;
        let resp = self
            .client
            .post(url)
            .bearer_auth(&self.spec.token)
            .json(body)
            .timeout(timeout)
            .send()
            .await
            .map_err(|error| crate::provider::redacted_transport_error("fly", "POST", &error))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(crate::provider::lifecycle_status_error(
                "fly", "POST", status,
            ));
        }
        crate::provider::response_json(resp, "fly", "POST").await
    }

    /// A Fly GraphQL call (IP allocation) — bearer auth, error-surfacing.
    async fn graphql(&self, body: &serde_json::Value) -> Result<serde_json::Value> {
        self.post_json(&self.spec.graphql_url()?, body).await
    }

    /// Idempotently ensure the app exists (create on 404, tolerate a concurrent
    /// 409/422 uniqueness win once a follow-up GET confirms the app exists).
    async fn ensure_app(&self, app: &str, org_slug: &str, controller: &str) -> Result<bool> {
        let base = self.spec.api_base()?;
        let app_url = machines::app_url(&base, app);
        match self.get_json(&app_url).await {
            Ok(_) => {
                self.verify_app_identity(app, controller).await?;
                return Ok(false);
            }
            Err(error) if crate::provider::is_provider_auth_expired(&error) => return Err(error),
            Err(_) => {}
        }
        let body = machines::create_app_body(app, org_slug);
        match self.post_json(&machines::apps_url(&base), &body).await {
            Ok(_) => Ok(true),
            Err(e)
                if e.to_string().contains("failed (409")
                    || e.to_string().contains("failed (422") =>
            {
                // A 422 also covers real rejections (an invalid org slug):
                // only an app that now exists means a concurrent create won.
                match self.get_json(&app_url).await {
                    Ok(_) => {
                        self.verify_app_identity(app, controller).await?;
                        Ok(false)
                    }
                    Err(error) if error.to_string().contains("failed (404") => {
                        Err(anyhow::Error::new(ConfirmedAppRejection(e)))
                    }
                    Err(error) => Err(error),
                }
            }
            Err(e) => Err(e),
        }
    }

    async fn verify_app_identity(
        &self,
        app: &str,
        controller: &str,
    ) -> Result<machines::FlyMachine> {
        let machine = self.first_machine(app).await?.ok_or_else(|| {
            anyhow!("fly: existing app {app} has no managed Machine proving controller ownership")
        })?;
        let account = self.account()?;
        anyhow::ensure!(
            machine
                .metadata
                .get(crate::vps::CONTROLLER_KEY)
                .is_some_and(|value| value == controller)
                && machine
                    .metadata
                    .get(FLY_ACCOUNT_KEY)
                    .is_some_and(|value| value == &account),
            "fly: existing app {app} belongs to a different or unknown provider identity"
        );
        Ok(machine)
    }

    /// Ownership proof before deleting the app of a scoped row. A pending
    /// create (no Machine id persisted) whose app has no Machine entries is
    /// proven by a scoped reservation marked after its successful app-create
    /// request. Any Machine entry requires the managed-metadata proof.
    async fn verify_destroy_target(
        &self,
        id: &str,
        controller: &str,
        expected: &registry::ScopedRecord,
    ) -> Result<()> {
        let app = app_name(id);
        // `destroying` counts as pending too: a rollback moves the row there
        // before its DELETE, so a retry after a failed DELETE starts from it.
        let pending = expected.record.instance_id.is_empty()
            && expected
                .record
                .intent_id
                .as_deref()
                .is_some_and(|id| id.starts_with("fly-app-created:"))
            && matches!(expected.record.state.as_str(), "creating" | "destroying");
        if pending {
            let url = machines::machines_url(&self.spec.api_base()?, &app);
            match self.get_json(&url).await {
                Ok(body) => {
                    let count = machines::live_machine_count(&body)
                        .map_err(|error| anyhow!("fly: app {app}: {error}"))?;
                    if count == 0 {
                        return Ok(());
                    }
                }
                Err(error) => return Err(error),
            }
        }
        let machine = self.verify_app_identity(&app, controller).await?;
        anyhow::ensure!(
            expected.record.instance_id.is_empty() || machine.id == expected.record.instance_id,
            "fly: scoped record for {id} does not match the live provider Machine"
        );
        Ok(())
    }

    /// Whether the app of a scoped row is already gone: only a definite 404 for
    /// the app itself counts, every other failure is an error. The 404 of a
    /// `creating` row that has not recorded its app-create yet does not count:
    /// its create may still be in flight, and retiring the row would orphan
    /// the new app.
    async fn recorded_app_gone(&self, id: &str, expected: &registry::ScopedRecord) -> Result<bool> {
        let record = &expected.record;
        let in_flight = record.state == "creating"
            && !record
                .intent_id
                .as_deref()
                .is_some_and(|id| id.starts_with("fly-app-created:"));
        let url = machines::app_url(&self.spec.api_base()?, &app_name(id));
        match self.get_json_priority(&url).await {
            Ok(_) => Ok(false),
            Err(error)
                if matches!(
                    error.downcast_ref::<FlyGetError>(),
                    Some(FlyGetError::Status(reqwest::StatusCode::NOT_FOUND))
                ) =>
            {
                Ok(!in_flight)
            }
            Err(error) => Err(error.context(format!(
                "fly destroy {id}: cannot check whether the app exists"
            ))),
        }
    }

    /// Ensure the app has a dedicated IPv4 (reuse an existing one, else allocate).
    async fn ensure_ipv4(&self, app: &str) -> Result<String> {
        if let Some(ip) =
            graphql::parse_app_ipv4(&self.graphql(&graphql::app_ips_query(app)).await?)?
        {
            return Ok(ip);
        }
        graphql::parse_allocated_ipv4(&self.graphql(&graphql::allocate_ipv4(app)).await?)
    }

    /// Typed provider inventory: the Fly inventory is the local ledger; the API
    /// is not listed. A misconfigured API base is `Unknown`; otherwise `Complete`.
    pub async fn list_inventory(&self) -> crate::vps::Inventory<String> {
        let api_base = match self.spec.api_base() {
            Ok(api_base) => api_base,
            Err(error) => return crate::vps::Inventory::Unknown(format!("{error:#}")),
        };
        let account = match self.account() {
            Ok(account) => account,
            Err(error) => return crate::vps::Inventory::Unknown(format!("{error:#}")),
        };
        match tokio::task::spawn_blocking(move || {
            let authority = crate::provider::authority_key(&api_base)?;
            let controller = crate::vps::controller::controller_id()?;
            ledger_names_for(&authority, &account, &controller)
        })
        .await
        {
            Ok(Ok(names)) => crate::vps::Inventory::Complete(names),
            Ok(Err(error)) => crate::vps::Inventory::Unknown(format!("{error:#}")),
            Err(error) => {
                crate::vps::Inventory::Unknown(format!("Fly inventory worker failed: {error}"))
            }
        }
    }

    /// Typed inventory for `thegn fleet`: one row per ledger sandbox, mapped
    /// from its app's live managed machine, plus one row per thegn-named app
    /// in the org listing that the ledger lacks (its id is the app name, so
    /// it joins as an orphan). A ledger sandbox with no live managed machine
    /// is omitted (the sandbox is gone); an unledgered app is kept even then
    /// (it still exists, and may hold a billed IPv4). A failed or malformed
    /// read keeps an id-only row and makes the report `Partial`; a failed
    /// app listing leaves the ledger rows and makes the report `Partial`.
    pub async fn sandbox_inventory(&self) -> Result<crate::provider::InventoryReport> {
        use crate::provider::{InventoryReport, SandboxInfo};
        let base = self.spec.api_base()?;
        let account = self.account()?;
        let inventory_base = base.clone();
        let ledger = tokio::task::spawn_blocking(move || {
            let authority = crate::provider::authority_key(&inventory_base)?;
            let controller = crate::vps::controller::controller_id()?;
            scoped_fleet_targets_for(&authority, &account, &controller)
        })
        .await
        .context("fly: inventory ledger worker failed")??;
        let mut rows = Vec::new();
        let mut failed = Vec::new();
        let listed = match self.list_org_apps(&base).await {
            Ok(apps) => apps,
            Err(reason) => {
                failed.push(format!("app listing: {reason}"));
                Vec::new()
            }
        };
        for target in fleet_targets_with_scoped_ledger(ledger, &listed) {
            let read = self
                .get_json(&machines::machines_url(&base, &target.app))
                .await
                .map_err(|error| format!("{error:#}"))
                .and_then(|body| sandbox_info_from_machines(&target.id, &body));
            match read {
                Ok(Some(info)) => rows.push(info),
                Ok(None) if target.ledgered => {}
                Ok(None) => rows.push(SandboxInfo::id_only(target.id)),
                Err(reason) => {
                    failed.push(format!("{}: {reason}", target.id));
                    rows.push(SandboxInfo::id_only(target.id));
                }
            }
        }
        Ok(if failed.is_empty() {
            InventoryReport::Complete(rows)
        } else {
            InventoryReport::Partial {
                rows,
                reason: failed.join("; "),
            }
        })
    }

    /// The org's thegn-named apps (one gated `GET /apps?org_slug=`; Fly does
    /// not page it, and a `total_apps` mismatch is refused as incomplete).
    async fn list_org_apps(&self, base: &str) -> std::result::Result<Vec<String>, String> {
        let url = machines::org_apps_url(base, &self.spec.org_slug)
            .ok_or_else(|| "the org slug is not a plain slug".to_string())?;
        let body = self
            .get_json(&url)
            .await
            .map_err(|error| format!("{error:#}"))?;
        let names = machines::parse_org_app_names(&body).map_err(str::to_string)?;
        Ok(names
            .into_iter()
            .filter(|name| machines::is_thegn_app_name(name))
            .collect())
    }

    /// All thegn-managed Fly sandboxes this host created (ledger view).
    #[cfg(test)]
    fn ledger_names(&self) -> Result<Vec<String>> {
        let authority = crate::provider::authority_key(&self.spec.api_base()?)?;
        let account = self.account()?;
        let controller = crate::vps::controller::controller_id()?;
        ledger_names_for(&authority, &account, &controller)
    }

    /// Resolve the sandbox's public IPv4: cache → ledger → API (then persist).
    pub async fn resolve_ip(&self, name: &str) -> Result<String> {
        registry::checked_name(name)?;
        let key = self.scoped_key(name).await?;
        let cache_key = serde_json::to_string(&key)?;
        let read_key = key.clone();
        let ledger_name = name.to_owned();
        let record = off_runtime("ledger read", move || {
            note_ledger_io(&ledger_name, "read_scoped");
            registry::read_scoped_at(&registry::dir(), &read_key)
        })
        .await
        .with_context(|| format!("fly: the ledger record for {name} is unreadable"))?;
        if let Some(row) = record.as_ref() {
            anyhow::ensure!(
                row.record.state == "ready",
                "fly: scoped lifecycle for {name} is unresolved; refusing cached or remote resolution"
            );
        }
        if let Some(ip) = self.ips.lock().unwrap().get(&cache_key).cloned()
            && graphql::is_ipv4_literal(&ip)
            && record
                .as_ref()
                .is_some_and(|row| row.record.state == "ready" && row.record.ip == ip)
        {
            return Ok(ip);
        }
        if let Some(rec) = record.as_ref().filter(|r| {
            r.record.provider == LEDGER_PROVIDER
                && r.record.state == "ready"
                && graphql::is_ipv4_literal(&r.record.ip)
        }) {
            self.ips
                .lock()
                .unwrap()
                .insert(cache_key.clone(), rec.record.ip.clone());
            return Ok(rec.record.ip.clone());
        }
        let app = app_name(name);
        let ip = graphql::parse_app_ipv4(&self.graphql(&graphql::app_ips_query(&app)).await?)?
            .ok_or_else(|| anyhow!("fly: sandbox {name} has no dedicated IPv4 yet"))?;
        // Without a scoped ledger row there is nothing to update, so skip the
        // blocking worker and in-memory cache publication.
        if let Some(expected) = record {
            let cache_note_name = name.to_owned();
            let cache_ip = ip.clone();
            let cache_key_for_write = key.clone();
            let cache_committed = match off_runtime("resolve cache write", move || {
                note_ledger_io(&cache_note_name, "resolve_cache_write");
                if expected.record.state != "ready" {
                    return Ok(false);
                }
                let mut replacement = expected.clone();
                replacement.record.ip = cache_ip;
                registry::compare_update_scoped_at(
                    &registry::dir(),
                    &cache_key_for_write,
                    &expected,
                    &replacement,
                )
            })
            .await
            {
                Ok(committed) => committed,
                Err(error) => {
                    tracing::debug!(target: "thegn::fly", %error, name, "registry cache write failed");
                    false
                }
            };
            if cache_committed {
                self.ips.lock().unwrap().insert(cache_key, ip.clone());
            }
        }
        Ok(ip)
    }

    /// Resolve a machine from this configured Fly account without consulting
    /// or updating the shared name-only IP cache.
    pub async fn resolve_ip_readonly(&self, name: &str) -> Result<String> {
        registry::checked_name(name)?;
        let app = app_name(name);
        graphql::parse_app_ipv4(&self.graphql(&graphql::app_ips_query(&app)).await?)?
            .ok_or_else(|| anyhow!("fly: sandbox {name} has no dedicated IPv4 yet"))
    }

    async fn shim(&self, name: &str) -> Result<ssh_shim::SshShim> {
        let key = self.scoped_key(name).await?;
        let read_key = key.clone();
        let owned = off_runtime("ssh ownership read", move || {
            registry::read_scoped_at(&registry::dir(), &read_key)
        })
        .await?;
        anyhow::ensure!(
            owned.as_ref().is_some_and(|row| {
                row.record.state == "ready" && !row.record.instance_id.is_empty()
            }),
            "fly: scoped ready ownership is required before SSH access to {name}"
        );
        let ip = self.resolve_ip(name).await?;
        Ok(ssh_shim::SshShim {
            name: name.to_string(),
            ip,
            user: FLY_USER.into(),
            key_path: self.spec.key_path.clone(),
            scope: Some(key),
        })
    }

    /// Poll a freshly-created machine to `started`. 2s poll, bounded.
    async fn wait_started(&self, app: &str, id: &str) -> Result<()> {
        const BUDGET: std::time::Duration = std::time::Duration::from_secs(120);
        self.wait_started_within(app, id, BUDGET, std::time::Duration::from_secs(2))
            .await
    }

    /// `wait_started` with an explicit budget and poll interval. A
    /// failed status read is retried within the budget: the caller tears the
    /// whole app down on error, so one transient 5xx or timeout must not
    /// destroy a machine that is still booting.
    async fn wait_started_within(
        &self,
        app: &str,
        id: &str,
        budget: std::time::Duration,
        poll: std::time::Duration,
    ) -> Result<()> {
        self.wait_state_within(app, id, &["started"], budget, poll)
            .await
            .map(|_| ())
    }

    /// Poll a machine until it reports one of the states in `want`, within
    /// `budget`. Returns the state it reported.
    async fn wait_state_within(
        &self,
        app: &str,
        id: &str,
        want: &[&str],
        budget: std::time::Duration,
        poll: std::time::Duration,
    ) -> Result<String> {
        let base = self.spec.api_base()?;
        let op_budget = crate::op_budget::OpBudget::start(budget);
        let mut last_error = None;
        loop {
            if op_budget.expired() {
                break;
            }
            let url = machines::machine_url(&base, app, id);
            let result = op_budget
                .within(self.get_json_timeout(
                    &url,
                    op_budget.remaining().min(crate::provider::CONTROL_TIMEOUT),
                ))
                .await;
            match result {
                None => break,
                Some(Ok(body)) => {
                    if let Some(machine) = machines::parse_machine(&body)
                        && want.contains(&machine.state.as_str())
                    {
                        return Ok(machine.state);
                    }
                    last_error = None;
                }
                Some(Err(error)) => {
                    let retry = match error.downcast_ref::<FlyGetError>() {
                        Some(FlyGetError::Status(status)) => {
                            crate::provider::transient_status(*status)
                        }
                        Some(FlyGetError::Transport(_)) => true,
                        None => false,
                    };
                    if retry {
                        last_error = Some(error);
                    } else {
                        return Err(error);
                    }
                }
            }
            if op_budget.expired() {
                break;
            }
            op_budget.pause(poll).await;
        }
        let last = last_error
            .map(|error| format!(" (last status read failed: {error:#})"))
            .unwrap_or_default();
        Err(anyhow!(
            "fly: machine {id} not {} after {}s{last}",
            want.join("/"),
            budget.as_secs()
        ))
    }

    /// Wait until sshd answers over the proxy. The Fly proxy accepts :22 before
    /// the backend is up (and [`machines::SSHD_INIT`] apt-installs sshd, ~40s), so
    /// a bare TCP check is insufficient — probe an actual ssh exec. Bounded.
    async fn wait_reachable(&self, name: &str, ip: &str) -> Result<()> {
        const BUDGET: std::time::Duration = std::time::Duration::from_secs(180);
        let shim = ssh_shim::SshShim {
            name: name.to_string(),
            ip: ip.to_string(),
            user: FLY_USER.into(),
            key_path: self.spec.key_path.clone(),
            scope: Some(self.scoped_key(name).await?),
        };
        let probe = vec!["true".to_string()];
        let budget = crate::op_budget::OpBudget::start(BUDGET);
        loop {
            // `run_exec` returns Ok((255, "")) on an ssh CONNECT failure (ssh's
            // own exit code), so a bare `is_ok()` would pass before sshd is up —
            // gate on the exit code actually being 0.
            match budget.within(shim.run_exec(&probe, None, &[])).await {
                Some(Ok((0, _))) => return Ok(()),
                Some(Ok(_)) | Some(Err(_)) => {}
                // SshShim kills the ssh child on drop, so cancelling this exec
                // bounds the sshd probe without leaving a process behind.
                None => {
                    return Err(anyhow!(
                        "fly: {name} ({ip}) sshd not reachable after {}s",
                        BUDGET.as_secs()
                    ));
                }
            }
            if budget.expired() {
                return Err(anyhow!(
                    "fly: {name} ({ip}) sshd not reachable after {}s",
                    BUDGET.as_secs()
                ));
            }
            budget.pause(std::time::Duration::from_secs(3)).await;
        }
    }

    async fn first_machine(&self, app: &str) -> Result<Option<machines::FlyMachine>> {
        let base = self.spec.api_base()?;
        let body = self.get_json(&machines::machines_url(&base, app)).await?;
        machines::single_live_managed_machine(&body)
            .map_err(|error| anyhow!("fly: app {app}: {error}"))
    }

    /// Stop the machine and wait until it is really `stopped` (scale-to-zero
    /// park). SIGTERM so sshd-as-PID1 actually exits.
    pub async fn stop(&self, name: &str) -> Result<()> {
        self.machine_action(name, "stop", machines::stop_body(), "stopped")
            .await
    }

    /// Start a stopped machine and wait until `started`.
    pub async fn start(&self, name: &str) -> Result<()> {
        self.machine_action(name, "start", serde_json::json!({}), "started")
            .await
    }

    /// Bring an existing Machine back to `started` (a no-op when it already is).
    /// thegn does this itself instead of relying on Fly Proxy's autostart: the
    /// service block leaves `autostart` unset, and Fly's own references disagree
    /// on what an unset value means.
    async fn wake(&self, name: &str, machine: &machines::FlyMachine) -> Result<()> {
        if machine.is_started() {
            return Ok(());
        }
        const SETTLE: std::time::Duration = std::time::Duration::from_secs(60);
        const POLL: std::time::Duration = std::time::Duration::from_secs(2);
        let app = app_name(name);
        tracing::info!(target: "thegn::fly", name, state = %machine.state, "waking parked machine");
        // Fly refuses a start while the Machine is still stopping, so a reopen
        // that races the idle park lets the stop settle first. Another starter
        // (`thegn env up`, a second pane) can win between two polls: accept its
        // progress instead of waiting for a `stopped` that is already past.
        let settled = if machine.state == "stopping" {
            self.wait_state_within(
                &app,
                &machine.id,
                &["stopped", "starting", "started"],
                SETTLE,
                POLL,
            )
            .await?
        } else {
            machine.state.clone()
        };
        match settled.as_str() {
            "started" => {}
            "starting" => self.wait_started(&app, &machine.id).await?,
            _ => {
                if let Err(error) = self.start(name).await {
                    // The other starter can also win between the read and this
                    // request; its boot is as good as ours.
                    match self.first_machine(&app).await {
                        Ok(Some(now))
                            if now.id == machine.id
                                && matches!(now.state.as_str(), "starting" | "started") =>
                        {
                            self.wait_started(&app, &machine.id).await?;
                        }
                        _ => return Err(error),
                    }
                }
            }
        }
        // `started` precedes sshd (the stock image reinstalls it on each boot),
        // and the caller goes straight to ssh: wait for it, as `create` does.
        if !self.spec.skip_ready_wait {
            let ip = self.resolve_ip(name).await?;
            self.wait_reachable(name, &ip).await?;
        }
        Ok(())
    }

    async fn machine_action(
        &self,
        name: &str,
        action: &str,
        body: serde_json::Value,
        want: &str,
    ) -> Result<()> {
        registry::checked_name(name)?;
        let key = self.scoped_key(name).await?;
        self.check_scoped_owner(&key, name, self.owner.as_deref())
            .await?;
        let read_key = key.clone();
        let owned = off_runtime("lifecycle ownership read", move || {
            registry::read_scoped_at(&registry::dir(), &read_key)
        })
        .await?;
        let owned = owned.ok_or_else(|| {
            anyhow!("fly: scoped ready ownership is required before {action} of {name}")
        })?;
        anyhow::ensure!(
            owned.record.state == "ready",
            "fly: scoped ready ownership is required before {action} of {name}"
        );
        let app = app_name(name);
        let m = self.verify_app_identity(&app, key.controller()).await?;
        anyhow::ensure!(
            owned.record.instance_id == m.id,
            "fly: scoped record for {name} does not match the live provider Machine"
        );
        let base = self.spec.api_base()?;
        const BUDGET: std::time::Duration = std::time::Duration::from_secs(90);
        let start = std::time::Instant::now();
        self.post_json_timeout(
            &machines::machine_action_url(&base, &app, &m.id, action),
            &body,
            BUDGET.min(crate::provider::CONTROL_TIMEOUT),
        )
        .await?;
        // Transitions are async (a start 412s while still stopping) and the
        // `/wait` long-poll can return before the machine truly settles — poll
        // the real state.
        loop {
            let remaining = BUDGET.saturating_sub(start.elapsed());
            anyhow::ensure!(
                !remaining.is_zero(),
                "fly: machine {name} not {want} after {}s",
                BUDGET.as_secs()
            );
            let cur = match self
                .get_json_timeout(
                    &machines::machine_url(&base, &app, &m.id),
                    remaining.min(crate::provider::CONTROL_TIMEOUT),
                )
                .await
            {
                Ok(v) => machines::parse_machine(&v)
                    .map(|m| m.state)
                    .unwrap_or_default(),
                Err(error) if crate::provider::is_provider_auth_expired(&error) => {
                    return Err(error);
                }
                Err(_) => String::new(),
            };
            if cur == want {
                return Ok(());
            }
            if start.elapsed() >= BUDGET {
                return Err(anyhow!(
                    "fly: machine {name} not {want} after {}s (state {cur})",
                    BUDGET.as_secs()
                ));
            }
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        }
    }

    /// One-shot exec over ssh — the pipeline's control-plane primitive.
    pub async fn run_exec(
        &self,
        id: &str,
        argv: &[String],
        cwd: Option<&str>,
        env: &[(String, String)],
    ) -> Result<(i32, String)> {
        self.shim(id).await?.run_exec(argv, cwd, env).await
    }

    /// Read-only age reconciliation for the exact persisted managed machine.
    /// A failed read keeps the ledger intact so the next pass can retry.
    pub async fn reaper_creation_time(&self, name: &str, machine_id: &str) -> Result<i64> {
        registry::checked_name(name)?;
        let account = thegn_core::managed_ssh::account_label(&self.spec.key_path);
        let custody = thegn_core::managed_ssh::read("fly", &account, name)
            .context("fly: read persisted managed ownership before age reconciliation")?;
        self.reaper_time_with_custody(name, machine_id, custody, || async {
            self.get_json_priority(&machines::machines_url(
                &self.spec.api_base()?,
                &app_name(name),
            ))
            .await
        })
        .await
    }

    /// Custody admission precedes even the inventory read. Keeping the read
    /// injectable makes absent/mismatched-custody zero-network behavior testable.
    async fn reaper_time_with_custody<F, Fut>(
        &self,
        name: &str,
        machine_id: &str,
        custody: Option<thegn_core::managed_ssh::AuthorizedKeyRecord>,
        read_inventory: F,
    ) -> Result<i64>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<serde_json::Value>>,
    {
        let custody = custody.context(
            "fly: persisted managed ownership is absent; quarantine before inventory read",
        )?;
        anyhow::ensure!(
            custody.provider == "fly"
                && custody.account == thegn_core::managed_ssh::account_label(&self.spec.key_path)
                && custody.instance == name
                && custody.key_path == self.spec.key_path
                && custody.key_fingerprint
                    == thegn_core::managed_ssh::key_fingerprint(&self.spec.pubkey),
            "fly: persisted managed ownership does not match current identity; quarantine before inventory read"
        );
        let inventory = read_inventory().await?;
        let host = host_label();
        if machine_id.is_empty() {
            machines::pending_reaper_creation_time(&inventory, name, &host)
        } else {
            machines::reaper_creation_time(&inventory, name, machine_id, &host)
        }
        .map_err(anyhow::Error::msg)
    }

    /// Delete the Fly app without retiring local ownership records. Reapers use
    /// this boundary so a later route-token revocation failure leaves enough
    /// durable state to retry the complete lifecycle safely.
    pub async fn destroy_remote_only(&self, id: &str) -> Result<()> {
        self.destroy_remote_scoped(id).await.map(|_| ())
    }

    async fn destroy_remote_scoped(&self, id: &str) -> Result<registry::ScopedRecord> {
        registry::checked_name(id)?;
        let scope = self.scoped_key(id).await?;
        let read_scope = scope.clone();
        let expected = off_runtime("scoped ownership read", move || {
            registry::read_scoped_at(&registry::dir(), &read_scope)
        })
        .await?
        .ok_or_else(|| {
            anyhow!("fly: scoped ownership record is absent; refusing to destroy {id}")
        })?;
        let legacy_name = id.to_owned();
        let legacy = off_runtime("legacy ownership check", move || {
            registry::read_checked(&legacy_name)
        })
        .await?;
        if let Some(owner) = self.owner.as_deref() {
            anyhow::ensure!(
                expected.record.owner.is_empty() || expected.record.owner == owner,
                "vps registry: sandbox name {id} is bound to a different worktree; refusing to destroy it"
            );
            if let Some(row) = legacy.as_ref().filter(|record| {
                record.provider == LEDGER_PROVIDER
                    && (record.account.is_empty() || record.account == scope.account())
            }) {
                anyhow::ensure!(
                    row.owner.is_empty() || row.owner == owner,
                    "vps registry: sandbox name {id} is bound to a different worktree; refusing to destroy it"
                );
            }
        }
        anyhow::ensure!(
            legacy
                .as_ref()
                .is_none_or(|record| record.provider != LEDGER_PROVIDER
                    || (!record.account.is_empty() && record.account != scope.account())),
            "fly: ambiguous legacy ownership record exists for {id}; refusing to destroy"
        );
        let custody_account = thegn_core::managed_ssh::account_label(&self.spec.key_path);
        let custody_name = id.to_string();
        off_runtime("custody read", move || {
            note_ledger_io(&custody_name, "read_custody");
            thegn_core::managed_ssh::read("fly", &custody_account, &custody_name)
        })
        .await
        .context("fly: validate managed SSH custody before destroy")?;
        let mut destroying = expected.clone();
        anyhow::ensure!(
            matches!(
                destroying.record.state.as_str(),
                "creating" | "ready" | "destroying"
            ),
            "fly: scoped record for {id} has an unsupported lifecycle state"
        );
        // An app deleted outside thegn (or after a confirmation timeout) has no
        // Machine left to prove ownership with, and nothing left to delete.
        let app_gone = self.recorded_app_gone(id, &expected).await?;
        if !app_gone {
            self.verify_destroy_target(id, scope.controller(), &expected)
                .await?;
        }
        if destroying.record.state != "destroying" {
            destroying.record.state = "destroying".into();
            let transition_key = scope.clone();
            let transition_expected = expected.clone();
            let transition_replacement = destroying.clone();
            anyhow::ensure!(
                off_runtime("destroy admission", move || {
                    registry::compare_update_scoped_at(
                        &registry::dir(),
                        &transition_key,
                        &transition_expected,
                        &transition_replacement,
                    )
                })
                .await?,
                "fly: scoped ownership changed before destroy admission"
            );
        }
        let cache_key = serde_json::to_string(&scope)?;
        self.ips.lock().unwrap().remove(&cache_key);
        if app_gone {
            return Ok(destroying);
        }
        let base = self.spec.api_base()?;
        let url = machines::app_url(&base, &app_name(id));
        const ATTEMPTS: u32 = 3;
        let mut last_status = None;
        for attempt in 0..ATTEMPTS {
            let status = {
                let _permit = crate::provider::CONTROL_GATE
                    .acquire_priority(&crate::provider::authority_key(&url)?)
                    .await?;
                self.client
                    .delete(&url)
                    .bearer_auth(&self.spec.token)
                    .timeout(crate::provider::CONTROL_TIMEOUT)
                    .send()
                    .await
                    .map_err(|error| {
                        crate::provider::redacted_transport_error("fly", "DELETE", &error)
                    })?
                    .status()
            };
            if status == reqwest::StatusCode::NOT_FOUND {
                return Ok(destroying);
            }
            if status.is_success() {
                self.confirm_app_gone(id, &url).await?;
                return Ok(destroying);
            }
            last_status = Some(status);
            if !crate::provider::transient_status(status) {
                break;
            }
            if attempt + 1 < ATTEMPTS {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        }
        Err(match last_status {
            Some(status) => crate::provider::lifecycle_status_error("fly", "DELETE", status)
                .context(format!("fly destroy {id} (HTTP {status})")),
            None => anyhow!("fly destroy {id} failed (no response)"),
        })
    }

    /// Poll `GET /v1/apps/{app}` until 404 (gone), within the budget. A
    /// non-404 answer or a transport error keeps polling; the budget ends it
    /// with an error so local ownership remains available for retry.
    async fn confirm_app_gone(&self, id: &str, url: &str) -> Result<()> {
        let authority = crate::provider::authority_key(url)?;
        let deadline = tokio::time::Instant::now() + self.destroy_budget;
        loop {
            let status = match crate::provider::CONTROL_GATE
                .acquire_priority(&authority)
                .await
            {
                Ok(_permit) => self
                    .client
                    .get(url)
                    .bearer_auth(&self.spec.token)
                    .timeout(crate::provider::CONTROL_TIMEOUT)
                    .send()
                    .await
                    .map(|response| response.status())
                    .map_err(|error| {
                        crate::provider::redacted_transport_error("fly", "GET", &error)
                    }),
                Err(error) => Err(error),
            };
            if status
                .as_ref()
                .is_ok_and(|status| *status == reqwest::StatusCode::NOT_FOUND)
            {
                return Ok(());
            }
            if let Ok(status) = status.as_ref()
                && *status == reqwest::StatusCode::UNAUTHORIZED
            {
                return Err(crate::provider::lifecycle_status_error(
                    "fly",
                    "GET app after DELETE",
                    *status,
                )
                .context(format!("fly destroy {id}: cannot confirm app removal")));
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(anyhow!(
                    "fly: DELETE for {} was accepted but the app still exists after {}s; its record is kept so a later destroy can finish it",
                    id,
                    self.destroy_budget.as_secs()
                ));
            }
            tokio::time::sleep(self.destroy_poll.min(deadline - now)).await;
        }
    }

    /// Retire local key custody and lifecycle registry only after every remote
    /// cleanup step owned by the caller succeeded.
    pub fn retire_destroyed(&self, id: &str) -> Result<()> {
        registry::checked_name(id)?;
        anyhow::bail!("fly: retirement requires the scoped operation snapshot")
    }

    #[cfg(test)]
    async fn retire_destroyed_expected(
        &self,
        id: &str,
        expected: &registry::ScopedRecord,
    ) -> Result<()> {
        registry::checked_name(id)?;
        let key = self.scoped_key(id).await?;
        anyhow::ensure!(
            expected.key == key && expected.record.state == "destroying",
            "fly: destroy retirement requires its admitted scoped snapshot"
        );
        let custody_account = thegn_core::managed_ssh::account_label(&self.spec.key_path);
        let name = id.to_owned();
        let expected = expected.clone();
        let retirement_key = key.clone();
        off_runtime("custody and ledger retirement", move || {
            note_ledger_io(&name, "registry_remove");
            anyhow::ensure!(
                registry::compare_remove_scoped_at(&registry::dir(), &retirement_key, &expected)?,
                "fly: scoped ownership changed before retirement"
            );
            note_ledger_io(&name, "record_revoked");
            thegn_core::managed_ssh::record_revoked("fly", &custody_account, &name)
                .context("fly: retire managed SSH custody")
        })
        .await?;
        self.ips
            .lock()
            .unwrap()
            .remove(&serde_json::to_string(&key)?);
        Ok(())
    }

    /// Retire local create state after remote teardown, keeping disk I/O on the
    /// blocking pool used by the create path.
    async fn retire_destroyed_off_runtime(
        &self,
        id: &str,
        expected: &registry::ScopedRecord,
    ) -> Result<()> {
        registry::checked_name(id)?;
        let name = id.to_string();
        let account = thegn_core::managed_ssh::account_label(&self.spec.key_path);
        let scope = expected.key.clone();
        let cache_key = serde_json::to_string(&scope)?;
        let expected = expected.clone();
        off_runtime("custody and ledger retirement", move || {
            note_ledger_io(&name, "registry_remove");
            anyhow::ensure!(
                registry::compare_remove_scoped_at(&registry::dir(), &scope, &expected)?,
                "fly: scoped ownership changed before retirement"
            );
            note_ledger_io(&name, "record_revoked");
            thegn_core::managed_ssh::record_revoked("fly", &account, &name)
                .context("fly: retire managed SSH custody")?;
            Ok(())
        })
        .await?;
        self.ips.lock().unwrap().remove(&cache_key);
        Ok(())
    }
}

/// Marks an app-create conflict as safe to retire locally only after a GET
/// explicitly confirms that the app is absent.
#[derive(Debug)]
struct ConfirmedAppRejection(anyhow::Error);

impl std::fmt::Display for ConfirmedAppRejection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, formatter)
    }
}

impl std::error::Error for ConfirmedAppRejection {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

impl RemoteProvider for FlyProvider {
    fn create<'a>(&'a self) -> BoxFuture<'a, Result<SandboxHandle>> {
        Box::pin(async move {
            // Every local input is admitted, and the complete machine body is
            // rendered, before the ledger intent, the app, or the billed IPv4.
            let controller = tokio::task::spawn_blocking(crate::vps::controller::controller_id)
                .await
                .context("fly: controller id worker failed")??;
            let mut metadata = self.spec.metadata();
            metadata.insert(crate::vps::CONTROLLER_KEY.into(), controller.clone());
            let admitted = self.spec.admit_static(&metadata)?;
            let name = self.spec.name.clone();
            let account = self.account()?;
            anyhow::ensure!(
                !account.is_empty(),
                "fly: provider account identity is unavailable"
            );
            let authority = crate::provider::authority_key(&self.spec.api_base()?)?;
            metadata.insert(FLY_ACCOUNT_KEY.into(), account.clone());
            let scope = registry::ScopedKey::new(
                LEDGER_PROVIDER,
                &authority,
                &account,
                &controller,
                &app_name(&name),
            )?;
            self.check_scoped_owner(&scope, &name, self.owner.as_deref())
                .await?;
            let body = machines::create_machine_body(
                &name,
                &admitted.region,
                admitted.image.resolve(machines::DEFAULT_IMAGE),
                admitted.size,
                &self.spec.pubkey,
                &metadata,
                admitted.image.is_prebaked(),
                self.spec.iroh.as_ref(),
            );
            // Atomically reserve capacity and publish the intent before a
            // resource-creating call. Locking and ledger I/O stay off the runtime.
            let intent_record = registry::VpsRecord {
                name: name.clone(),
                provider: LEDGER_PROVIDER.into(),
                state: "creating".into(),
                instance_id: String::new(),
                ip: String::new(),
                created_at: thegn_core::util::now(),
                intent_id: Some(registry::new_intent_id()?),
                owner: self.owner.clone().unwrap_or_default(),
                account: account.clone(),
                worktree: String::new(),
            };
            let mut intent = registry::ScopedRecord::new(scope.clone(), intent_record)?;
            let cap = self.spec.max_instances();
            let reservation_name = name.clone();
            let (custody_account, custody_name) = (
                thegn_core::managed_ssh::account_label(&self.spec.key_path),
                name.clone(),
            );
            let key_path = self.spec.key_path.clone();
            let pubkey = self.spec.pubkey.clone();
            let reserve_intent = intent.clone();
            let reserve_result = tokio::task::spawn_blocking(move || {
                registry::reserve_scoped_at(&registry::dir(), &reserve_intent, cap).and_then(|()| {
                    note_ledger_io(&custody_name, "record_authorized");
                    thegn_core::managed_ssh::record_authorized(
                        "fly",
                        &custody_account,
                        &custody_name,
                        &key_path,
                        &pubkey,
                    )
                    .map_err(|error| {
                        note_ledger_io(&reservation_name, "record_revoked");
                        let error = match thegn_core::managed_ssh::record_revoked(
                            "fly",
                            &custody_account,
                            &custody_name,
                        ) {
                            Ok(()) => {
                                note_ledger_io(&reservation_name, "registry_remove");
                                match registry::compare_remove_scoped_at(
                                    &registry::dir(),
                                    &reserve_intent.key,
                                    &reserve_intent,
                                ) {
                                    Ok(true) => error,
                                    Ok(false) => error.context(
                                        "fly: scoped intent changed during custody rollback",
                                    ),
                                    Err(cleanup_error) => error.context(format!(
                                        "fly: scoped intent rollback also failed: {cleanup_error:#}"
                                    )),
                                }
                            }
                            Err(cleanup_error) => error.context(format!(
                                "fly: custody rollback also failed: {cleanup_error:#}"
                            )),
                        };
                        registry::ReserveError::Store(error)
                    })
                    .map(|()| {
                        note_ledger_io(&custody_name, "record_authorized_complete");
                    })
                })
            })
            .await
            .context("fly: reservation worker failed")?;
            match reserve_result {
                Ok(()) => {}
                Err(registry::ReserveError::AtCap { occupied, cap }) => {
                    return Err(anyhow!(
                        "fly: {occupied} managed machines already exist (max_instances = {cap}); \
                         destroy one or raise `[env.<name>.provider] max_instances`"
                    ));
                }
                Err(error @ registry::ReserveError::OwnedByOther { .. }) => {
                    return Err(anyhow!(error));
                }
                Err(error @ registry::ReserveError::OtherAccount { .. }) => {
                    return Err(anyhow!(error));
                }
                Err(registry::ReserveError::Store(error)) => {
                    return Err(
                        error.context("fly: could not reserve ledger capacity; refusing to create")
                    );
                }
            };
            let custody_account = thegn_core::managed_ssh::account_label(&self.spec.key_path);
            let app = app_name(&name);

            // `ensure_app` is the FIRST resource-creating call: until it succeeds no
            // billable resource exists, so a 4xx there ⇒ "nothing created" and the
            // intent record can be cleared (mirrors the VPS twin). Once the app
            // exists, `ensure_ipv4` allocates a dedicated (billed) IPv4 and the
            // machine POST creates a VM — a 4xx from any of *those* does NOT mean
            // "nothing created", so we must NOT blindly drop the record (that would
            // orphan a billing app/IP/machine invisible to `list()`). Instead we
            // best-effort delete the app (cascading machine + IP) and only clear the
            // record if that delete succeeds; otherwise the record stays so destroy/
            // the reaper can reconcile the leak.
            let app_created = match self.ensure_app(&app, &admitted.org_slug, &controller).await {
                Ok(created) => created,
                Err(e) => {
                    if e.downcast_ref::<ConfirmedAppRejection>().is_some() {
                        let (account, name) = (custody_account, name.clone());
                        let rejected_key = scope.clone();
                        let rejected_intent = intent.clone();
                        off_runtime("custody retire", move || {
                            note_ledger_io(&name, "retire_rejected");
                            anyhow::ensure!(
                                registry::compare_remove_scoped_at(
                                    &registry::dir(),
                                    &rejected_key,
                                    &rejected_intent,
                                )?,
                                "fly: rejected app reservation changed before cleanup"
                            );
                            thegn_core::managed_ssh::record_revoked("fly", &account, &name)
                                .context(
                                    "fly: retire SSH custody after app creation was rejected",
                                )?;
                            Ok(())
                        })
                        .await?;
                    }
                    return Err(e);
                }
            };
            if app_created {
                let mut app_created_intent = intent.clone();
                let Some(intent_id) = app_created_intent.record.intent_id.as_mut() else {
                    anyhow::bail!("fly: creating reservation has no durable intent id");
                };
                *intent_id = format!("fly-app-created:{intent_id}");
                let update_key = scope.clone();
                let expected_intent = intent.clone();
                let replacement = app_created_intent.clone();
                anyhow::ensure!(
                    off_runtime("app creation evidence", move || {
                        registry::compare_update_scoped_at(
                            &registry::dir(),
                            &update_key,
                            &expected_intent,
                            &replacement,
                        )
                    })
                    .await?,
                    "fly: scoped ownership changed after app creation"
                );
                intent = app_created_intent;
            }

            let create = async {
                let ip = self.ensure_ipv4(&app).await?;
                let base = self.spec.api_base()?;
                let created = self
                    .post_json(&machines::machines_url(&base, &app), &body)
                    .await?;
                let machine = machines::parse_machine(&created)
                    .ok_or_else(|| anyhow!("fly: no machine in create response"))?;
                if !self.spec.skip_ready_wait {
                    self.wait_started(&app, &machine.id).await?;
                    self.wait_reachable(&name, &ip).await?;
                }
                Ok::<_, anyhow::Error>((machine.id, ip))
            }
            .await;

            let (machine_id, ip) = match create {
                Ok(v) => v,
                Err(e) => {
                    // The app already exists (billed IP possibly allocated, machine
                    // possibly created+running). Don't strand it: tear the app down
                    // best-effort and only clear the intent if the teardown landed.
                    // A failed teardown keeps the record so the leak stays visible.
                    let teardown = async {
                        let destroyed = self.destroy_remote_scoped(&name).await?;
                        self.retire_destroyed_off_runtime(&name, &destroyed).await
                    }
                    .await;
                    if teardown.is_err() {
                        tracing::warn!(
                            sandbox = %name,
                            "fly: create failed after app existed and cleanup did not retire local ownership; \
                             intent record kept for reconciliation"
                        );
                    }
                    return Err(e);
                }
            };
            let ready = registry::VpsRecord {
                name: name.clone(),
                provider: LEDGER_PROVIDER.into(),
                state: "ready".into(),
                instance_id: machine_id,
                ip: ip.clone(),
                created_at: thegn_core::util::now(),
                intent_id: None,
                owner: self.owner.clone().unwrap_or_default(),
                account,
                worktree: String::new(),
            };
            let ready = registry::ScopedRecord::new(scope.clone(), ready)?;
            let ready_scope = scope.clone();
            let expected_intent = intent.clone();
            off_runtime("ledger write", move || {
                note_ledger_io(&ready.record.name, "write_ready");
                anyhow::ensure!(
                    registry::compare_update_scoped_at(
                        &registry::dir(),
                        &ready_scope,
                        &expected_intent,
                        &ready
                    )?,
                    "fly: scoped reservation changed before ready publication"
                );
                Ok(())
            })
            .await?;
            self.ips
                .lock()
                .unwrap()
                .insert(serde_json::to_string(&scope)?, ip.clone());
            Ok(SandboxHandle {
                id: name,
                exec: ExecKind::Ssh(SshTarget::plain(ip, machines::SSH_PORT, false)),
            })
        })
    }

    fn destroy<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let scope = self.scoped_key(id).await?;
            let read_scope = scope.clone();
            let existing = off_runtime("destroy idempotence read", move || {
                registry::read_scoped_at(&registry::dir(), &read_scope)
            })
            .await?;
            if existing.is_none() {
                let url = machines::app_url(&self.spec.api_base()?, &app_name(id));
                return match self.get_json(&url).await {
                    Err(error) if error.to_string().contains("failed (404") => Ok(()),
                    Err(error) => Err(error),
                    Ok(_) => Err(anyhow!(
                        "fly: scoped ownership record is absent; refusing to destroy {id}"
                    )),
                };
            }
            let destroyed = self.destroy_remote_scoped(id).await?;
            anyhow::ensure!(
                destroyed.key == scope,
                "fly: destroy scope changed during lifecycle"
            );
            self.retire_destroyed_off_runtime(id, &destroyed).await
        })
    }

    fn list<'a>(&'a self) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move { self.list_inventory().await.into_complete() })
    }
}

impl ProviderFiles for FlyProvider {
    fn read<'a>(&'a self, id: &'a str, path: &'a str) -> BoxFuture<'a, Result<Vec<u8>>> {
        Box::pin(async move { self.shim(id).await?.read(path).await })
    }

    fn read_limited<'a>(
        &'a self,
        id: &'a str,
        path: &'a str,
        max: usize,
    ) -> BoxFuture<'a, Result<Vec<u8>>> {
        Box::pin(async move { self.shim(id).await?.read_limited(path, max).await })
    }

    fn write<'a>(
        &'a self,
        id: &'a str,
        path: &'a str,
        data: &'a [u8],
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.shim(id).await?.write(path, data, "0644").await })
    }

    fn write_exec<'a>(
        &'a self,
        id: &'a str,
        path: &'a str,
        data: &'a [u8],
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.shim(id).await?.write(path, data, "0755").await })
    }

    fn list_dir<'a>(&'a self, id: &'a str, path: &'a str) -> BoxFuture<'a, Result<Vec<FileEntry>>> {
        Box::pin(async move { self.shim(id).await?.list_dir(path).await })
    }

    fn delete<'a>(&'a self, id: &'a str, path: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.shim(id).await?.delete(path).await })
    }
}

/// The price-table size key for a Fly guest: `shared-cpu-<n>x:<mem>MB` or
/// `performance-<n>x:<mem>MB` (Fly's own preset names plus memory).
pub(crate) fn fly_size_key(cpu_kind: &str, cpus: u64, memory_mb: u64) -> String {
    match cpu_kind {
        "performance" => format!("performance-{cpus}x:{memory_mb}MB"),
        _ => format!("shared-cpu-{cpus}x:{memory_mb}MB"),
    }
}

/// One app whose machines `thegn fleet` reads: `id` is the row's sandbox id
/// (the ledger name, or the app name for an app the ledger lacks).
#[derive(Debug, Clone, PartialEq, Eq)]
struct FleetTarget {
    id: String,
    app: String,
    ledgered: bool,
}

/// Union the ledger with the listed apps: every ledger sandbox (its app is
/// `app_name`), then each thegn-named listed app no ledger sandbox maps to,
/// once. Listed names that are not thegn-shaped are dropped.
#[cfg(test)]
fn fleet_targets(ledger: Vec<String>, listed: &[String]) -> Vec<FleetTarget> {
    let scoped = ledger
        .into_iter()
        .map(|name| FleetTarget {
            app: app_name(&name),
            id: name,
            ledgered: true,
        })
        .collect();
    fleet_targets_with_scoped_ledger(scoped, listed)
}

fn fleet_targets_with_scoped_ledger(
    ledger: Vec<FleetTarget>,
    listed: &[String],
) -> Vec<FleetTarget> {
    let mut seen_apps = std::collections::HashSet::new();
    let mut targets = Vec::with_capacity(ledger.len() + listed.len());
    for target in ledger {
        if seen_apps.insert(target.app.clone()) {
            targets.push(target);
        }
    }
    for app in listed {
        if machines::is_thegn_app_name(app) && seen_apps.insert(app.clone()) {
            targets.push(FleetTarget {
                id: app.clone(),
                app: app.clone(),
                ledgered: false,
            });
        }
    }
    targets
}

/// Map an app's machine list (`GET /apps/<app>/machines`) to the sandbox's
/// inventory row: the sole live thegn-managed machine's size, region, state
/// and `created_at`. `Ok(None)` when no live managed machine exists.
pub(crate) fn sandbox_info_from_machines(
    sandbox: &str,
    body: &serde_json::Value,
) -> std::result::Result<Option<crate::provider::SandboxInfo>, String> {
    let Some(machine) = machines::single_live_managed_machine(body)? else {
        return Ok(None);
    };
    let raw = body
        .as_array()
        .and_then(|rows| {
            rows.iter().find(|row| {
                row.get("id").and_then(serde_json::Value::as_str) == Some(machine.id.as_str())
            })
        })
        .ok_or_else(|| "machine inventory changed while reading".to_string())?;
    let guest = raw.pointer("/config/guest");
    let size = guest.and_then(|guest| {
        let kind = guest.get("cpu_kind")?.as_str()?;
        let cpus = guest.get("cpus")?.as_u64()?;
        let memory = guest.get("memory_mb")?.as_u64()?;
        Some(fly_size_key(kind, cpus, memory))
    });
    let created_at_ms = raw
        .get("created_at")
        .and_then(serde_json::Value::as_str)
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.timestamp_millis());
    Ok(Some(crate::provider::SandboxInfo {
        id: sandbox.to_string(),
        name: Some(machine.id),
        state: Some(machine.state).filter(|s| !s.is_empty()),
        size,
        region: machine.region,
        created_at_ms,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fleet_targets_union_ledger_with_thegn_named_apps_once() {
        let ledger_app = app_name("tg-sbx");
        assert!(machines::is_thegn_app_name(&ledger_app));
        let orphan = "tg-0123456789ab".to_string();
        assert_ne!(orphan, ledger_app);
        let listed = [
            ledger_app.clone(),
            "not-ours".to_string(),
            orphan.clone(),
            orphan.clone(),
            "tg-short".to_string(),
        ];
        let targets = fleet_targets(vec!["tg-sbx".into(), "tg-sbx".into()], &listed);
        assert_eq!(
            targets,
            vec![
                FleetTarget {
                    id: "tg-sbx".into(),
                    app: ledger_app,
                    ledgered: true,
                },
                FleetTarget {
                    id: orphan.clone(),
                    app: orphan,
                    ledgered: false,
                },
            ]
        );
        // A failed listing (no apps) leaves exactly the ledger rows.
        assert_eq!(
            fleet_targets(vec!["tg-sbx".into()], &[])
                .into_iter()
                .map(|target| target.id)
                .collect::<Vec<_>>(),
            vec!["tg-sbx"]
        );
    }

    #[tokio::test]
    async fn invalid_names_are_rejected_before_fly_http_or_cached_ip() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            ..spec()
        });
        provider
            .ips
            .lock()
            .unwrap()
            .insert("tg-fly-valid".into(), "192.0.2.1".into());

        for result in [
            provider.resolve_ip("../x").await,
            provider.stop("../x").await.map(|()| String::new()),
        ] {
            let error = result.unwrap_err();
            assert!(
                error.to_string().contains("invalid provider name"),
                "{error:#}"
            );
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(300), listener.accept())
                    .await
                    .is_err(),
                "invalid name must not reach the Fly API"
            );
        }
    }

    #[tokio::test]
    async fn ip_cache_is_keyed_by_name() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let provider = FlyProvider::new(spec());
        provider
            .ips
            .lock()
            .unwrap()
            .insert("tg-fly-a".into(), "192.0.2.1".into());
        let key = provider.scoped_key("tg-fly-b").await.unwrap();
        let ready = registry::ScopedRecord::new(
            key,
            registry::VpsRecord {
                name: "tg-fly-b".into(),
                provider: LEDGER_PROVIDER.into(),
                state: "ready".into(),
                instance_id: "machine-b".into(),
                ip: "198.51.100.2".into(),
                created_at: 1,
                intent_id: None,
                owner: String::new(),
                account: provider.account().unwrap(),
                worktree: String::new(),
            },
        )
        .unwrap();
        registry::reserve_scoped_at(&registry::dir(), &ready, 5).unwrap();

        assert_eq!(
            provider.resolve_ip("tg-fly-b").await.unwrap(),
            "198.51.100.2"
        );
    }

    #[tokio::test]
    async fn resolved_graphql_ip_is_persisted_as_ready_in_the_ledger() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _srv) = routed_fly_server(hits, |method, path, _| {
            if method == "POST" && path == "/" {
                (
                    200,
                    r#"{"data":{"app":{"ipAddresses":{"nodes":[{"address":"203.0.113.7","type":"v4"}]}}}}"#.into(),
                )
            } else {
                (404, "{}".into())
            }
        })
        .await;
        let provider = FlyProvider::new(FlySpec {
            graphql_url: format!("{base}/"),
            ..spec()
        });
        let unresolved = registry::ScopedRecord::new(
            provider.scoped_key("tg-fly-cache").await.unwrap(),
            registry::VpsRecord {
                name: "tg-fly-cache".into(),
                provider: LEDGER_PROVIDER.into(),
                state: "ready".into(),
                instance_id: "machine-1".into(),
                ip: String::new(),
                created_at: 1,
                intent_id: None,
                owner: String::new(),
                account: provider.account().unwrap(),
                worktree: String::new(),
            },
        )
        .unwrap();
        registry::reserve_scoped_at(&registry::dir(), &unresolved, 5).unwrap();

        assert_eq!(
            provider.resolve_ip("tg-fly-cache").await.unwrap(),
            "203.0.113.7"
        );
        let key = provider.scoped_key("tg-fly-cache").await.unwrap();
        let record = registry::read_scoped_at(&registry::dir(), &key)
            .unwrap()
            .expect("existing owned record remains persisted")
            .record;
        assert_eq!(record.provider, LEDGER_PROVIDER);
        assert_eq!(record.state, "ready");
        assert_eq!(record.ip, "203.0.113.7");
    }

    #[tokio::test]
    async fn graphql_ip_lookup_preserves_a_pending_create_intent() {
        let _state = thegn_core::testenv::IsolatedState::new();
        registry::write(&registry::VpsRecord {
            name: "tg-fly-pending-ip".into(),
            provider: LEDGER_PROVIDER.into(),
            state: "creating".into(),
            instance_id: String::new(),
            ip: String::new(),
            created_at: 1,
            intent_id: None,
            owner: String::new(),
            account: String::new(),
            worktree: String::new(),
        })
        .unwrap();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _srv) = routed_fly_server(hits, |method, path, _| {
            if method == "POST" && path == "/" {
                (
                    200,
                    r#"{"data":{"app":{"ipAddresses":{"nodes":[{"address":"203.0.113.8","type":"v4"}]}}}}"#.into(),
                )
            } else {
                (404, "{}".into())
            }
        })
        .await;
        let provider = FlyProvider::new(FlySpec {
            graphql_url: format!("{base}/"),
            ..spec()
        });

        assert_eq!(
            provider.resolve_ip("tg-fly-pending-ip").await.unwrap(),
            "203.0.113.8"
        );
        let record = registry::read("tg-fly-pending-ip").unwrap();
        assert_eq!(record.state, "creating");
        assert!(record.instance_id.is_empty());
        assert!(record.ip.is_empty());
    }

    #[tokio::test]
    async fn graphql_ip_lookup_preserves_a_scoped_pending_create_intent() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _server) = routed_fly_server(hits.clone(), |_, _, _| (200, "{}".into())).await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: "tg-fly-pending-scoped".into(),
            ..spec()
        });
        let pending = registry::ScopedRecord::new(
            provider.scoped_key(&provider.spec.name).await.unwrap(),
            registry::VpsRecord {
                name: provider.spec.name.clone(),
                provider: LEDGER_PROVIDER.into(),
                state: "creating".into(),
                instance_id: String::new(),
                ip: String::new(),
                created_at: 1,
                intent_id: Some("pending".into()),
                owner: String::new(),
                account: provider.account().unwrap(),
                worktree: String::new(),
            },
        )
        .unwrap();
        registry::reserve_scoped_at(&registry::dir(), &pending, 5).unwrap();
        assert!(provider.resolve_ip(&provider.spec.name).await.is_err());
        assert!(hits.lock().unwrap().is_empty());
        assert_eq!(
            registry::read_scoped_at(&registry::dir(), &pending.key).unwrap(),
            Some(pending)
        );
    }

    #[tokio::test]
    async fn graphql_ip_without_scoped_ownership_does_not_publish_a_ready_row() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _server) = routed_fly_server(hits, |method, path, _| {
            if method == "POST" && path == "/" {
                (200, r#"{"data":{"app":{"ipAddresses":{"nodes":[{"address":"203.0.113.18","type":"v4"}]}}}}"#.into())
            } else { (404, "{}".into()) }
        }).await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: "unproven-cache".into(),
            ..spec()
        });
        assert_eq!(
            provider.resolve_ip("unproven-cache").await.unwrap(),
            "203.0.113.18"
        );
        let ops = ledger_io_ops("unproven-cache");
        assert!(ops.contains(&"read_scoped"), "{ops:?}");
        assert!(
            !ops.contains(&"resolve_cache_write"),
            "no snapshot to persist, but a cache write ran: {ops:?}"
        );
        let key = provider.scoped_key("unproven-cache").await.unwrap();
        assert!(
            registry::read_scoped_at(&registry::dir(), &key)
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn graphql_ip_cache_write_skips_a_ledger_row_replaced_during_lookup() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-fly-racing-cache";
        registry::write(&registry::VpsRecord {
            name: name.into(),
            provider: LEDGER_PROVIDER.into(),
            state: "creating".into(),
            instance_id: String::new(),
            ip: String::new(),
            created_at: 1,
            intent_id: None,
            owner: String::new(),
            account: String::new(),
            worktree: String::new(),
        })
        .unwrap();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _srv) = routed_fly_server(hits, move |method, path, _| {
            if method == "POST" && path == "/" {
                registry::write(&registry::VpsRecord {
                    name: name.into(),
                    provider: LEDGER_PROVIDER.into(),
                    state: "ready".into(),
                    instance_id: "new-machine".into(),
                    ip: "203.0.113.10".into(),
                    created_at: 2,
                    intent_id: None,
                    owner: String::new(),
                    account: String::new(),
                    worktree: String::new(),
                })
                .unwrap();
                (
                    200,
                    r#"{"data":{"app":{"ipAddresses":{"nodes":[{"address":"203.0.113.9","type":"v4"}]}}}}"#.into(),
                )
            } else {
                (404, "{}".into())
            }
        })
        .await;
        let provider = FlyProvider::new(FlySpec {
            graphql_url: format!("{base}/"),
            ..spec()
        });

        assert_eq!(provider.resolve_ip(name).await.unwrap(), "203.0.113.9");
        let record = registry::read(name).unwrap();
        assert_eq!(record.state, "ready");
        assert_eq!(record.instance_id, "new-machine");
        assert_eq!(record.ip, "203.0.113.10");
    }

    #[tokio::test]
    async fn graphql_ip_cache_write_preserves_a_replaced_scoped_generation() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let replacement = std::sync::Arc::new(Mutex::new(None));
        let replacement_hook = replacement.clone();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _server) = routed_fly_server(hits, move |method, path, _| {
            if method == "POST" && path == "/" {
                if let Some((key, old, new)) = replacement_hook.lock().unwrap().clone() {
                    registry::compare_update_scoped_at(&registry::dir(), &key, &old, &new).unwrap();
                }
                (200, r#"{"data":{"app":{"ipAddresses":{"nodes":[{"address":"203.0.113.19","type":"v4"}]}}}}"#.into())
            } else { (404, "{}".into()) }
        }).await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: "tg-fly-scoped-race".into(),
            ..spec()
        });
        let original = registry::ScopedRecord::new(
            provider.scoped_key(&provider.spec.name).await.unwrap(),
            registry::VpsRecord {
                name: provider.spec.name.clone(),
                provider: LEDGER_PROVIDER.into(),
                state: "ready".into(),
                instance_id: "machine-old".into(),
                ip: String::new(),
                created_at: 1,
                intent_id: None,
                owner: String::new(),
                account: provider.account().unwrap(),
                worktree: String::new(),
            },
        )
        .unwrap();
        registry::reserve_scoped_at(&registry::dir(), &original, 5).unwrap();
        let mut next = original.clone();
        next.record.instance_id = "machine-new".into();
        next.record.ip = "203.0.113.20".into();
        *replacement.lock().unwrap() = Some((original.key.clone(), original.clone(), next.clone()));
        assert_eq!(
            provider.resolve_ip(&provider.spec.name).await.unwrap(),
            "203.0.113.19"
        );
        assert_eq!(
            registry::read_scoped_at(&registry::dir(), &next.key).unwrap(),
            Some(next)
        );
        assert_eq!(
            provider.resolve_ip(&provider.spec.name).await.unwrap(),
            "203.0.113.20"
        );
    }

    #[tokio::test]
    async fn ip_cache_entry_does_not_cross_a_replaced_ready_generation() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _server) = routed_fly_server(hits, |_, _, _| (404, "{}".into())).await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: "tg-fly-cache-generation".into(),
            ..spec()
        });
        let original = registry::ScopedRecord::new(
            provider.scoped_key(&provider.spec.name).await.unwrap(),
            registry::VpsRecord {
                name: provider.spec.name.clone(),
                provider: LEDGER_PROVIDER.into(),
                state: "ready".into(),
                instance_id: "machine-old".into(),
                ip: "203.0.113.19".into(),
                created_at: 1,
                intent_id: None,
                owner: String::new(),
                account: provider.account().unwrap(),
                worktree: String::new(),
            },
        )
        .unwrap();
        registry::reserve_scoped_at(&registry::dir(), &original, 5).unwrap();
        assert_eq!(
            provider.resolve_ip(&provider.spec.name).await.unwrap(),
            "203.0.113.19"
        );
        assert!(
            provider
                .ips
                .lock()
                .unwrap()
                .contains_key(&serde_json::to_string(&original.key).unwrap())
        );
        let mut next = original.clone();
        next.record.instance_id = "machine-new".into();
        next.record.ip = "203.0.113.20".into();
        assert!(
            registry::compare_update_scoped_at(&registry::dir(), &original.key, &original, &next)
                .unwrap()
        );
        assert_eq!(
            provider.resolve_ip(&provider.spec.name).await.unwrap(),
            "203.0.113.20"
        );
    }

    #[tokio::test]
    async fn resolve_ip_ignores_malformed_cached_and_persisted_addresses() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _server) = routed_fly_server(hits, |method, path, _| {
            if method == "POST" && path == "/" {
                (
                    200,
                    r#"{"data":{"app":{"ipAddresses":{"nodes":[{"address":"203.0.113.30","type":"v4"}]}}}}"#.into(),
                )
            } else {
                (404, "{}".into())
            }
        })
        .await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: "tg-fly-malformed-ip".into(),
            ..spec()
        });
        let row = registry::ScopedRecord::new(
            provider.scoped_key(&provider.spec.name).await.unwrap(),
            registry::VpsRecord {
                name: provider.spec.name.clone(),
                provider: LEDGER_PROVIDER.into(),
                state: "ready".into(),
                instance_id: "machine-1".into(),
                ip: "evil.example".into(),
                created_at: 1,
                intent_id: None,
                owner: String::new(),
                account: provider.account().unwrap(),
                worktree: String::new(),
            },
        )
        .unwrap();
        registry::reserve_scoped_at(&registry::dir(), &row, 5).unwrap();
        assert_eq!(
            provider.resolve_ip(&provider.spec.name).await.unwrap(),
            "203.0.113.30"
        );
        let current = registry::read_scoped_at(&registry::dir(), &row.key)
            .unwrap()
            .unwrap();
        assert_eq!(current.record.ip, "203.0.113.30");

        let mut next = current.clone();
        next.record.ip = "192.0.2.50".into();
        assert!(
            registry::compare_update_scoped_at(&registry::dir(), &current.key, &current, &next)
                .unwrap()
        );
        provider.ips.lock().unwrap().insert(
            serde_json::to_string(&next.key).unwrap(),
            "evil.example".into(),
        );
        assert_eq!(
            provider.resolve_ip(&provider.spec.name).await.unwrap(),
            "192.0.2.50"
        );
    }

    #[tokio::test]
    async fn foreign_provider_registry_record_is_not_a_fly_address() {
        let _state = thegn_core::testenv::IsolatedState::new();
        registry::write(&registry::VpsRecord {
            name: "tg-fly-x".into(),
            provider: "hetzner".into(),
            state: "ready".into(),
            instance_id: "foreign-machine".into(),
            ip: "203.0.113.9".into(),
            created_at: 1,
            intent_id: None,
            owner: String::new(),
            account: String::new(),
            worktree: String::new(),
        })
        .unwrap();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _srv) = fake_fly_server(hits.clone()).await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            ..spec()
        });

        let error = provider.resolve_ip("tg-fly-x").await.unwrap_err();
        assert!(error.to_string().contains("no dedicated IPv4"), "{error:#}");
        assert!(
            hits.lock()
                .unwrap()
                .iter()
                .any(|hit| hit.starts_with("POST / ")),
            "foreign-provider record must fall through to GraphQL"
        );
    }

    #[tokio::test]
    async fn successful_remote_destroy_evicts_the_name_ip_cache() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _srv) = fake_fly_server(hits.clone()).await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: "tg-fly-destroy".into(),
            ..spec()
        });
        install_scoped_ready(&provider, "tg-fly-destroy").await;
        let account = thegn_core::managed_ssh::account_label(&provider.spec.key_path);
        thegn_core::managed_ssh::record_authorized(
            "fly",
            &account,
            "tg-fly-destroy",
            &provider.spec.key_path,
            TEST_PUBKEY,
        )
        .unwrap();
        let cache_key =
            serde_json::to_string(&provider.scoped_key("tg-fly-destroy").await.unwrap()).unwrap();
        provider
            .ips
            .lock()
            .unwrap()
            .insert(cache_key, "192.0.2.80".into());

        let destroyed = provider
            .destroy_remote_scoped("tg-fly-destroy")
            .await
            .unwrap();
        assert!(
            !provider
                .ips
                .lock()
                .unwrap()
                .contains_key(&serde_json::to_string(&destroyed.key).unwrap())
        );
        assert!(
            provider.resolve_ip("tg-fly-destroy").await.is_err(),
            "the destroying snapshot must block stale IP resolution before retirement"
        );
        provider
            .retire_destroyed_expected("tg-fly-destroy", &destroyed)
            .await
            .unwrap();
        let seen = hits.lock().unwrap().clone();
        assert!(seen.iter().any(|hit| hit.starts_with("DELETE ")));
    }

    #[tokio::test]
    async fn destroy_waits_until_the_app_is_gone() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _srv) =
            fake_fly_server_with_destroy_state(hits.clone(), Some(2), false, FakeMachines::Owned)
                .await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: "tg-fly-confirm".into(),
            ..spec()
        })
        .with_destroy_confirm(Duration::from_secs(5), Duration::from_millis(20));
        install_scoped_ready(&provider, "tg-fly-confirm").await;
        let account = thegn_core::managed_ssh::account_label(&provider.spec.key_path);
        thegn_core::managed_ssh::record_authorized(
            "fly",
            &account,
            "tg-fly-confirm",
            &provider.spec.key_path,
            TEST_PUBKEY,
        )
        .unwrap();

        let _destroyed = provider
            .destroy_remote_scoped("tg-fly-confirm")
            .await
            .unwrap();
        let seen = hits.lock().unwrap();
        // One pre-delete existence check plus three confirmation polls. The
        // identity proof reads the app's Machine list, which is not counted.
        assert_eq!(
            seen.iter()
                .filter(|hit| {
                    hit.starts_with("GET ") && hit.contains("/apps/") && !hit.contains("/machines")
                })
                .count(),
            4
        );
    }

    #[tokio::test]
    async fn destroy_keeps_the_record_when_the_app_stays() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _srv) =
            fake_fly_server_with_destroy_state(hits, None, true, FakeMachines::Owned).await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: "tg-fly-stuck".into(),
            ..spec()
        })
        .with_destroy_confirm(Duration::from_millis(200), Duration::from_millis(20));
        let scoped = install_scoped_ready(&provider, "tg-fly-stuck").await;
        let account = thegn_core::managed_ssh::account_label(&provider.spec.key_path);
        thegn_core::managed_ssh::record_authorized(
            "fly",
            &account,
            "tg-fly-stuck",
            &provider.spec.key_path,
            TEST_PUBKEY,
        )
        .unwrap();
        let error = provider.destroy("tg-fly-stuck").await.unwrap_err();
        assert!(
            error.to_string().contains("its record is kept"),
            "{error:#}"
        );
        let mut destroying = scoped.clone();
        destroying.record.state = "destroying".into();
        assert_eq!(
            registry::read_scoped_at(&registry::dir(), &scoped.key).unwrap(),
            Some(destroying)
        );
    }

    #[tokio::test]
    async fn invalid_names_are_rejected_before_fly_custody_or_registry_access() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let provider = FlyProvider::new(spec());

        for result in [
            provider.reaper_creation_time("../x", "machine-id").await,
            provider.destroy_remote_only("../x").await.map(|_| 0),
        ] {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("invalid provider name")
            );
        }
        assert!(
            provider
                .retire_destroyed("../x")
                .unwrap_err()
                .to_string()
                .contains("invalid provider name")
        );
    }

    #[tokio::test]
    async fn absent_or_mismatched_reaper_custody_never_reads_inventory_or_admits_cleanup() {
        let provider = FlyProvider::new(spec());
        let valid = thegn_core::managed_ssh::AuthorizedKeyRecord {
            provider: "fly".into(),
            account: thegn_core::managed_ssh::account_label(&provider.spec.key_path),
            instance: provider.spec.name.clone(),
            key_path: provider.spec.key_path.clone(),
            key_fingerprint: thegn_core::managed_ssh::key_fingerprint(&provider.spec.pubkey),
            authorized_at: 1,
            proxy_worktree: None,
            rotation_recovery: None,
            generation: 0,
        };
        let mut cases = vec![None];
        for field in ["provider", "account", "instance", "path", "fingerprint"] {
            let mut wrong = valid.clone();
            match field {
                "provider" => wrong.provider = "other".into(),
                "account" => wrong.account = "other".into(),
                "instance" => wrong.instance = "different-sandbox".into(),
                "path" => wrong.key_path = "/different-key".into(),
                _ => wrong.key_fingerprint = "different-fingerprint".into(),
            }
            cases.push(Some(wrong));
        }
        for custody in cases {
            let reads = std::cell::Cell::new(0);
            let mut cleanup_admissions = 0;
            let result = provider
                .reaper_time_with_custody(&provider.spec.name, "machine-id", custody, || async {
                    reads.set(reads.get() + 1);
                    Ok(serde_json::json!([]))
                })
                .await;
            if result.is_ok() {
                cleanup_admissions += 1;
            }
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("persisted managed ownership")
            );
            assert_eq!((reads.get(), cleanup_admissions), (0, 0));
        }
    }

    #[tokio::test]
    async fn exact_reaper_custody_reads_once_and_preserves_transient_failure() {
        let provider = FlyProvider::new(spec());
        let valid = thegn_core::managed_ssh::AuthorizedKeyRecord {
            provider: "fly".into(),
            account: thegn_core::managed_ssh::account_label(&provider.spec.key_path),
            instance: provider.spec.name.clone(),
            key_path: provider.spec.key_path.clone(),
            key_fingerprint: thegn_core::managed_ssh::key_fingerprint(&provider.spec.pubkey),
            authorized_at: 1,
            proxy_worktree: None,
            rotation_recovery: None,
            generation: 0,
        };
        let reads = std::cell::Cell::new(0);
        for fail in [true, false] {
            let result = provider.reaper_time_with_custody(&provider.spec.name, "machine-id", Some(valid.clone()), || async {
                reads.set(reads.get() + 1);
                anyhow::ensure!(!fail, "transient read failure");
                Ok(serde_json::json!([{"id":"machine-id", "name":provider.spec.name, "state":"started",
                    "created_at":"2026-01-01T00:00:00Z", "config":{"metadata":{"managed-by":"thegn", "tg-host":host_label()}}}]))
            }).await;
            assert_eq!(result.is_err(), fail);
        }
        assert_eq!(reads.get(), 2, "read failure must remain retryable");
    }

    #[tokio::test(start_paused = true)]
    async fn fly_requests_wait_for_the_shared_control_gate() {
        let url = "http://127.0.0.1:9/apps";
        let authority = crate::provider::authority_key(url).unwrap();
        let mut permits = Vec::new();
        for _ in 0..crate::provider::CONTROL_PER_AUTHORITY_CONCURRENCY {
            permits.push(
                crate::provider::CONTROL_GATE
                    .try_acquire(&authority)
                    .unwrap(),
            );
        }

        let provider = FlyProvider::new(spec());
        let error = provider.get_json(url).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("provider concurrency cap reached"),
            "{error:#}"
        );
        drop(permits);
    }

    #[tokio::test]
    async fn fly_list_inventory_is_unknown_on_a_bad_api_base() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let provider = FlyProvider::new(FlySpec {
            api_base: "http://fly-canary.invalid".into(),
            ..spec()
        });
        match provider.list_inventory().await {
            crate::vps::Inventory::Unknown(reason) => {
                assert!(reason.contains("fly: api_base refused"), "{reason}")
            }
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn fly_list_inventory_is_complete_from_the_ledger() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let provider = FlyProvider::new(spec());
        match provider.list_inventory().await {
            crate::vps::Inventory::Complete(rows) => {
                assert_eq!(rows, provider.ledger_names().unwrap())
            }
            other => panic!("expected Complete, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn unvalidated_api_base_is_refused_before_any_request() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let cases = [
            ("http://fly-canary.invalid", "fly-canary.invalid"),
            (
                "https://user:token-canary@fly-canary.invalid",
                "fly-canary.invalid",
            ),
            ("https://127.0.0.1:1/?token-canary", "token-canary"),
        ];
        for (api_base, host_or_marker) in cases {
            let provider = FlyProvider::new(FlySpec {
                api_base: api_base.into(),
                token: "token-canary".into(),
                ..spec()
            });
            let list_error = provider.list().await.unwrap_err();
            assert!(
                list_error.to_string().contains("fly: api_base refused"),
                "{list_error:#}"
            );
            for rendered in [
                list_error.to_string(),
                format!("{list_error:#}"),
                format!("{list_error:?}"),
            ] {
                assert!(!rendered.contains(host_or_marker), "{rendered}");
                assert!(!rendered.contains("token-canary"), "{rendered}");
            }

            let account = thegn_core::managed_ssh::account_label(&provider.spec.key_path);
            thegn_core::managed_ssh::record_authorized(
                "fly",
                &account,
                &provider.spec.name,
                &provider.spec.key_path,
                TEST_PUBKEY,
            )
            .unwrap();
            let destroy_error = provider
                .destroy_remote_only(&provider.spec.name)
                .await
                .unwrap_err();
            assert!(
                destroy_error.to_string().contains("fly: api_base refused"),
                "{destroy_error:#}"
            );
            for rendered in [
                destroy_error.to_string(),
                format!("{destroy_error:#}"),
                format!("{destroy_error:?}"),
            ] {
                assert!(!rendered.contains(host_or_marker), "{rendered}");
                assert!(!rendered.contains("token-canary"), "{rendered}");
            }
        }

        let provider = FlyProvider::new(FlySpec {
            graphql_url: "http://evil-canary.invalid".into(),
            token: "token-canary".into(),
            ..spec()
        });
        let graphql_error = provider.spec.graphql_url().unwrap_err();
        let rendered = format!("{graphql_error:#}");
        assert!(rendered.contains("fly: graphql_url refused"), "{rendered}");
        assert!(!rendered.contains("evil-canary.invalid"), "{rendered}");
        assert!(!rendered.contains("token-canary"), "{rendered}");
    }

    fn spec() -> FlySpec {
        FlySpec {
            api_base: String::new(),
            graphql_url: String::new(),
            token: "t".into(),
            org_slug: String::new(),
            name: "tg-fly-1".into(),
            region: String::new(),
            size: String::new(),
            image: String::new(),
            max_instances: 0,
            max_lifetime_secs: 0,
            key_path: "/k".into(),
            pubkey: TEST_PUBKEY.into(),
            iroh: None,
            skip_ready_wait: true,
        }
    }

    fn scoped_row(
        name: &str,
        authority: &str,
        account: &str,
        controller: &str,
    ) -> registry::ScopedRecord {
        let key = registry::ScopedKey::new(
            LEDGER_PROVIDER,
            authority,
            account,
            controller,
            &app_name(name),
        )
        .unwrap();
        registry::ScopedRecord::new(
            key,
            registry::VpsRecord {
                name: name.to_owned(),
                provider: LEDGER_PROVIDER.to_owned(),
                state: "ready".to_owned(),
                instance_id: "machine-1".to_owned(),
                ip: "192.0.2.10".to_owned(),
                created_at: 1,
                intent_id: None,
                owner: String::new(),
                account: account.to_owned(),
                worktree: String::new(),
            },
        )
        .unwrap()
    }

    async fn install_scoped_ready(provider: &FlyProvider, name: &str) -> registry::ScopedRecord {
        let row = registry::ScopedRecord::new(
            provider.scoped_key(name).await.unwrap(),
            registry::VpsRecord {
                name: name.to_owned(),
                provider: LEDGER_PROVIDER.to_owned(),
                state: "ready".to_owned(),
                instance_id: "machine-1".to_owned(),
                ip: "192.0.2.10".to_owned(),
                created_at: 1,
                intent_id: None,
                owner: String::new(),
                account: provider.account().unwrap(),
                worktree: String::new(),
            },
        )
        .unwrap();
        registry::reserve_scoped_at(&registry::dir(), &row, 5).unwrap();
        row
    }

    async fn read_scoped_record(
        provider: &FlyProvider,
        name: &str,
    ) -> Result<Option<registry::VpsRecord>> {
        let key = provider.scoped_key(name).await?;
        Ok(registry::read_scoped_at(&registry::dir(), &key)?.map(|row| row.record))
    }

    #[test]
    fn scoped_fly_rows_isolate_same_name_across_accounts_authorities_and_controllers() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let first = scoped_row("same", "https://api.example", "acct-a", "controller-a");
        let second = scoped_row("same", "https://api.example", "acct-b", "controller-a");
        let third = scoped_row("same", "https://api.example", "acct-a", "controller-b");
        let fourth = scoped_row(
            "same",
            "https://other-api.example",
            "acct-a",
            "controller-a",
        );
        for row in [&first, &second, &third, &fourth] {
            registry::reserve_scoped_at(&registry::dir(), row, 5).unwrap();
        }
        for row in [&first, &second, &third, &fourth] {
            assert_eq!(
                registry::read_scoped_at(&registry::dir(), &row.key).unwrap(),
                Some(row.clone())
            );
        }
    }

    #[tokio::test]
    async fn lifecycle_routes_same_name_by_scoped_account_and_owner() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _server) = fake_fly_server(hits.clone()).await;
        let first = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            token: "fly-account-a".into(),
            name: "same-lifecycle".into(),
            ..spec()
        })
        .with_owner("owner-a".into());
        let second = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            token: "fly-account-b".into(),
            name: "same-lifecycle".into(),
            ..spec()
        })
        .with_owner("owner-b".into());
        for (provider, ip) in [(&first, "192.0.2.11"), (&second, "192.0.2.22")] {
            let row = registry::ScopedRecord::new(
                provider.scoped_key("same-lifecycle").await.unwrap(),
                registry::VpsRecord {
                    name: "same-lifecycle".into(),
                    provider: LEDGER_PROVIDER.into(),
                    state: "ready".into(),
                    instance_id: "machine-1".into(),
                    ip: ip.into(),
                    created_at: 1,
                    intent_id: None,
                    owner: provider.owner().unwrap().into(),
                    account: provider.account().unwrap(),
                    worktree: String::new(),
                },
            )
            .unwrap();
            registry::reserve_scoped_at(&registry::dir(), &row, 5).unwrap();
        }
        assert_eq!(
            first.resolve_ip("same-lifecycle").await.unwrap(),
            "192.0.2.11"
        );
        assert_eq!(
            second.resolve_ip("same-lifecycle").await.unwrap(),
            "192.0.2.22"
        );
        assert!(
            !crate::provider::Provider::Fly(first)
                .ensure_exists("same-lifecycle")
                .await
                .unwrap()
        );
        assert!(
            !crate::provider::Provider::Fly(second)
                .ensure_exists("same-lifecycle")
                .await
                .unwrap()
        );
        assert!(
            hits.lock()
                .unwrap()
                .iter()
                .all(|hit| !hit.starts_with("POST ") && !hit.starts_with("DELETE "))
        );
    }

    #[tokio::test]
    async fn machine_actions_require_scoped_ready_ownership_and_matching_machine() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _server) = fake_fly_server(hits.clone()).await;
        let missing = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: "tg-action-missing".into(),
            ..spec()
        });
        let error = missing.stop("tg-action-missing").await.unwrap_err();
        assert!(
            error.to_string().contains("scoped ready ownership"),
            "{error:#}"
        );

        let owner_a = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: "tg-action-owner".into(),
            ..spec()
        })
        .with_owner("owner-a".into());
        let row = registry::ScopedRecord::new(
            owner_a.scoped_key("tg-action-owner").await.unwrap(),
            registry::VpsRecord {
                name: "tg-action-owner".into(),
                provider: LEDGER_PROVIDER.into(),
                state: "ready".into(),
                instance_id: "machine-1".into(),
                ip: "192.0.2.10".into(),
                created_at: 1,
                intent_id: None,
                owner: "owner-a".into(),
                account: owner_a.account().unwrap(),
                worktree: String::new(),
            },
        )
        .unwrap();
        registry::reserve_scoped_at(&registry::dir(), &row, 5).unwrap();
        let owner_b = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: "tg-action-owner".into(),
            ..spec()
        })
        .with_owner("owner-b".into());
        let error = owner_b.stop("tg-action-owner").await.unwrap_err();
        assert!(
            error.to_string().contains("different worktree"),
            "{error:#}"
        );

        let mismatched = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: "tg-action-machine".into(),
            ..spec()
        })
        .with_owner("owner-m".into());
        let row = registry::ScopedRecord::new(
            mismatched.scoped_key("tg-action-machine").await.unwrap(),
            registry::VpsRecord {
                name: "tg-action-machine".into(),
                provider: LEDGER_PROVIDER.into(),
                state: "ready".into(),
                instance_id: "machine-other".into(),
                ip: "192.0.2.10".into(),
                created_at: 1,
                intent_id: None,
                owner: "owner-m".into(),
                account: mismatched.account().unwrap(),
                worktree: String::new(),
            },
        )
        .unwrap();
        registry::reserve_scoped_at(&registry::dir(), &row, 5).unwrap();
        let error = mismatched.stop("tg-action-machine").await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("does not match the live provider Machine"),
            "{error:#}"
        );
        assert!(mismatched.start("tg-action-machine").await.is_err());

        let seen = hits.lock().unwrap();
        assert!(
            seen.iter().all(|hit| !hit.starts_with("POST ")),
            "refused lifecycle actions must not POST: {seen:?}"
        );
    }

    #[tokio::test]
    async fn machine_action_refuses_an_unsafe_remote_machine_id_before_any_post() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _server) = routed_fly_server(hits.clone(), |method, path, _| {
            if method == "GET" && path.ends_with("/machines") {
                (
                    200,
                    r#"[{"id":"../../victim/machines/real","name":"tg-fly-1","state":"started","config":{"metadata":{"managed-by":"thegn","tg-host":"h1"}}}]"#.into(),
                )
            } else {
                (404, "{}".into())
            }
        })
        .await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: "tg-unsafe-machine".into(),
            ..spec()
        });
        install_scoped_ready(&provider, "tg-unsafe-machine").await;
        let error = provider.stop("tg-unsafe-machine").await.unwrap_err();
        assert!(error.to_string().contains("malformed machine"), "{error:#}");
        assert!(
            hits.lock()
                .unwrap()
                .iter()
                .all(|hit| !hit.starts_with("POST ")),
            "{:?}",
            hits.lock().unwrap()
        );
    }

    #[tokio::test]
    async fn owned_inventory_excludes_sibling_controller_and_marks_legacy_read_errors_unknown() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let provider = FlyProvider::new(FlySpec {
            name: "inventory-owned".into(),
            ..spec()
        });
        let owned = install_scoped_ready(&provider, "inventory-owned").await;
        let sibling = scoped_row(
            "inventory-sibling",
            owned.key.authority(),
            owned.key.account(),
            "sibling-controller",
        );
        registry::reserve_scoped_at(&registry::dir(), &sibling, 5).unwrap();
        assert_eq!(
            provider.list_inventory().await.into_complete().unwrap(),
            vec!["inventory-owned"]
        );

        std::fs::write(registry::dir().join("unreadable.json"), b"not-json").unwrap();
        assert!(matches!(
            provider.list_inventory().await,
            crate::vps::Inventory::Unknown(_)
        ));
    }

    #[tokio::test]
    async fn scoped_reservation_failure_precedes_every_fly_create_request() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _server) = routed_fly_server(hits.clone(), |_, _, _| (500, "{}".into())).await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: "same-name".into(),
            ..spec()
        });
        let key = provider.scoped_key("same-name").await.unwrap();
        let row = registry::ScopedRecord::new(
            key,
            registry::VpsRecord {
                name: "same-name".into(),
                provider: LEDGER_PROVIDER.into(),
                state: "creating".into(),
                instance_id: String::new(),
                ip: String::new(),
                created_at: 1,
                intent_id: Some("reservation".into()),
                owner: String::new(),
                account: provider.account().unwrap(),
                worktree: String::new(),
            },
        )
        .unwrap();
        registry::reserve_scoped_at(&registry::dir(), &row, 5).unwrap();
        assert!(registry::list_checked().unwrap().records.is_empty());
        assert!(provider.create().await.is_err());
        assert!(hits.lock().unwrap().is_empty());
        assert_eq!(
            registry::read_scoped_at(&registry::dir(), &row.key).unwrap(),
            Some(row)
        );
    }

    #[tokio::test]
    async fn confirmed_destroy_retires_only_the_exact_scoped_fly_key() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _server) = fake_fly_server(hits.clone()).await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: "retire-exact".into(),
            ..spec()
        });
        let row = registry::ScopedRecord::new(
            provider.scoped_key("retire-exact").await.unwrap(),
            registry::VpsRecord {
                name: "retire-exact".into(),
                provider: LEDGER_PROVIDER.into(),
                state: "ready".into(),
                instance_id: "machine-1".into(),
                ip: "192.0.2.10".into(),
                created_at: 1,
                intent_id: None,
                owner: String::new(),
                account: provider.account().unwrap(),
                worktree: String::new(),
            },
        )
        .unwrap();
        let sibling = scoped_row(
            "retire-exact",
            &crate::provider::authority_key(&base).unwrap(),
            "acct1-other-account",
            &crate::vps::controller::controller_id().unwrap(),
        );
        registry::reserve_scoped_at(&registry::dir(), &row, 5).unwrap();
        registry::reserve_scoped_at(&registry::dir(), &sibling, 5).unwrap();
        let pins = registry::ensure_known_hosts_dir_at(&registry::dir()).unwrap();
        let row_pin = registry::scoped_known_hosts_path(&row.key).unwrap();
        let sibling_pin = registry::scoped_known_hosts_path(&sibling.key).unwrap();
        assert_eq!(row_pin.parent(), Some(pins.as_path()));
        std::fs::write(&row_pin, b"row pin").unwrap();
        std::fs::write(&sibling_pin, b"sibling pin").unwrap();
        let custody_account = thegn_core::managed_ssh::account_label(&provider.spec.key_path);
        thegn_core::managed_ssh::record_authorized(
            "fly",
            &custody_account,
            "retire-exact",
            &provider.spec.key_path,
            TEST_PUBKEY,
        )
        .unwrap();
        let destroyed = provider
            .destroy_remote_scoped("retire-exact")
            .await
            .unwrap();
        provider
            .retire_destroyed_expected("retire-exact", &destroyed)
            .await
            .unwrap();
        assert_eq!(
            registry::read_scoped_at(&registry::dir(), &row.key).unwrap(),
            None
        );
        assert!(
            !row_pin.exists(),
            "confirmed retirement removes this scoped pin"
        );
        assert!(
            sibling_pin.exists(),
            "same-name sibling pin remains isolated"
        );
        assert_eq!(
            registry::read_scoped_at(&registry::dir(), &sibling.key).unwrap(),
            Some(sibling)
        );
        assert!(
            hits.lock()
                .unwrap()
                .iter()
                .any(|hit| hit.starts_with("DELETE "))
        );
        let recreated = registry::ScopedRecord::new(
            row.key.clone(),
            registry::VpsRecord {
                name: "retire-exact".into(),
                provider: LEDGER_PROVIDER.into(),
                state: "creating".into(),
                instance_id: String::new(),
                ip: String::new(),
                created_at: 2,
                intent_id: Some("recreated".into()),
                owner: String::new(),
                account: provider.account().unwrap(),
                worktree: String::new(),
            },
        )
        .unwrap();
        registry::reserve_scoped_at(&registry::dir(), &recreated, 5).unwrap();
    }

    #[tokio::test]
    async fn destroy_confirmation_cannot_retire_a_replacement_generation() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let replacement = std::sync::Arc::new(Mutex::new(None));
        let replacement_hook = replacement.clone();
        let controller = crate::vps::controller::controller_id().unwrap();
        let account = std::sync::Arc::new(Mutex::new(String::new()));
        let owner_account = account.clone();
        let deleted = std::sync::atomic::AtomicBool::new(false);
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _server) = routed_fly_server(hits, move |method, path, _| {
            if method == "GET" && path.contains("/machines") {
                (200, format!(r#"[{{"id":"machine-1","name":"x","state":"started","config":{{"metadata":{{"managed-by":"thegn","{}":"{}","{}":"{}"}}}}}}]"#,
                    crate::vps::CONTROLLER_KEY, controller, FLY_ACCOUNT_KEY, owner_account.lock().unwrap()))
            } else if method == "DELETE" {
                deleted.store(true, std::sync::atomic::Ordering::SeqCst);
                (200, "{}".into())
            } else if method == "GET" && path.contains("/apps/") {
                if !deleted.load(std::sync::atomic::Ordering::SeqCst) {
                    return (200, "{}".into());
                }
                if let Some((key, expected, next)) = replacement_hook.lock().unwrap().clone() {
                    registry::compare_update_scoped_at(&registry::dir(), &key, &expected, &next).unwrap();
                }
                (404, "{}".into())
            } else {
                (404, "{}".into())
            }
        }).await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: "destroy-race".into(),
            ..spec()
        })
        .with_destroy_confirm(Duration::from_secs(1), Duration::from_millis(5));
        *account.lock().unwrap() = provider.account().unwrap();
        let original = install_scoped_ready(&provider, "destroy-race").await;
        // Destroy admits by moving the row to `destroying` before it polls the
        // app, so the replacement races that admitted snapshot.
        let mut admitted = original.clone();
        admitted.record.state = "destroying".into();
        let mut next = original.clone();
        next.record.instance_id = "replacement-machine".into();
        next.record.ip = "192.0.2.99".into();
        *replacement.lock().unwrap() = Some((original.key.clone(), admitted, next.clone()));
        let custody_account = thegn_core::managed_ssh::account_label(&provider.spec.key_path);
        thegn_core::managed_ssh::record_authorized(
            "fly",
            &custody_account,
            "destroy-race",
            &provider.spec.key_path,
            TEST_PUBKEY,
        )
        .unwrap();

        assert!(provider.destroy("destroy-race").await.is_err());
        assert_eq!(
            registry::read_scoped_at(&registry::dir(), &next.key).unwrap(),
            Some(next)
        );
        assert!(
            thegn_core::managed_ssh::read("fly", &custody_account, "destroy-race")
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn stop_returns_auth_expired_when_the_state_poll_is_refused() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let controller = crate::vps::controller::controller_id().unwrap();
        let account = std::sync::Arc::new(Mutex::new(String::new()));
        let owner_account = account.clone();
        let poll_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let routed_poll_hits = poll_hits.clone();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _server) = routed_fly_server(hits, move |method, path, _| {
            if method == "GET" && path.ends_with("/machines") {
                (
                    200,
                    format!(
                        r#"[{{"id":"machine-1","name":"x","state":"started","config":{{"metadata":{{"managed-by":"thegn","{}":"{}","{}":"{}"}}}}}}]"#,
                        crate::vps::CONTROLLER_KEY,
                        controller,
                        FLY_ACCOUNT_KEY,
                        owner_account.lock().unwrap()
                    ),
                )
            } else if method == "GET" && path.ends_with("/machines/machine-1") {
                routed_poll_hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                (401, r#"{"error":"unauthorized"}"#.into())
            } else if method == "POST" && path.ends_with("/stop") {
                (200, "{}".into())
            } else {
                (404, "{}".into())
            }
        })
        .await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: "tg-stop-auth".into(),
            ..spec()
        });
        *account.lock().unwrap() = provider.account().unwrap();
        install_scoped_ready(&provider, "tg-stop-auth").await;

        let error = tokio::time::timeout(Duration::from_secs(10), provider.stop("tg-stop-auth"))
            .await
            .expect("stop must not spin the 90 s budget")
            .unwrap_err();
        assert!(
            error
                .downcast_ref::<crate::provider::ProviderAuthExpired>()
                .is_some(),
            "{error:#}"
        );
        assert_eq!(poll_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Reopen `name` against a fake whose Machine starts in `initial`. A
    /// `stopping` Machine settles to `settles_to` on its first status poll and
    /// refuses a start before that; a `starting` one becomes `started` on its
    /// second. A `start_status` of 409 models losing to another starter: the
    /// request is refused and the Machine is booting anyway. Returns the
    /// result, the final state and the requests seen.
    async fn reopen_machine_in(
        name: &str,
        initial: &str,
        settles_to: &str,
        start_status: u16,
    ) -> (Result<bool>, String, Vec<String>) {
        let controller = crate::vps::controller::controller_id().unwrap();
        let account = std::sync::Arc::new(Mutex::new(String::new()));
        let state = std::sync::Arc::new(Mutex::new((initial.to_owned(), 0_u32)));
        let (route_account, route_state) = (account.clone(), state.clone());
        let settles_to = settles_to.to_owned();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _server) = routed_fly_server(hits.clone(), move |method, path, _| {
            let mut state = route_state.lock().unwrap();
            if method == "GET" && path.ends_with("/machines/machine-1") {
                state.1 += 1;
                match (state.0.as_str(), state.1) {
                    ("stopping", _) => state.0 = settles_to.clone(),
                    // Not started on the first poll after a start request.
                    ("starting", polls) if polls > 1 => state.0 = "started".into(),
                    _ => {}
                }
            }
            let row = serde_json::json!({
                "id": "machine-1", "name": "x", "state": state.0,
                "config": {"metadata": {
                    "managed-by": "thegn",
                    crate::vps::CONTROLLER_KEY: controller,
                    FLY_ACCOUNT_KEY: *route_account.lock().unwrap(),
                }}
            });
            if method == "GET" && path.ends_with("/machines") {
                (200, serde_json::json!([row]).to_string())
            } else if method == "GET" && path.ends_with("/machines/machine-1") {
                (200, row.to_string())
            } else if method == "POST" && path.ends_with("/machines/machine-1/start") {
                if start_status != 200 {
                    if start_status == 409 {
                        *state = ("starting".into(), 0);
                    }
                    (start_status, "{}".into())
                } else if state.0 == "stopped" {
                    *state = ("starting".into(), 0);
                    (200, "{}".into())
                } else {
                    (412, "{}".into())
                }
            } else {
                (404, "{}".into())
            }
        })
        .await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: name.into(),
            ..spec()
        });
        *account.lock().unwrap() = provider.account().unwrap();
        install_scoped_ready(&provider, name).await;
        let result = tokio::time::timeout(
            Duration::from_secs(20),
            crate::provider::Provider::Fly(provider).ensure_exists(name),
        )
        .await
        .expect("reopen must settle");
        let final_state = state.lock().unwrap().0.clone();
        let seen = hits.lock().unwrap().clone();
        (result, final_state, seen)
    }

    fn start_posts(hits: &[String]) -> usize {
        hits.iter()
            .filter(|hit| hit.starts_with("POST ") && hit.contains("/start "))
            .count()
    }

    /// Regression (THE-4706): reopening a worktree returned as soon as the
    /// Machine was found, leaving one the idle policy had stopped parked.
    #[tokio::test]
    async fn reopen_starts_a_stopped_machine_and_waits_for_started() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let (result, state, hits) =
            reopen_machine_in("tg-wake-stopped", "stopped", "stopped", 200).await;
        assert!(!result.unwrap(), "an existing machine is not a new one");
        assert_eq!(state, "started", "returned before started: {hits:?}");
        assert_eq!(start_posts(&hits), 1, "{hits:?}");
    }

    #[tokio::test]
    async fn reopen_during_the_park_lets_the_stop_settle_before_starting() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let (result, state, hits) =
            reopen_machine_in("tg-wake-stopping", "stopping", "stopped", 200).await;
        assert!(!result.unwrap());
        assert_eq!(state, "started");
        assert_eq!(start_posts(&hits), 1, "{hits:?}");
    }

    #[tokio::test]
    async fn reopen_of_a_running_or_starting_machine_issues_no_start() {
        let _state = thegn_core::testenv::IsolatedState::new();
        for (name, initial) in [("tg-wake-run", "started"), ("tg-wake-boot", "starting")] {
            let (result, state, hits) = reopen_machine_in(name, initial, "stopped", 200).await;
            assert!(!result.unwrap());
            assert_eq!(state, "started");
            assert_eq!(start_posts(&hits), 0, "{hits:?}");
        }
    }

    #[tokio::test]
    async fn reopen_reports_a_refused_start_instead_of_success() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let (result, state, hits) =
            reopen_machine_in("tg-wake-refused", "stopped", "stopped", 422).await;
        assert!(result.is_err(), "{hits:?}");
        assert_eq!(state, "stopped");
        assert_eq!(start_posts(&hits), 1, "{hits:?}");
    }

    /// A second starter moved the Machine past `stopped` between two polls: the
    /// reopen joins that boot instead of timing out or starting it again.
    #[tokio::test]
    async fn reopen_joins_a_start_that_wins_during_the_stop_settle() {
        let _state = thegn_core::testenv::IsolatedState::new();
        for (name, settles_to) in [
            ("tg-wake-join-boot", "starting"),
            ("tg-wake-join-run", "started"),
        ] {
            let (result, state, hits) = reopen_machine_in(name, "stopping", settles_to, 200).await;
            assert!(!result.unwrap());
            assert_eq!(state, "started");
            assert_eq!(start_posts(&hits), 0, "{hits:?}");
        }
    }

    #[tokio::test]
    async fn reopen_joins_a_start_that_wins_the_request_race() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let (result, state, hits) =
            reopen_machine_in("tg-wake-lost-race", "stopped", "stopped", 409).await;
        assert!(!result.unwrap());
        assert_eq!(state, "started");
        assert_eq!(start_posts(&hits), 1, "{hits:?}");
    }

    #[tokio::test]
    async fn wake_only_never_creates_and_refuses_a_foreign_owner() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _server) = routed_fly_server(hits.clone(), |_, _, _| (500, "{}".into())).await;
        let name = "tg-wake-only";
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: name.into(),
            ..spec()
        })
        .with_owner("worktree-a".into());
        provider
            .wake_existing(name, || panic!("nothing to wake"))
            .await
            .unwrap();

        let key = provider.scoped_key(name).await.unwrap();
        let mut row = scoped_row(name, &base, &provider.account().unwrap(), key.controller());
        row.record.owner = "worktree-b".into();
        registry::reserve_scoped_at(&registry::dir(), &row, 5).unwrap();
        let error = provider.wake_existing(name, || {}).await.unwrap_err();
        assert!(
            error.to_string().contains("different worktree"),
            "{error:#}"
        );
        assert!(hits.lock().unwrap().is_empty(), "no request may be sent");
    }

    #[tokio::test]
    async fn only_an_existing_idle_machine_is_parked() {
        let _state = thegn_core::testenv::IsolatedState::new();
        for (state, status, parked) in [
            ("stopped", 200, Some(true)),
            ("stopping", 200, Some(true)),
            ("starting", 200, Some(false)),
            ("started", 200, Some(false)),
            ("destroyed", 200, Some(false)),
            ("stopped", 404, Some(false)),
            ("stopped", 403, None),
        ] {
            let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
            let (base, _server) = routed_fly_server(hits, move |_, _, _| {
                let rows = serde_json::json!([{
                    "id": "machine-1", "name": "x", "state": state,
                    "config": {"metadata": {"managed-by": "thegn"}}
                }]);
                (status, rows.to_string())
            })
            .await;
            let provider = FlyProvider::new(FlySpec {
                api_base: base,
                ..spec()
            });
            let seen = provider.is_parked("tg-parked").await.ok();
            assert_eq!(seen, parked, "{state} {status}");
        }
    }

    #[tokio::test]
    async fn ambiguous_legacy_fly_row_is_preserved_and_blocks_create() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _server) = routed_fly_server(hits.clone(), |_, _, _| (500, "{}".into())).await;
        let name = "ambiguous-legacy";
        registry::write(&registry::VpsRecord {
            name: name.into(),
            provider: LEDGER_PROVIDER.into(),
            state: "creating".into(),
            instance_id: String::new(),
            ip: String::new(),
            created_at: 1,
            intent_id: None,
            owner: String::new(),
            account: String::new(),
            worktree: String::new(),
        })
        .unwrap();
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: name.into(),
            ..spec()
        });
        let error = provider.create().await.unwrap_err();
        assert!(error.to_string().contains("ambiguous provider scope"));
        assert!(hits.lock().unwrap().is_empty());
        assert_eq!(registry::read(name).unwrap().state, "creating");
    }

    #[tokio::test]
    async fn existing_foreign_controller_app_is_not_reused_or_allocated() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _server) = routed_fly_server(hits.clone(), |method, path, _| {
            if method == "GET" && path.contains("/machines") {
                (200, format!(r#"[{{"id":"foreign-machine","name":"x","state":"started","config":{{"metadata":{{"managed-by":"thegn","{}":"foreign-controller"}}}}}}]"#,
                    crate::vps::CONTROLLER_KEY))
            } else if method == "GET" && path.contains("/apps/") {
                (200, r#"{"name":"foreign-app"}"#.into())
            } else {
                (404, "{}".into())
            }
        }).await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: "tg-fly-foreign-app".into(),
            ..spec()
        });
        assert!(provider.create().await.is_err());
        let requests = hits.lock().unwrap().clone();
        assert!(
            requests
                .iter()
                .all(|request| !request.starts_with("POST / ") && !request.ends_with("/machines")),
            "foreign app identity must fail before IPv4 or Machine creation: {requests:?}"
        );
        let row = read_scoped_record(&provider, "tg-fly-foreign-app")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.state, "creating");
        assert!(row.instance_id.is_empty());
    }

    #[tokio::test]
    async fn ensure_app_returns_auth_refusal_without_falling_through_to_create() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 2048];
            let count = socket.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..count]).to_string();
            let response =
                b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            socket.write_all(response).await.unwrap();
            request
        });
        let mut fly_spec = spec();
        fly_spec.api_base = format!("http://{address}");
        let provider = FlyProvider::new(fly_spec);
        let error = provider
            .ensure_app("tg-test-app", "org", "controller-a")
            .await
            .unwrap_err();
        assert!(
            error
                .downcast_ref::<crate::provider::ProviderAuthExpired>()
                .is_some()
        );
        assert!(server.await.unwrap().starts_with("GET "));
    }

    /// A structurally valid (throwaway) ed25519 public key.
    const TEST_PUBKEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIgVgF3FLyN2aHUalBpkk3cMVfTgD+7TrbdfTAcSvLvB thegn";

    #[test]
    fn spec_defaults() {
        let s = spec();
        assert_eq!(s.api_base().unwrap(), machines::DEFAULT_API_BASE);
        assert_eq!(s.graphql_url().unwrap(), graphql::DEFAULT_GRAPHQL_URL);
        let admitted = s.admit_static(&s.metadata()).unwrap();
        assert_eq!(admitted.org_slug, "personal");
        assert_eq!(admitted.region, machines::DEFAULT_REGION);
        assert_eq!(admitted.size.as_str(), machines::DEFAULT_SIZE);
        assert_eq!(
            admitted.image.resolve(machines::DEFAULT_IMAGE),
            "ubuntu:24.04"
        );
        assert!(!admitted.image.is_prebaked());
        assert_eq!(s.max_instances(), 5);
        let m = s.metadata();
        assert_eq!(m.get("managed-by").map(String::as_str), Some("thegn"));
        assert!(m.contains_key("tg-host"));
    }

    #[test]
    fn controller_metadata_passes_admission() {
        let s = spec();
        let mut metadata = s.metadata();
        metadata.insert(
            crate::vps::CONTROLLER_KEY.into(),
            "0123456789abcdef0123456789abcdef".into(),
        );
        assert!(s.admit_static(&metadata).is_ok());
    }

    /// Neither the transport error nor anyhow's alternate/Debug chain may echo
    /// the request URL (a canary in its query stands in for a secret).
    #[tokio::test]
    async fn transport_errors_never_echo_the_request_url() {
        let provider = FlyProvider::new(spec());
        let canary = "canary-5d1c";
        for error in [
            provider
                .get_json(&format!("http://127.0.0.1:1/apps?token={canary}"))
                .await
                .unwrap_err(),
            provider
                .post_json(
                    &format!("http://127.0.0.1:1/apps?token={canary}"),
                    &serde_json::json!({}),
                )
                .await
                .unwrap_err(),
        ] {
            for rendered in [
                error.to_string(),
                format!("{error:#}"),
                format!("{error:?}"),
            ] {
                assert!(!rendered.contains(canary), "{rendered}");
                assert!(!rendered.contains("127.0.0.1"), "{rendered}");
            }
        }
    }

    #[test]
    fn iroh_injection_is_admitted_and_redacted() {
        let token = format!("tgi_{}", "ab".repeat(24));
        let good = FlySpec {
            iroh: Some(IrohInject {
                home_node: "c".repeat(64),
                sandbox_auth: token.clone(),
                sandbox_id: "tg-fly-1".into(),
            }),
            ..spec()
        };
        assert!(good.admit_static(&good.metadata()).is_ok());
        let debug = format!("{good:?} {:?}", good.iroh);
        assert!(!debug.contains(&token), "{debug}");
        let mismatched = FlySpec {
            iroh: Some(IrohInject {
                home_node: "c".repeat(64),
                sandbox_auth: token.clone(),
                sandbox_id: "tg-fly-other".into(),
            }),
            ..spec()
        };
        let error = mismatched.admit_static(&mismatched.metadata()).unwrap_err();
        assert!(!format!("{error:#}").contains(&token));
    }

    #[test]
    fn app_name_is_per_sandbox_stable_and_valid() {
        let a = app_name("tg-fly-1");
        assert_eq!(a, app_name("tg-fly-1"), "stable for a name");
        assert_ne!(a, app_name("tg-fly-2"), "distinct per sandbox");
        assert!(a.starts_with("tg-"));
        assert!(
            a.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "valid Fly app name: {a}"
        );
    }

    /// What the fake app's `GET /machines` lists.
    #[derive(Clone, Copy)]
    enum FakeMachines {
        /// `machine-1`, carrying this controller's metadata.
        Owned,
        /// Nothing: the machine POST was rejected.
        Empty,
        /// Like `Empty`, but the app itself is absent until `POST /apps`.
        EmptyUntilCreated,
        /// One live Machine that thegn does not manage.
        Foreign,
        /// An existing empty app that cannot prove controller ownership.
        ExistingEmpty,
        /// Machine inventory lookup failed.
        FailedLookup,
        /// A foreign Machine is in a deletion transition.
        ForeignDestroying,
    }

    // A minimal in-process Fly-shaped HTTP/1.1 server: it 200s the app create
    // + GraphQL IP allocation (so a billable app + dedicated IPv4 come into
    // existence) but 422s the machine-create POST — the exact billing-leak
    // trigger. It records every request line so the test can assert a cleanup
    // DELETE actually fired.
    async fn fake_fly_server(
        hits: std::sync::Arc<Mutex<Vec<String>>>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        fake_fly_server_with_destroy_state(hits, Some(0), false, FakeMachines::Owned).await
    }

    /// Like `fake_fly_server`, but the app never gains a Machine: the machine
    /// POST is rejected, so `GET /machines` is truthfully `[]`.
    async fn fake_fly_server_without_machines(
        hits: std::sync::Arc<Mutex<Vec<String>>>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        fake_fly_server_with_destroy_state(hits, Some(0), false, FakeMachines::Empty).await
    }

    async fn fake_fly_server_with_destroy_state(
        hits: std::sync::Arc<Mutex<Vec<String>>>,
        confirm_successes: Option<usize>,
        hold_after_delete: bool,
        machines: FakeMachines,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let server_base = base.clone();
        let controller = crate::vps::controller::controller_id().unwrap();
        let deleted = std::sync::Arc::new(Mutex::new((false, confirm_successes)));
        let created = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(!matches!(
            machines,
            FakeMachines::EmptyUntilCreated
        )));
        let handle = tokio::spawn(async move {
            let server_base = server_base;
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let hits = hits.clone();
                let deleted = deleted.clone();
                let created = created.clone();
                let controller = controller.clone();
                let server_base = server_base.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let first = req.lines().next().unwrap_or_default().to_string();
                    let method = first.split(' ').next().unwrap_or("");
                    let path = first.split(' ').nth(1).unwrap_or("");
                    let token = req
                        .lines()
                        .find_map(|line| line.strip_prefix("authorization: Bearer "))
                        .or_else(|| {
                            req.lines()
                                .find_map(|line| line.strip_prefix("Authorization: Bearer "))
                        })
                        .unwrap_or("t");
                    let authority = crate::provider::authority_key(&server_base).unwrap();
                    let account = registry::account_fingerprint(LEDGER_PROVIDER, &authority, token);
                    hits.lock().unwrap().push(first.clone());
                    let (code, body): (u16, String) = if path.contains("/machines")
                        && method == "POST"
                    {
                        // Machine create is rejected — nothing to see, but the app
                        // + IP already exist and must be reaped.
                        (422, r#"{"error":"invalid region"}"#.into())
                    } else if method == "DELETE" {
                        // The best-effort teardown lands: the app and all it holds are gone.
                        deleted.lock().unwrap().0 = true;
                        (200, "{}".into())
                    } else if method == "POST" && path == "/" {
                        // GraphQL: app_ips (no v4 yet) then allocate (mints a v4).
                        if req.contains("allocateIpAddress") {
                            (200, r#"{"data":{"allocateIpAddress":{"ipAddress":{"id":"ip_x","address":"137.66.60.73","type":"v4"}}}}"#.into())
                        } else {
                            (
                                200,
                                r#"{"data":{"app":{"ipAddresses":{"nodes":[]}}}}"#.into(),
                            )
                        }
                    } else if method == "GET" && path.contains("/machines") {
                        let list = match machines {
                            FakeMachines::Empty | FakeMachines::EmptyUntilCreated => {
                                "[]".to_string()
                            }
                            FakeMachines::ExistingEmpty => "[]".to_string(),
                            FakeMachines::FailedLookup => String::new(),
                            FakeMachines::Foreign => r#"[{"id":"machine-9","name":"other","state":"started","config":{"metadata":{"managed-by":"other"}}}]"#.to_string(),
                            FakeMachines::ForeignDestroying => r#"[{"id":"machine-9","name":"other","state":"destroying","config":{"metadata":{"managed-by":"other"}}}]"#.to_string(),
                            FakeMachines::Owned => format!(
                                r#"[{{"id":"machine-1","name":"tg-app","state":"started","config":{{"metadata":{{"managed-by":"thegn","tg-host":"{}","{}":"{}","{}":"{}"}}}}}}]"#,
                                host_label(),
                                crate::vps::CONTROLLER_KEY,
                                controller,
                                FLY_ACCOUNT_KEY,
                                account
                            ),
                        };
                        if matches!(machines, FakeMachines::FailedLookup) {
                            (503, r#"{"error":"unavailable"}"#.into())
                        } else {
                            (200, list)
                        }
                    } else if method == "GET" && path.contains("/apps/") {
                        let mut state = deleted.lock().unwrap();
                        if matches!(machines, FakeMachines::ExistingEmpty) {
                            (200, r#"{"name":"tg-app","status":"deployed"}"#.into())
                        } else if !created.load(std::sync::atomic::Ordering::SeqCst) {
                            // App does not exist yet ⇒ create is taken.
                            (404, r#"{"error":"not found"}"#.into())
                        } else if !state.0 || hold_after_delete {
                            (200, r#"{"name":"tg-app","status":"deployed"}"#.into())
                        } else if let Some(remaining) = state.1.as_mut().filter(|n| **n > 0) {
                            *remaining -= 1;
                            (200, r#"{"name":"tg-app","status":"deployed"}"#.into())
                        } else {
                            (404, r#"{"error":"not found"}"#.into())
                        }
                    } else if method == "POST" && path.contains("/apps") {
                        // App create succeeds — the FIRST billable resource.
                        created.store(true, std::sync::atomic::Ordering::SeqCst);
                        (200, r#"{"name":"tg-app"}"#.into())
                    } else {
                        (200, "{}".into())
                    };
                    let resp = format!(
                        "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await; // best-effort: client may be gone
                    let _ = sock.flush().await; // best-effort: client may be gone
                });
            }
        });
        (base, handle)
    }

    /// A fake Fly API whose responses come from `route(method, path, request)`.
    /// Every request line is recorded in `hits`.
    async fn routed_fly_server<F>(
        hits: std::sync::Arc<Mutex<Vec<String>>>,
        route: F,
    ) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(&str, &str, &str) -> (u16, String) + Send + Sync + 'static,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let route = std::sync::Arc::new(route);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let hits = hits.clone();
                let route = route.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let first = req.lines().next().unwrap_or_default().to_string();
                    let method = first.split(' ').next().unwrap_or("").to_string();
                    let path = first.split(' ').nth(1).unwrap_or("").to_string();
                    hits.lock().unwrap().push(first);
                    let (code, body) = route(&method, &path, &req);
                    let resp = format!(
                        "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await; // best-effort: client may be gone
                    let _ = sock.flush().await; // best-effort: client may be gone
                });
            }
        });
        (base, handle)
    }

    /// Ledger/custody operations recorded for `name` that ran on `thread`.
    fn ledger_io_on(name: &str, thread: std::thread::ThreadId) -> Vec<&'static str> {
        LEDGER_IO_THREADS
            .lock()
            .unwrap()
            .iter()
            .filter(|(n, _, t)| n == name && *t == thread)
            .map(|(_, op, _)| *op)
            .collect()
    }

    fn ledger_io_ops(name: &str) -> Vec<&'static str> {
        LEDGER_IO_THREADS
            .lock()
            .unwrap()
            .iter()
            .filter(|(n, _, _)| n == name)
            .map(|(_, op, _)| *op)
            .collect()
    }

    /// Regression (THE-3420): a successful create kept the custody record and
    /// the final ledger write on the runtime thread. A current-thread runtime
    /// runs every async step on the test thread, so any ledger I/O seen there
    /// ran on the runtime.
    #[tokio::test(flavor = "current_thread")]
    async fn create_ledger_and_custody_io_runs_off_the_runtime_thread() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _srv) = routed_fly_server(hits.clone(), |method, path, _| {
            match (method, path) {
                ("GET", p) if p.contains("/apps/") => (404, r#"{"error":"not found"}"#.into()),
                ("POST", p) if p.contains("/machines") => (
                    200,
                    r#"{"id":"m_1","name":"tg-fly-offrt","state":"started"}"#.into(),
                ),
                ("POST", "/") => (
                    200,
                    r#"{"data":{"app":{"ipAddresses":{"nodes":[{"address":"137.66.60.73","type":"v4"}]}}}}"#
                        .into(),
                ),
                ("POST", p) if p.contains("/apps") => (200, r#"{"name":"tg-app"}"#.into()),
                _ => (404, "{}".into()),
            }
        })
        .await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: "tg-fly-offrt".into(),
            skip_ready_wait: true,
            ..spec()
        });
        let handle = provider.create().await.expect("create succeeds");
        assert_eq!(handle.id, "tg-fly-offrt");
        let record = read_scoped_record(&provider, "tg-fly-offrt")
            .await
            .unwrap()
            .expect("ready record written");
        assert_eq!(record.state, "ready");
        let ops = ledger_io_ops("tg-fly-offrt");
        assert!(ops.contains(&"record_authorized"), "{ops:?}");
        assert!(ops.contains(&"write_ready"), "{ops:?}");
        let on_runtime = ledger_io_on("tg-fly-offrt", std::thread::current().id());
        assert!(
            on_runtime.is_empty(),
            "ran on the runtime thread: {on_runtime:?}"
        );

        // A cold `resolve_ip` reads the ledger record off the runtime too.
        provider.ips.lock().unwrap().clear();
        assert_eq!(
            provider.resolve_ip("tg-fly-offrt").await.unwrap(),
            "137.66.60.73"
        );
        assert!(ledger_io_ops("tg-fly-offrt").contains(&"read_scoped"));
        let on_runtime = ledger_io_on("tg-fly-offrt", std::thread::current().id());
        assert!(
            on_runtime.is_empty(),
            "ran on the runtime thread: {on_runtime:?}"
        );
    }

    /// Regression (THE-3420): a 422 on app create that the follow-up GET does
    /// not confirm is a real rejection. Create used to swallow it, go on to the
    /// IPv4 GraphQL call and fail there. It now stops at the app step, retires
    /// custody and clears the intent (off the runtime thread).
    #[tokio::test(flavor = "current_thread")]
    async fn create_unconfirmed_app_422_fails_before_ipv4_and_clears_off_runtime() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _srv) =
            routed_fly_server(hits.clone(), |method, path, _| match (method, path) {
                ("GET", p) if p.contains("/apps/") => (404, r#"{"error":"not found"}"#.into()),
                ("POST", p) if p.contains("/apps") && !p.contains("/machines") => {
                    (422, r#"{"error":"invalid org slug"}"#.into())
                }
                _ => (200, "{}".into()),
            })
            .await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: "tg-fly-bad-org".into(),
            skip_ready_wait: true,
            ..spec()
        });
        let error = provider.create().await.unwrap_err();
        assert!(error.to_string().contains("failed (422"), "{error:#}");
        let seen = hits.lock().unwrap().clone();
        assert!(
            !seen.iter().any(|h| h.starts_with("POST / ")),
            "an unconfirmed 422 must not reach the IPv4 call; saw {seen:?}"
        );
        assert!(
            !seen.iter().any(|h| h.starts_with("DELETE")),
            "nothing was created, so no teardown; saw {seen:?}"
        );
        assert!(
            read_scoped_record(&provider, "tg-fly-bad-org")
                .await
                .unwrap()
                .is_none()
        );
        assert!(ledger_io_ops("tg-fly-bad-org").contains(&"retire_rejected"));
        let on_runtime = ledger_io_on("tg-fly-bad-org", std::thread::current().id());
        assert!(
            on_runtime.is_empty(),
            "ran on the runtime thread: {on_runtime:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_conflict_with_inconclusive_confirmation_preserves_ownership() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let get_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let get_counter = get_count.clone();
        let (base, _srv) =
            routed_fly_server(hits.clone(), move |method, path, _| match (method, path) {
                ("GET", p) if p.contains("/apps/") => {
                    if get_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                        (404, r#"{"error":"not found"}"#.into())
                    } else {
                        (503, r#"{"error":"unavailable"}"#.into())
                    }
                }
                ("POST", p) if p.contains("/apps") && !p.contains("/machines") => {
                    (409, r#"{"error":"conflict"}"#.into())
                }
                _ => (200, "{}".into()),
            })
            .await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: "tg-fly-inconclusive".into(),
            skip_ready_wait: true,
            ..spec()
        });

        let error = provider.create().await.unwrap_err();
        assert!(error.to_string().contains("failed (503"), "{error:#}");
        let seen = hits.lock().unwrap().clone();
        assert_eq!(seen.iter().filter(|hit| hit.starts_with("GET ")).count(), 2);
        assert!(
            !seen.iter().any(|hit| hit.starts_with("POST / ")),
            "{seen:?}"
        );
        assert!(
            read_scoped_record(&provider, "tg-fly-inconclusive")
                .await
                .unwrap()
                .is_some()
        );
        let account = thegn_core::managed_ssh::account_label(&provider.spec.key_path);
        assert!(
            thegn_core::managed_ssh::read("fly", &account, "tg-fly-inconclusive")
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn create_conflict_with_auth_refusal_on_confirmation_preserves_ownership() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let get_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let get_counter = get_count.clone();
        let (base, _srv) =
            routed_fly_server(hits.clone(), move |method, path, _| match (method, path) {
                ("GET", p) if p.contains("/apps/") => {
                    if get_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                        (404, r#"{"error":"not found"}"#.into())
                    } else {
                        (401, r#"{"error":"unauthorized"}"#.into())
                    }
                }
                ("POST", p) if p.contains("/apps") && !p.contains("/machines") => {
                    (409, r#"{"error":"conflict"}"#.into())
                }
                _ => (200, "{}".into()),
            })
            .await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: "tg-fly-auth-confirm".into(),
            skip_ready_wait: true,
            ..spec()
        });

        let error = provider.create().await.unwrap_err();
        assert!(
            error
                .downcast_ref::<crate::provider::ProviderAuthExpired>()
                .is_some()
        );
        assert!(
            !hits
                .lock()
                .unwrap()
                .iter()
                .any(|hit| hit.starts_with("POST / "))
        );
        assert!(
            read_scoped_record(&provider, "tg-fly-auth-confirm")
                .await
                .unwrap()
                .is_some()
        );
        let account = thegn_core::managed_ssh::account_label(&provider.spec.key_path);
        assert!(
            thegn_core::managed_ssh::read("fly", &account, "tg-fly-auth-confirm")
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancellation_during_custody_record_keeps_reservation_paired() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-fly-cancel-custody";
        let started = std::sync::Arc::new(std::sync::Barrier::new(2));
        let resume = std::sync::Arc::new(std::sync::Barrier::new(2));
        let finished = std::sync::Arc::new(std::sync::Barrier::new(2));
        *CUSTODY_RECORD_PAUSE.lock().unwrap() = Some((
            name.into(),
            started.clone(),
            resume.clone(),
            finished.clone(),
        ));
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _srv) = routed_fly_server(hits.clone(), |_, _, _| (404, "{}".into())).await;
        let provider = std::sync::Arc::new(FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: name.into(),
            skip_ready_wait: true,
            ..spec()
        }));
        let create_provider = provider.clone();
        let create = tokio::spawn(async move { create_provider.create().await });

        tokio::task::spawn_blocking(move || started.wait())
            .await
            .unwrap();
        create.abort();
        assert!(create.await.unwrap_err().is_cancelled());
        assert!(
            provider.create().await.is_err(),
            "same-name retry must be held by the reservation"
        );
        assert!(
            hits.lock().unwrap().is_empty(),
            "retry must not reach Fly before custody completes"
        );

        resume.wait();
        tokio::task::spawn_blocking(move || finished.wait())
            .await
            .unwrap();
        *CUSTODY_RECORD_PAUSE.lock().unwrap() = None;

        let intent = read_scoped_record(&provider, name)
            .await
            .unwrap()
            .expect("cancelled create remains reconcilable");
        assert_eq!(intent.state, "creating");
        let account = thegn_core::managed_ssh::account_label(&provider.spec.key_path);
        assert!(
            thegn_core::managed_ssh::read("fly", &account, name)
                .unwrap()
                .is_some()
        );
    }

    /// A 409/422 counts as "already exists" only once a follow-up GET sees the
    /// app (a concurrent create won the race) and its Machine proves this
    /// controller and account own it.
    #[tokio::test]
    async fn ensure_app_conflict_is_success_only_when_the_app_is_confirmed() {
        for (confirmed, expect_ok) in [(true, true), (false, false)] {
            let gets = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
            let counter = gets.clone();
            let account = std::sync::Arc::new(Mutex::new(String::new()));
            let owner_account = account.clone();
            let (base, _srv) = routed_fly_server(hits.clone(), move |method, path, _| {
                match method {
                    "GET" if path.contains("/machines") => (
                        200,
                        format!(
                            r#"[{{"id":"machine-1","name":"tg-test-app","state":"started","config":{{"metadata":{{"managed-by":"thegn","{}":"controller-a","{}":"{}"}}}}}}]"#,
                            crate::vps::CONTROLLER_KEY,
                            FLY_ACCOUNT_KEY,
                            owner_account.lock().unwrap()
                        ),
                    ),
                    "GET" => {
                        let n = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if n > 0 && confirmed {
                            (200, r#"{"name":"tg-test-app"}"#.into())
                        } else {
                            (404, r#"{"error":"not found"}"#.into())
                        }
                    }
                    _ => (409, r#"{"error":"conflict"}"#.into()),
                }
            })
            .await;
            let mut fly_spec = spec();
            fly_spec.api_base = base;
            let provider = FlyProvider::new(fly_spec);
            *account.lock().unwrap() = provider.account().unwrap();
            let result = provider
                .ensure_app("tg-test-app", "org", "controller-a")
                .await;
            assert_eq!(
                result.is_ok(),
                expect_ok,
                "confirmed={confirmed}: {result:?}"
            );
            if let Err(error) = result {
                assert!(error.to_string().contains("failed (409"), "{error:#}");
            }
            assert_eq!(gets.load(std::sync::atomic::Ordering::SeqCst), 2);
        }
    }

    /// Serve `script` responses in order (the last one repeats), recording
    /// each raw request so a test can see which calls were made.
    async fn scripted_server(
        script: Vec<(u16, &'static str)>,
    ) -> (
        String,
        std::sync::Arc<Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let handle = tokio::spawn(async move {
            let mut next = 0usize;
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let (code, body) = script[next.min(script.len() - 1)];
                next += 1;
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                log.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).to_string());
                let resp = format!(
                    "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await; // best-effort: client may be gone
                let _ = sock.flush().await; // best-effort: client may be gone
            }
        });
        (base, seen, handle)
    }

    /// Regression: an errored GraphQL IP lookup (auth, transient) used to read
    /// as "no IPv4", so `ensure_ipv4` allocated a second billed address.
    #[tokio::test]
    async fn errored_ipv4_lookup_does_not_allocate_another_address() {
        let (base, seen, _srv) = scripted_server(vec![(
            200,
            r#"{"data":null,"errors":[{"message":"temporarily unavailable"}]}"#,
        )])
        .await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            ..spec()
        });
        let error = provider.ensure_ipv4("tg-app").await.unwrap_err();
        assert!(
            format!("{error:#}").contains("fly graphql response contained 1 error(s)"),
            "{error:#}"
        );
        assert_eq!(seen.lock().unwrap().len(), 1, "only the lookup is sent");
    }

    /// Regression: one failed status read used to abort `wait_started`, and
    /// create then deleted the whole app although the machine was booting.
    #[tokio::test]
    async fn wait_started_retries_a_transient_status_failure() {
        let (base, seen, _srv) =
            scripted_server(vec![(503, "{}"), (200, r#"{"id":"m1","state":"started"}"#)]).await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base,
            ..spec()
        });
        provider.wait_started("tg-app", "m1").await.unwrap();
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn wait_started_returns_auth_status_without_retrying() {
        let (base, seen, _srv) = scripted_server(vec![(401, "{}")]).await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base,
            ..spec()
        });
        let error = provider.wait_started("tg-app", "m1").await.unwrap_err();
        assert!(error.to_string().contains("401"), "{error:#}");
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn wait_started_deadline_includes_control_gate_wait() {
        let (base, seen, _srv) =
            scripted_server(vec![(200, r#"{"id":"m1","state":"started"}"#)]).await;
        let authority = crate::provider::authority_key(&base).unwrap();
        let mut permits = Vec::new();
        for _ in 0..crate::provider::CONTROL_PER_AUTHORITY_CONCURRENCY {
            permits.push(
                crate::provider::CONTROL_GATE
                    .try_acquire(&authority)
                    .unwrap(),
            );
        }
        let provider = FlyProvider::new(FlySpec {
            api_base: base,
            ..spec()
        });
        let error = provider
            .wait_started_within(
                "tg-app",
                "m1",
                Duration::from_millis(30),
                Duration::from_millis(5),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("not started"), "{error:#}");
        assert!(
            seen.lock().unwrap().is_empty(),
            "deadline must cancel before GET"
        );
        drop(permits);
    }

    #[tokio::test]
    async fn wait_started_reports_the_last_failure_at_the_deadline() {
        let (base, _seen, _srv) = scripted_server(vec![(503, "{}")]).await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base,
            ..spec()
        });
        let error = provider
            .wait_started_within(
                "tg-app",
                "m1",
                Duration::from_millis(300),
                Duration::from_millis(20),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("not started"), "{error}");
        assert!(error.contains("503"), "{error}");
    }

    /// Regression: a 4xx on machine-create (after the app + dedicated IPv4 have
    /// been created) must NOT orphan the billable resources. The old code just
    /// dropped the ledger record on any "failed (4…" — leaving an invisible
    /// billing app/IP. The fix best-effort-DELETEs the app (cascading IP +
    /// machine) and only clears the record when that teardown succeeds.
    #[tokio::test(flavor = "current_thread")]
    async fn create_4xx_after_app_exists_tears_down_not_orphans() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _srv) = fake_fly_server_with_destroy_state(
            hits.clone(),
            Some(0),
            false,
            FakeMachines::EmptyUntilCreated,
        )
        .await;
        let s = FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: "tg-fly-leak".into(),
            skip_ready_wait: true,
            ..spec()
        };
        let provider = FlyProvider::new(s);
        let res = provider.create().await;
        assert!(res.is_err(), "machine 422 must surface as an error");

        // The app + IP were created (app POST + GraphQL allocate both fired) and
        // then a DELETE reaped them.
        let seen = hits.lock().unwrap().clone();
        assert!(
            seen.iter().any(|h| h.starts_with("DELETE")),
            "cleanup DELETE must fire to reap the leaked app/IP; saw {seen:?}"
        );
        // The rejected POST left no Machine, so the proof saw an empty list.
        assert!(
            seen.iter()
                .any(|h| h.starts_with("GET ") && h.contains("/machines")),
            "teardown must check the app's Machine list; saw {seen:?}"
        );
        // Teardown succeeded ⇒ the intent record is cleared (destroy removes it),
        // so nothing is left orphaned AND invisible to list().
        assert!(
            read_scoped_record(&provider, "tg-fly-leak")
                .await
                .unwrap()
                .is_none(),
            "record must be gone after a successful teardown, not orphaned"
        );
        let ops = ledger_io_ops("tg-fly-leak");
        assert!(ops.contains(&"read_custody"), "{ops:?}");
        assert!(ops.contains(&"record_revoked"), "{ops:?}");
        assert!(ops.contains(&"registry_remove"), "{ops:?}");
        let on_runtime = ledger_io_on("tg-fly-leak", std::thread::current().id());
        assert!(
            on_runtime.is_empty(),
            "rollback local I/O ran on runtime: {on_runtime:?}"
        );
    }

    /// Seed a `state` row whose create never persisted a Machine id, plus its
    /// SSH custody, against a fake app listing `machines`.
    async fn pending_destroy_fixture(
        name: &str,
        state: &str,
        machines: FakeMachines,
    ) -> (
        FlyProvider,
        registry::ScopedRecord,
        std::sync::Arc<Mutex<Vec<String>>>,
    ) {
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _srv) =
            fake_fly_server_with_destroy_state(hits.clone(), Some(0), false, machines).await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: name.into(),
            ..spec()
        });
        let row = registry::ScopedRecord::new(
            provider.scoped_key(name).await.unwrap(),
            registry::VpsRecord {
                name: name.to_owned(),
                provider: LEDGER_PROVIDER.to_owned(),
                state: state.to_owned(),
                instance_id: String::new(),
                ip: String::new(),
                created_at: 1,
                intent_id: Some("fly-app-created:test".into()),
                owner: String::new(),
                account: provider.account().unwrap(),
                worktree: String::new(),
            },
        )
        .unwrap();
        registry::reserve_scoped_at(&registry::dir(), &row, 5).unwrap();
        authorize_custody(&provider, name);
        (provider, row, hits)
    }

    fn authorize_custody(provider: &FlyProvider, name: &str) {
        thegn_core::managed_ssh::record_authorized(
            "fly",
            &thegn_core::managed_ssh::account_label(&provider.spec.key_path),
            name,
            &provider.spec.key_path,
            TEST_PUBKEY,
        )
        .unwrap();
    }

    fn delete_fired(hits: &Mutex<Vec<String>>) -> bool {
        hits.lock()
            .unwrap()
            .iter()
            .any(|h| h.starts_with("DELETE "))
    }

    /// Regression (THE-4229): the app of a create that never gained a Machine
    /// could not be destroyed, so it and its IPv4 kept billing.
    #[tokio::test]
    async fn destroy_of_pending_row_with_machineless_app_deletes_it() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-fly-pending";
        let (provider, _, hits) =
            pending_destroy_fixture(name, "creating", FakeMachines::Empty).await;
        provider.destroy(name).await.unwrap();
        assert!(delete_fired(&hits));
        assert!(read_scoped_record(&provider, name).await.unwrap().is_none());
    }

    /// A first rollback whose DELETE failed leaves the row `destroying` with no
    /// Machine id; the retry must still be able to delete the app.
    #[tokio::test]
    async fn destroy_of_pending_row_retries_from_destroying() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-fly-pending-retry";
        let (provider, _, hits) =
            pending_destroy_fixture(name, "destroying", FakeMachines::Empty).await;
        provider.destroy_remote_scoped(name).await.unwrap();
        assert!(delete_fired(&hits));
    }

    #[tokio::test]
    async fn destroy_of_pending_row_refuses_a_foreign_machine() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-fly-pending-foreign";
        let (provider, row, hits) =
            pending_destroy_fixture(name, "creating", FakeMachines::Foreign).await;
        let error = provider.destroy_remote_scoped(name).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("has no managed Machine proving controller ownership"),
            "{error:#}"
        );
        assert!(!delete_fired(&hits));
        assert_eq!(
            registry::read_scoped_at(&registry::dir(), &row.key).unwrap(),
            Some(row)
        );
    }

    #[tokio::test]
    async fn destroy_of_pending_row_refuses_a_foreign_destroying_machine() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-fly-pending-foreign-destroying";
        let (provider, row, hits) =
            pending_destroy_fixture(name, "creating", FakeMachines::ForeignDestroying).await;
        let error = provider.destroy_remote_scoped(name).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("has no managed Machine proving controller ownership"),
            "{error:#}"
        );
        assert!(!delete_fired(&hits));
        assert_eq!(
            registry::read_scoped_at(&registry::dir(), &row.key).unwrap(),
            Some(row)
        );
    }

    #[tokio::test]
    async fn destroy_of_pending_row_refuses_failed_machine_inventory_lookup() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-fly-pending-inventory-failed";
        let (provider, row, hits) =
            pending_destroy_fixture(name, "creating", FakeMachines::FailedLookup).await;
        let error = provider.destroy_remote_scoped(name).await.unwrap_err();
        assert!(error.to_string().contains("503"), "{error:#}");
        assert!(!delete_fired(&hits));
        assert_eq!(
            registry::read_scoped_at(&registry::dir(), &row.key).unwrap(),
            Some(row)
        );
    }

    #[tokio::test]
    async fn create_rejects_existing_empty_app_and_destroy_refuses_it() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _srv) = fake_fly_server_with_destroy_state(
            hits.clone(),
            Some(0),
            false,
            FakeMachines::ExistingEmpty,
        )
        .await;
        let name = "tg-fly-existing-empty";
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: name.into(),
            ..spec()
        });
        let error = provider.create().await.unwrap_err();
        assert!(
            error.to_string().contains("no managed Machine"),
            "{error:#}"
        );
        let destroy_error = provider.destroy_remote_scoped(name).await.unwrap_err();
        assert!(
            destroy_error.to_string().contains("no managed Machine"),
            "{destroy_error:#}"
        );
        assert!(!delete_fired(&hits));
        assert!(read_scoped_record(&provider, name).await.unwrap().is_some());
        assert!(
            registry::read_scoped_at(&registry::dir(), &provider.scoped_key(name).await.unwrap())
                .unwrap()
                .is_some()
        );
    }

    /// Destroy a seeded row against a Fly API that answers every request with
    /// `status`. Returns the result, the row left in the ledger, and the hits.
    async fn destroy_with_app_status(
        name: &str,
        state: &str,
        instance_id: &str,
        intent_id: Option<&str>,
        status: u16,
    ) -> (Result<()>, Option<registry::VpsRecord>, Vec<String>) {
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _srv) =
            routed_fly_server(hits.clone(), move |_, _, _| (status, "{}".into())).await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: name.into(),
            ..spec()
        });
        let row = registry::ScopedRecord::new(
            provider.scoped_key(name).await.unwrap(),
            registry::VpsRecord {
                name: name.to_owned(),
                provider: LEDGER_PROVIDER.to_owned(),
                state: state.to_owned(),
                instance_id: instance_id.to_owned(),
                ip: String::new(),
                created_at: 1,
                intent_id: intent_id.map(str::to_owned),
                owner: String::new(),
                account: provider.account().unwrap(),
                worktree: String::new(),
            },
        )
        .unwrap();
        registry::reserve_scoped_at(&registry::dir(), &row, 5).unwrap();
        authorize_custody(&provider, name);
        let result = provider.destroy(name).await;
        let left = read_scoped_record(&provider, name).await.unwrap();
        let custody = thegn_core::managed_ssh::read(
            "fly",
            &thegn_core::managed_ssh::account_label(&provider.spec.key_path),
            name,
        )
        .unwrap();
        assert_eq!(
            left.is_some(),
            custody.is_some(),
            "row and custody diverged"
        );
        let seen = hits.lock().unwrap().clone();
        (result, left, seen)
    }

    /// Regression (THE-4678): the ownership check failed on the 404 of an app
    /// that was already gone, so its row stayed and kept using cap space.
    #[tokio::test]
    async fn destroy_retires_the_row_when_the_app_is_already_gone() {
        let _state = thegn_core::testenv::IsolatedState::new();
        for (name, state, instance_id, intent_id) in [
            ("tg-fly-gone-ready", "ready", "machine-1", None),
            ("tg-fly-gone-destroying", "destroying", "machine-1", None),
            (
                "tg-fly-gone-pending",
                "creating",
                "",
                Some("fly-app-created:test"),
            ),
        ] {
            let (result, left, hits) =
                destroy_with_app_status(name, state, instance_id, intent_id, 404).await;
            result.unwrap_or_else(|error| panic!("{name}: {error:#}"));
            assert_eq!(left, None, "{name}");
            assert!(
                !hits.iter().any(|hit| hit.starts_with("DELETE ")),
                "{hits:?}"
            );
        }
    }

    #[tokio::test]
    async fn destroy_keeps_the_row_when_the_app_lookup_fails() {
        let _state = thegn_core::testenv::IsolatedState::new();
        for status in [401, 403, 500] {
            for state in ["ready", "destroying"] {
                let name = format!("tg-fly-lookup-{status}-{state}");
                let (result, left, hits) =
                    destroy_with_app_status(&name, state, "machine-1", None, status).await;
                assert!(result.is_err(), "{name}");
                assert_eq!(left.expect("row kept").state, state, "{name}");
                assert!(
                    !hits.iter().any(|hit| hit.starts_with("DELETE ")),
                    "{hits:?}"
                );
            }
        }
    }

    /// A create that has not recorded its app yet may still be in flight, so a
    /// 404 does not prove that its app is gone for good.
    #[tokio::test]
    async fn destroy_keeps_an_unproven_creating_row_on_404() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let (result, left, _) =
            destroy_with_app_status("tg-fly-inflight", "creating", "", Some("test"), 404).await;
        assert!(result.is_err());
        assert_eq!(left.expect("row kept").state, "creating");
    }

    /// A failed app lookup refuses even when the Machine list still proves
    /// ownership, including for a `creating` row with no app-create marker.
    #[tokio::test]
    async fn destroy_refuses_an_app_500_despite_machine_ownership() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let controller = crate::vps::controller::controller_id().unwrap();
        let account = std::sync::Arc::new(Mutex::new(String::new()));
        let owner_account = account.clone();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _srv) = routed_fly_server(hits.clone(), move |method, path, _| {
            if method == "GET" && path.ends_with("/machines") {
                (
                    200,
                    format!(
                        r#"[{{"id":"machine-1","name":"x","state":"started","config":{{"metadata":{{"managed-by":"thegn","{}":"{}","{}":"{}"}}}}}}]"#,
                        crate::vps::CONTROLLER_KEY,
                        controller,
                        FLY_ACCOUNT_KEY,
                        owner_account.lock().unwrap()
                    ),
                )
            } else {
                (500, "{}".into())
            }
        })
        .await;
        let name = "tg-fly-app-500";
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: name.into(),
            ..spec()
        });
        *account.lock().unwrap() = provider.account().unwrap();
        let row = registry::ScopedRecord::new(
            provider.scoped_key(name).await.unwrap(),
            registry::VpsRecord {
                name: name.into(),
                provider: LEDGER_PROVIDER.into(),
                state: "creating".into(),
                instance_id: String::new(),
                ip: String::new(),
                created_at: 1,
                intent_id: Some("test".into()),
                owner: String::new(),
                account: provider.account().unwrap(),
                worktree: String::new(),
            },
        )
        .unwrap();
        registry::reserve_scoped_at(&registry::dir(), &row, 5).unwrap();
        authorize_custody(&provider, name);

        assert!(provider.destroy(name).await.is_err());
        assert!(!delete_fired(&hits));
        assert_eq!(
            registry::read_scoped_at(&registry::dir(), &row.key).unwrap(),
            Some(row)
        );
        assert!(
            thegn_core::managed_ssh::read(
                "fly",
                &thegn_core::managed_ssh::account_label(&provider.spec.key_path),
                name,
            )
            .unwrap()
            .is_some()
        );
    }

    /// When the app still exists, only pending rows may skip the Machine proof:
    /// a `ready` row whose Machine vanished is a different fault.
    #[tokio::test]
    async fn destroy_of_ready_row_still_requires_a_machine() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _srv) = fake_fly_server_without_machines(hits.clone()).await;
        let name = "tg-fly-ready-machineless";
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: name.into(),
            ..spec()
        });
        let row = install_scoped_ready(&provider, name).await;
        authorize_custody(&provider, name);
        let error = provider.destroy_remote_scoped(name).await.unwrap_err();
        assert!(
            error.to_string().contains("has no managed Machine"),
            "{error:#}"
        );
        assert!(!delete_fired(&hits));
        assert_eq!(
            registry::read_scoped_at(&registry::dir(), &row.key).unwrap(),
            Some(row)
        );
    }

    #[tokio::test]
    async fn create_auth_refusal_on_initial_app_lookup_preserves_ownership() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let _state = thegn_core::testenv::IsolatedState::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 2048];
            let count = socket.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..count]).to_string();
            let response =
                b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            socket.write_all(response).await.unwrap();
            request
        });
        let base = format!("http://{address}");
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: "tg-fly-auth-refusal".into(),
            skip_ready_wait: true,
            ..spec()
        });

        let error = provider.create().await.unwrap_err();
        assert!(
            error
                .downcast_ref::<crate::provider::ProviderAuthExpired>()
                .is_some()
        );
        assert_eq!(
            read_scoped_record(&provider, "tg-fly-auth-refusal")
                .await
                .unwrap()
                .unwrap()
                .state,
            "creating"
        );
        let account = thegn_core::managed_ssh::account_label(&provider.spec.key_path);
        assert!(
            thegn_core::managed_ssh::read("fly", &account, "tg-fly-auth-refusal")
                .unwrap()
                .is_some()
        );
        assert!(server.await.unwrap().starts_with("GET "));
    }

    #[tokio::test]
    async fn controller_id_load_failure_refuses_create_before_any_request() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _srv) = fake_fly_server(hits.clone()).await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            ..spec()
        });
        let id_path =
            crate::state_promote::state_root().join(crate::vps::controller::CONTROLLER_ID_FILE);
        std::fs::create_dir_all(id_path.parent().unwrap()).unwrap();
        std::fs::write(&id_path, b"malformed").unwrap();

        let error = provider.create().await.unwrap_err();
        assert!(
            error.to_string().contains(&id_path.display().to_string()),
            "controller id refusal should identify the file: {error:#}"
        );
        assert!(
            hits.lock().unwrap().is_empty(),
            "malformed controller id must refuse create before remote calls"
        );
    }

    #[test]
    fn image_and_size_overrides() {
        let s = FlySpec {
            image: "image:registry.fly.io/x:deployment-2".into(),
            size: "performance-1x".into(),
            region: "ams".into(),
            org_slug: "acme".into(),
            ..spec()
        };
        let admitted = s.admit_static(&s.metadata()).unwrap();
        assert_eq!(
            admitted.image.resolve(machines::DEFAULT_IMAGE),
            "registry.fly.io/x:deployment-2"
        );
        assert!(admitted.image.is_prebaked());
        assert_eq!(admitted.size.as_str(), "performance-1x");
        assert_eq!(admitted.region, "ams");
        assert_eq!(admitted.org_slug, "acme");
    }

    #[tokio::test]
    async fn owner_mismatch_refuses_ensure_exists_before_http() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-fly-owner-check";
        registry::write(&registry::VpsRecord {
            name: name.into(),
            provider: LEDGER_PROVIDER.into(),
            state: "ready".into(),
            instance_id: "machine-1".into(),
            ip: "192.0.2.1".into(),
            created_at: 1,
            intent_id: None,
            owner: registry::worktree_owner(b"/worktree/owner-a"),
            account: String::new(),
            worktree: String::new(),
        })
        .unwrap();
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _srv) = fake_fly_server(hits.clone()).await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: name.into(),
            ..spec()
        })
        .with_owner(registry::worktree_owner(b"/worktree/owner-b"));

        let error = crate::provider::Provider::Fly(provider)
            .ensure_exists(name)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("bound to a different worktree"));
        assert!(hits.lock().unwrap().is_empty(), "no Fly request is allowed");
    }

    #[tokio::test]
    async fn scoped_owner_mismatch_refuses_ensure_exists_before_http() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-fly-scoped-owner";
        let hits = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (base, _server) = fake_fly_server(hits.clone()).await;
        let provider = FlyProvider::new(FlySpec {
            api_base: base.clone(),
            graphql_url: format!("{base}/"),
            name: name.into(),
            ..spec()
        })
        .with_owner("owner-b".into());
        let row = registry::ScopedRecord::new(
            provider.scoped_key(name).await.unwrap(),
            registry::VpsRecord {
                name: name.into(),
                provider: LEDGER_PROVIDER.into(),
                state: "ready".into(),
                instance_id: "machine-1".into(),
                ip: "192.0.2.1".into(),
                created_at: 1,
                intent_id: None,
                owner: registry::worktree_owner(b"/worktree/owner-a"),
                account: provider.account().unwrap(),
                worktree: String::new(),
            },
        )
        .unwrap();
        registry::reserve_scoped_at(&registry::dir(), &row, 5).unwrap();
        let error = crate::provider::Provider::Fly(provider)
            .ensure_exists(name)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("different worktree"));
        assert!(hits.lock().unwrap().is_empty());
    }

    const MACHINES_FIXTURE: &str = r#"[
  {
    "id": "e7843d4ae11e48",
    "name": "tg-fly-1",
    "state": "started",
    "region": "iad",
    "created_at": "2026-11-14T12:00:00Z",
    "config": {
      "guest": { "cpu_kind": "shared", "cpus": 2, "memory_mb": 512 },
      "metadata": { "managed-by": "thegn" }
    }
  },
  {
    "id": "old",
    "name": "tg-fly-1",
    "state": "destroyed",
    "config": { "metadata": { "managed-by": "thegn" } }
  }
]
"#;

    #[test]
    fn fly_machine_maps_to_sandbox_info_pretty_and_minified() {
        let pretty = MACHINES_FIXTURE;
        let value: serde_json::Value = serde_json::from_str(pretty).unwrap();
        let minified = serde_json::to_string(&value).unwrap();
        assert!(!minified.contains('\n'));
        for text in [pretty, minified.as_str()] {
            let body: serde_json::Value = serde_json::from_str(text).unwrap();
            let info = sandbox_info_from_machines("tg-fly-1", &body)
                .unwrap()
                .unwrap();
            assert_eq!(info.id, "tg-fly-1");
            assert_eq!(info.name.as_deref(), Some("e7843d4ae11e48"));
            assert_eq!(info.state.as_deref(), Some("started"));
            assert_eq!(info.size.as_deref(), Some("shared-cpu-2x:512MB"));
            assert_eq!(info.region.as_deref(), Some("iad"));
            assert_eq!(info.created_at_ms, Some(1_794_657_600_000));
        }
    }

    #[test]
    fn fly_inventory_mapping_edges() {
        assert_eq!(
            fly_size_key("performance", 1, 2048),
            "performance-1x:2048MB"
        );
        assert_eq!(fly_size_key("shared", 1, 256), "shared-cpu-1x:256MB");
        let empty = serde_json::json!([]);
        assert_eq!(sandbox_info_from_machines("s", &empty).unwrap(), None);
        let malformed = serde_json::json!({"not": "an array"});
        assert!(sandbox_info_from_machines("s", &malformed).is_err());
        let bare = serde_json::json!([{
            "id": "m1",
            "state": "stopped",
            "config": { "metadata": { (machines::MANAGED_KEY): machines::MANAGED_VAL } }
        }]);
        let info = sandbox_info_from_machines("s", &bare).unwrap().unwrap();
        assert_eq!(info.size, None);
        assert_eq!(info.created_at_ms, None);
        assert_eq!(info.region, None);
        assert_eq!(info.state.as_deref(), Some("stopped"));
    }
}
