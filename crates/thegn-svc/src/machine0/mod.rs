//! **machine0** provider — a cloud-VM sandbox driven through machine0's remote
//! **MCP** endpoint (no `machine0` CLI binary), with an ssh **data plane**.
//!
//! Split by plane:
//! - **Control plane → MCP** (`mcp::Mcp0Client`): lifecycle (`vm_create` /
//!   `vm_get_by_name` / `vm_list` / `vm_destroy` / `vm_start` / `vm_suspend`),
//!   snapshots (`image_create` / `image_list`), and ssh-key import
//!   (`ssh_key_create_public` / `ssh_key_list`).
//! - **Data plane → ssh** (`crate::vps::ssh_shim::SshShim`): the interactive
//!   pane (`ExecKind::Ssh`), one-shot `run_exec`, file sync, and the NixOS
//!   `nixos-rebuild switch --flake` apply. machine0's MCP `ssh_exec` tool is
//!   one-shot with no PTY, so an interactive terminal must ride real ssh — the
//!   same shape as [`crate::vps::VpsProvider`]. We import *thegn's* managed
//!   public key so we hold the private half (managed-key private material is
//!   never returned over MCP).
//!
//! Request/response shaping is split into **pure** functions (`vm_create_args`,
//! `parse_vm`, `parse_vm_list`, `parse_image_list`, …) so the wire mapping is
//! unit-tested without a live endpoint.
//!
//! Tool names are centralized in [`tools`] and checked against the live server
//! by `thegn env test`.

pub mod attest;
pub mod mcp;
mod pending;

use std::future::Future;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, anyhow};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::provider::{
    CheckpointInfo, ExecKind, FileEntry, ProviderCheckpoints, ProviderFiles, RemoteProvider,
    SandboxHandle,
};
use crate::vps::ssh_shim::{CappedExec, SshShim};
use mcp::Mcp0Client;
use thegn_core::remote::SshTarget;

const VM_READY_BUDGET: std::time::Duration = std::time::Duration::from_secs(360);
const VM_READY_POLL: std::time::Duration = std::time::Duration::from_secs(4);
/// A lock holder is inside one create; bound contenders by the VM readiness budget.
const CREATE_LOCK_WAIT: std::time::Duration = VM_READY_BUDGET;
/// Poll at the same cadence as VM readiness checks.
const CREATE_LOCK_POLL: std::time::Duration = VM_READY_POLL;

async fn acquire_create_lock(
    lock: std::fs::File,
    wait: std::time::Duration,
) -> Result<std::fs::File> {
    let start = std::time::Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(std::fs::TryLockError::WouldBlock) => {
                let elapsed = start.elapsed();
                if elapsed >= wait {
                    return Err(anyhow!(
                        "machine0: another thegn process is creating a machine0 VM; refusing to count capacity concurrently (retry when it finishes)"
                    ));
                }
                tokio::time::sleep(CREATE_LOCK_POLL.min(wait.saturating_sub(elapsed))).await;
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(error).context("machine0: lock the create serialization file");
            }
        }
    }
}

async fn create_lock() -> Result<std::fs::File> {
    let file = tokio::task::spawn_blocking(|| {
        crate::vps::registry::open_lock_at(
            &crate::vps::registry::dir(),
            crate::vps::registry::MACHINE0_CREATE_LOCK,
        )
    })
    .await
    .context("machine0: create lock worker failed")??;
    acquire_create_lock(file, CREATE_LOCK_WAIT).await
}

/// MCP tool names used by this provider.
pub mod tools {
    pub const VM_CREATE: &str = "vm_create";
    pub const VM_GET_BY_NAME: &str = "vm_get_by_name";
    pub const VM_LIST: &str = "vm_list";
    pub const VM_DESTROY: &str = "vm_destroy";
    pub const VM_START: &str = "vm_start";
    pub const VM_STOP: &str = "vm_stop";
    pub const VM_SUSPEND: &str = "vm_suspend";
    /// Import an existing public key (we hold the private half). NOT
    /// `ssh_key_create_managed` (whose private key stays server-side).
    pub const SSH_KEY_CREATE_PUBLIC: &str = "ssh_key_create_public";
    pub const SSH_KEY_LIST: &str = "ssh_key_list";
    pub const IMAGE_CREATE: &str = "image_create";
    pub const IMAGE_LIST: &str = "image_list";
    pub const SIZE_LIST: &str = "size_list";

    /// Every MCP tool name called by this provider.
    pub const ALL: &[&str] = &[
        VM_CREATE,
        VM_GET_BY_NAME,
        VM_LIST,
        VM_DESTROY,
        VM_START,
        VM_STOP,
        VM_SUSPEND,
        SSH_KEY_CREATE_PUBLIC,
        SSH_KEY_LIST,
        IMAGE_CREATE,
        IMAGE_LIST,
        SIZE_LIST,
    ];
}

/// Return provider tool names absent from the server's `tools/list` response.
pub fn tool_drift(listed: &[String]) -> Vec<&'static str> {
    tools::ALL
        .iter()
        .copied()
        .filter(|expected| !listed.iter().any(|name| name.as_str() == *expected))
        .collect()
}

/// The remote user provisioning + attach run as (stock machine0 images — incl.
/// the NixOS image — boot with root + the injected key). Overridable via config;
/// the per-VM `defaultSSHUsername` from `vm_get` takes precedence.
pub const DEFAULT_USER: &str = "root";

/// The default machine0 image when `[env.<name>.provider] template` is unset:
/// NixOS 25.11 with a modern shell + dev tools baked in — thegn's preferred
/// substrate (reproducible, flake-provisionable).
pub const DEFAULT_IMAGE: &str = "nixos-25-11-loaded";

/// The default machine0 region when unset (machine0 requires a region and has no
/// server-side default).
pub const DEFAULT_REGION: &str = "us-east";

const PROVISION_UNIT: &str = "thegn-provision";
/// Same 1 MiB limit as `bridge::MAX_CAPTURE_BYTES`.
const REBUILD_OUTPUT_CAP: usize = 1024 * 1024;
/// Same 120-second budget as the SSH readiness `AUTH_BUDGET`.
const REBUILD_STOP_BUDGET: std::time::Duration = std::time::Duration::from_secs(120);
const REBUILD_STILL_ACTIVE_EXIT: i32 = 75;
const REBUILD_TOOL_MISSING_EXIT: i32 = 127;

fn rebuild_script(remote_ref: &str) -> String {
    format!(
        "unit={PROVISION_UNIT}\n\
if systemctl is-active --quiet \"$unit.service\"; then echo \"thegn: a previous provisioning run ($unit.service) is still active\" >&2; exit {REBUILD_STILL_ACTIVE_EXIT}; fi\n\
sr=$(command -v systemd-run) || {{ echo \"thegn: systemd-run not found\" >&2; exit {REBUILD_TOOL_MISSING_EXIT}; }}\n\
rb=$(command -v nixos-rebuild) || {{ echo \"thegn: nixos-rebuild not found\" >&2; exit {REBUILD_TOOL_MISSING_EXIT}; }}\n\
exec \"$sr\" --unit=\"$unit\" --wait --collect --pipe --quiet --setenv=PATH=\"$PATH\" -- \"$rb\" switch --flake {} </dev/null",
        thegn_core::util::sh_quote(remote_ref)
    )
}

fn stop_script() -> String {
    format!(
        "systemctl stop {PROVISION_UNIT}.service; if systemctl is-active --quiet {PROVISION_UNIT}.service; then exit 1; fi; exit 0"
    )
}

fn rebuild_outcome(remote_ref: &str, exec: &CappedExec) -> Result<()> {
    if exec.code == 0 {
        return Ok(());
    }
    let truncated = if exec.dropped > 0 {
        format!(" (earlier output truncated: {} bytes)", exec.dropped)
    } else {
        String::new()
    };
    match exec.code {
        REBUILD_STILL_ACTIVE_EXIT => Err(anyhow!(
            "machine0: a previous provisioning run ({PROVISION_UNIT}.service) is still active on the VM; not starting another (it was not interrupted){truncated}"
        )),
        REBUILD_TOOL_MISSING_EXIT => Err(anyhow!(
            "machine0: systemd-run / nixos-rebuild not found (or the rebuild exited 127):\n{}{truncated}",
            exec.output
        )),
        255 => Err(anyhow!(
            "machine0: ssh transport failed during nixos-rebuild; remote state unknown:\n{}{truncated}",
            exec.output
        )),
        code => Err(anyhow!(
            "machine0: nixos-rebuild --flake {remote_ref} failed (exit {code}):\n{}{truncated}",
            exec.output
        )),
    }
}

/// Everything needed to drive one named machine0 VM (resolved host-side from
/// `[env.<name>.provider]` + thegn's managed keypair).
#[derive(Debug, Clone)]
pub struct Machine0Spec {
    /// MCP endpoint (empty ⇒ [`mcp::DEFAULT_ENDPOINT`]).
    pub endpoint: String,
    /// The resolved `x-api-key` (never logged / never on an argv).
    pub api_key: String,
    /// Stable configured credential reference used for local account identity;
    /// this is never the resolved credential value.
    pub account_identity: String,
    /// The VM name to manage (the resolved sandbox id).
    pub name: String,
    /// `imageName` at create, e.g. `"nixos-25-11-loaded"` (empty ⇒ machine0's
    /// account default, which machine0 may reject — configure `template`).
    pub image: String,
    /// Explicit vendor size name (e.g. `"large"`). Empty or `"auto"` ⇒ resolve
    /// dynamically from [`size_req`](Self::size_req) against `size_list`.
    pub size: String,
    /// Multidimensional size requirements used when `size` is unset/`auto`:
    /// pick the cheapest machine0 size meeting all of them.
    pub size_req: SizeReq,
    /// Vendor region (empty ⇒ machine0 default).
    pub region: String,
    /// NixOS only: a flake ref applied post-create via `nixos-rebuild switch
    /// --flake <ref>` over ssh (empty ⇒ skip). A local flake uses an absolute
    /// path, resolves to a canonical directory containing a regular `flake.nix`,
    /// then uploads into a digest-named generation. Remote refs need a supported
    /// source and immutable hexadecimal revision.
    pub provision_flake: String,
    /// SSH username (empty ⇒ [`DEFAULT_USER`]).
    pub ssh_user: String,
    /// Managed private key path + its OpenSSH public line (imported at create).
    pub key_path: PathBuf,
    pub pubkey: String,
    /// Hard cap on concurrently-managed VMs (0 ⇒ default 5) — the spend
    /// guardrail enforced at create.
    pub max_instances: u32,
    /// Ceiling on a VM's lifetime in seconds (0 ⇒ off). Not enforced: machine0
    /// has no lifetime reaper.
    pub max_lifetime_secs: u64,
    /// Test hook: skip the readiness/reachability wait after create (mock
    /// endpoints can't answer ssh). Never set outside tests.
    #[doc(hidden)]
    pub skip_ready_wait: bool,
}

impl Machine0Spec {
    fn max_instances(&self) -> usize {
        if self.max_instances == 0 {
            5
        } else {
            self.max_instances as usize
        }
    }
}

/// The fallback size when `size` is unset/`auto` and no requirements are given.
pub const DEFAULT_SIZE: &str = "large";

/// Multidimensional size requirements — the cheapest machine0 size meeting ALL
/// of these is chosen when no explicit `size` is configured. `0` / `false` =
/// unconstrained on that axis.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SizeReq {
    /// Minimum vCPUs.
    pub min_vcpu: u32,
    /// Minimum RAM (GiB).
    pub min_ram_gb: u32,
    /// Minimum disk (GiB).
    pub min_disk_gb: u32,
    /// Require a GPU size.
    pub gpu: bool,
    /// Require NVMe-backed local disk.
    pub nvme: bool,
}

impl SizeReq {
    pub fn is_empty(&self) -> bool {
        self.min_vcpu == 0
            && self.min_ram_gb == 0
            && self.min_disk_gb == 0
            && !self.gpu
            && !self.nvme
    }
}

/// One machine0 size as returned by `size_list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Machine0Size {
    pub name: String,
    pub vcpu: u32,
    pub ram_gb: u32,
    pub disk_gb: u32,
    pub gpu: bool,
    pub nvme: bool,
    /// Price per hour in micro-dollars (the ranking key — cheapest wins).
    pub price_micro: u64,
}

/// A machine0 VM as seen by the control plane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Machine0Vm {
    pub id: String,
    pub name: String,
    pub status: String,
    pub address: Option<String>,
    pub user: Option<String>,
}

struct FlakePlan {
    identity: String,
    remote_ref: String,
    gen_dir: Option<String>,
    tree: Option<FlakeTree>,
}

/// The async driver: MCP lifecycle + ssh exec/files for one named VM.
pub struct Machine0Provider {
    mcp: Mcp0Client,
    spec: Machine0Spec,
    readiness_check: Option<ReadinessCheck>,
    /// Resolved `(public address, ssh user)`, cached per provider instance.
    endpoint: Mutex<Option<(String, String)>>,
}

type ReadinessCheck =
    std::sync::Arc<dyn Fn(String, String, String) -> BoxFuture<'static, Result<()>> + Send + Sync>;

impl Machine0Provider {
    pub fn new(spec: Machine0Spec) -> Self {
        let mcp = Mcp0Client::new(&spec.endpoint, &spec.api_key);
        Machine0Provider {
            mcp,
            spec,
            readiness_check: None,
            endpoint: Mutex::new(None),
        }
    }

    /// Override the SSH readiness probe at the provider boundary.
    ///
    /// Production providers leave this unset and use the real SSH check. This
    /// seam lets local provider fakes exercise lifecycle behavior without an
    /// SSH daemon or machine0 account.
    #[doc(hidden)]
    #[must_use]
    pub fn with_readiness_check<F>(mut self, check: F) -> Self
    where
        F: Fn(String, String, String) -> BoxFuture<'static, Result<()>> + Send + Sync + 'static,
    {
        self.readiness_check = Some(std::sync::Arc::new(check));
        self
    }

    pub fn spec(&self) -> &Machine0Spec {
        &self.spec
    }

    /// List the MCP tool names currently advertised by machine0.
    pub async fn list_tools(&self) -> Result<Vec<String>> {
        self.mcp.list_tools().await
    }

    fn pending_scope(&self) -> String {
        let material = match crate::provider::authority_key(self.mcp.endpoint()) {
            Ok(endpoint) if !self.spec.account_identity.is_empty() => {
                format!("machine0\0{endpoint}\0{}", self.spec.account_identity)
            }
            // Invalid authority or missing stable account identity cannot be
            // safely separated. Put these unresolved intents in one bucket.
            _ => "machine0\0unknown-authority\0unknown-account".to_string(),
        };
        sha256_hex(material.as_bytes())
    }

    // --- control plane (MCP) ------------------------------------------------

    /// Call an MCP tool, surfacing machine0's **business errors** — which arrive
    /// as an `{ "error": …, "message": … }` object *inside* a 200 tool result
    /// (not a JSON-RPC error, not `isError`) — as a hard failure. Without this a
    /// failed `vm_start`/`vm_stop` would look like success.
    async fn call(&self, name: &str, args: Value) -> Result<Value> {
        let v = self.mcp.call_tool(name, args).await?;
        if let Some(err) = v.get("error").and_then(Value::as_str) {
            let msg = v.get("message").and_then(Value::as_str).unwrap_or(err);
            return Err(mcp::DefiniteRefusal::new(format!("machine0 {name}: {err}: {msg}")).into());
        }
        Ok(v)
    }

    async fn call_with_request_id(
        &self,
        name: &str,
        args: Value,
        request_id: u64,
    ) -> Result<Value> {
        let v = self
            .mcp
            .call_tool_with_request_id(name, args, request_id)
            .await?;
        if let Some(err) = v.get("error").and_then(Value::as_str) {
            let msg = v.get("message").and_then(Value::as_str).unwrap_or(err);
            return Err(mcp::DefiniteRefusal::new(format!("machine0 {name}: {err}: {msg}")).into());
        }
        Ok(v)
    }

    async fn call_priority(&self, name: &str, args: Value) -> Result<Value> {
        let v = self.mcp.call_tool_priority(name, args).await?;
        if let Some(err) = v.get("error").and_then(Value::as_str) {
            let msg = v.get("message").and_then(Value::as_str).unwrap_or(err);
            return Err(mcp::DefiniteRefusal::new(format!("machine0 {name}: {err}: {msg}")).into());
        }
        Ok(v)
    }

    /// Look up a VM by name; `Ok(None)` when it does not exist (idempotent
    /// destroy / existence checks). A genuine transport/API failure propagates.
    async fn vm_by_name(&self, name: &str) -> Result<Option<Machine0Vm>> {
        match self
            .call(tools::VM_GET_BY_NAME, json!({ "name": name }))
            .await
        {
            Ok(v) => Ok(parse_vm(&v)),
            Err(e) if names_absent_vm(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Look up a VM for destroy. Unlike the ordinary existence checks, an
    /// unrecognized or ambiguous response must never be treated as absence.
    async fn vm_by_name_for_destroy(&self, name: &str) -> Result<Option<Machine0Vm>> {
        match self
            .call_priority(tools::VM_GET_BY_NAME, json!({ "name": name }))
            .await
        {
            Ok(v) => vm_for_destroy_response(&v, name),
            Err(e) if names_absent_vm(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Import thegn's managed public key (idempotent — reuse a same-material key
    /// already registered), returning its key id for `vm_create.sshKeyId`. Uses
    /// `ssh_key_create_public` (import — we hold the private half) so our own ssh
    /// works; `ssh_key_create_managed` would keep the private key server-side.
    async fn ensure_ssh_key(&self) -> Result<String> {
        let listed = self.call(tools::SSH_KEY_LIST, json!({})).await?;
        if let Some((id, _)) = parse_ssh_key_list(&listed)?
            .into_iter()
            .find(|(_, pk)| same_pubkey(pk, &self.spec.pubkey))
        {
            return Ok(id);
        }
        // Name/fileName by the SHA-256 of the decoded key so distinct keys never collide on
        // a fixed name (machine0 requires a `fileName` too). The name is also scoped by
        // provider and account.
        let account = thegn_core::managed_ssh::account_label(&self.spec.key_path);
        let name = thegn_core::managed_ssh::scoped_vendor_key_name(
            "machine0",
            &account,
            self.spec.pubkey.trim(),
        )
        .context("machine0: the managed public key is not a valid OpenSSH key")?;
        let created = self
            .call(
                tools::SSH_KEY_CREATE_PUBLIC,
                json!({
                    "name": name,
                    "fileName": format!("{name}.pub"),
                    "publicKey": self.spec.pubkey.trim(),
                    "isDefault": false,
                }),
            )
            .await?;
        parse_created_id(&created)
            .ok_or_else(|| anyhow!("machine0: no ssh key id in create response: {created}"))
    }

    /// Resolve the vendor size to create at. An explicit `size` (not `auto`)
    /// wins verbatim. Otherwise query `size_list` and pick the **cheapest** size
    /// meeting every `size_req` dimension (cpu/ram/disk/gpu/nvme); with no
    /// requirements, fall back to [`DEFAULT_SIZE`].
    async fn resolve_size(&self) -> Result<String> {
        let explicit = self.spec.size.trim();
        if !explicit.is_empty() && !explicit.eq_ignore_ascii_case("auto") {
            return Ok(explicit.to_string());
        }
        if self.spec.size_req.is_empty() {
            return Ok(DEFAULT_SIZE.to_string());
        }
        let v = self.call(tools::SIZE_LIST, json!({})).await?;
        let sizes = parse_size_list(&v);
        pick_size(&sizes, &self.spec.size_req).ok_or_else(|| {
            anyhow!(
                "machine0: no size satisfies the requirements ({:?}); see `machine0 sizes`",
                self.spec.size_req
            )
        })
    }

    /// Create the VM named `name` from `image`, waiting until it is RUNNING +
    /// reachable. Returns the live VM (with its address + ssh user). Empty
    /// `image` ⇒ [`DEFAULT_IMAGE`]; the size is resolved (dynamic, per
    /// [`Self::resolve_size`]).
    async fn spawn(
        &self,
        name: &str,
        image: &str,
        create_guard: &std::fs::File,
    ) -> Result<(Machine0Vm, pending::PendingCreate)> {
        let key_id = self.ensure_ssh_key().await?;
        let image = {
            let i = image.trim();
            if i.is_empty() { DEFAULT_IMAGE } else { i }
        };
        let size = self.resolve_size().await?;
        let region = {
            let r = self.spec.region.trim();
            if r.is_empty() { DEFAULT_REGION } else { r }
        };
        let args = vm_create_args(name, image, &size, region, &key_id);
        let scope = self.pending_scope();
        let pending = tokio::task::spawn_blocking({
            let name = name.to_string();
            let scope = scope.clone();
            let lock_guard = create_guard
                .try_clone()
                .context("machine0: duplicate create lock for intent publication")?;
            move || {
                let _lock_guard = lock_guard;
                pending::record_at(&crate::vps::registry::dir(), &scope, &name)
            }
        })
        .await
        .context("machine0: pending create record worker failed")??;

        if let Err(error) = self
            .call_with_request_id(tools::VM_CREATE, args, pending.request_id)
            .await
        {
            if mcp::is_definite_refusal(&error) || crate::provider::is_provider_auth_expired(&error)
            {
                let registry = crate::vps::registry::dir();
                let name = name.to_string();
                let scope = scope.clone();
                let generation = pending.generation.clone();
                let lock_guard = create_guard
                    .try_clone()
                    .context("machine0: duplicate create lock for refusal retirement")?;
                match tokio::task::spawn_blocking(move || {
                    let _lock_guard = lock_guard;
                    retire_pending_after_create_error_at(
                        &registry,
                        &scope,
                        &name,
                        &generation,
                        true,
                    )
                })
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(removal_error)) => tracing::warn!(
                        %removal_error,
                        "machine0: failed to remove refused pending create record"
                    ),
                    Err(join_error) => tracing::warn!(
                        %join_error,
                        "machine0: pending create refusal cleanup worker failed"
                    ),
                }
                return Err(error);
            }
            return Err(error).with_context(|| pending_outcome_unknown(name));
        }
        let registry = crate::vps::registry::dir();
        let scope = pending.scope.clone();
        let record_name = name.to_string();
        let generation = pending.generation.clone();
        let lock_guard = create_guard
            .try_clone()
            .context("machine0: duplicate create lock for acceptance publication")?;
        let accepted = tokio::task::spawn_blocking(move || {
            let _lock_guard = lock_guard;
            pending::mark_accepted_at(&registry, &scope, &record_name, &generation)
        })
        .await
        .context("machine0: accepted create record worker failed")??;
        anyhow::ensure!(
            accepted,
            "machine0: create intent generation changed before acceptance was recorded"
        );
        self.ensure_inventory_contains(name).await?;
        let vm = self
            .await_created_vm(name)
            .await
            .with_context(|| pending_outcome_unknown(name))?;
        Ok((vm, pending))
    }

    async fn await_created_vm(&self, name: &str) -> Result<Machine0Vm> {
        after_vm_create(crate::vps::registry::dir(), name.to_string(), async {
            if self.spec.skip_ready_wait {
                return Ok(self.vm_by_name(name).await?.unwrap_or(Machine0Vm {
                    id: String::new(),
                    name: name.to_string(),
                    status: "RUNNING".into(),
                    address: None,
                    user: None,
                }));
            }
            let vm = self.ensure_running_vm(name).await?;
            let ip = vm
                .address
                .clone()
                .ok_or_else(|| anyhow!("machine0: vm {name} has no address after RUNNING"))?;
            let user = self.ssh_user_for(&vm);
            self.wait_reachable(name, &ip, &user).await?;
            *self.endpoint.lock().unwrap() = Some((ip, user));
            Ok(vm)
        })
        .await
    }

    async fn adopt(&self, name: &str) -> Result<(Machine0Vm, pending::PendingCreate)> {
        let scope = self.pending_scope();
        let record = tokio::task::spawn_blocking({
            let name = name.to_string();
            move || pending::read_at(&crate::vps::registry::dir(), &scope, &name)
        })
        .await
        .context("machine0: pending create record worker failed")??
        .ok_or_else(|| anyhow!("machine0: listed VM has no validated pending create intent"))?;
        validate_adoption_record(&record)?;
        self.ensure_inventory_contains(name).await?;
        let vm = self
            .await_created_vm(name)
            .await
            .with_context(|| pending_outcome_unknown(name))?;
        Ok((vm, record))
    }

    async fn ensure_inventory_contains(&self, name: &str) -> Result<()> {
        let inventory = self.list().await?;
        anyhow::ensure!(
            inventory.iter().any(|listed| listed == name),
            "machine0: inventory has not accounted for VM {name}; keeping its create reservation"
        );
        Ok(())
    }

    async fn pending_names(&self) -> Result<Result<Vec<String>>> {
        let scope = self.pending_scope();
        tokio::task::spawn_blocking(move || pending::names_at(&crate::vps::registry::dir(), &scope))
            .await
            .context("machine0: pending create listing worker failed")
    }

    async fn pending_record(
        &self,
        name: &str,
        create_guard: &std::fs::File,
    ) -> Result<Option<pending::PendingCreate>> {
        let root = crate::vps::registry::dir();
        let scope = self.pending_scope();
        let name = name.to_string();
        let lock_guard = create_guard.try_clone()?;
        tokio::task::spawn_blocking(move || {
            let _lock_guard = lock_guard;
            pending::read_at(&root, &scope, &name)
        })
        .await
        .context("machine0: pending create record worker failed")?
    }

    fn warn_pending_names_unknown(name: &str) {
        tracing::warn!(
            target: "thegn::provider",
            sandbox = name,
            "machine0: pending create records unreadable; a pending reservation for this VM, if any, is kept"
        );
    }

    async fn remove_pending_record(
        &self,
        name: &str,
        generation: &str,
        create_guard: &std::fs::File,
    ) {
        let root = crate::vps::registry::dir();
        let name = name.to_string();
        let scope = self.pending_scope();
        let generation = generation.to_string();
        let lock_guard = match create_guard.try_clone() {
            Ok(lock_guard) => lock_guard,
            Err(error) => {
                tracing::warn!(%error, "machine0: failed to duplicate create lock for intent retirement");
                return;
            }
        };
        match tokio::task::spawn_blocking(move || {
            let _lock_guard = lock_guard;
            pending::remove_generation_at(&root, &scope, &name, &generation)
        })
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                // best-effort: readiness succeeded, so a stale record only over-counts until destroy.
                tracing::warn!(%error, "machine0: failed to remove ready pending create record");
            }
            Err(error) => {
                tracing::warn!(%error, "machine0: pending create removal worker failed");
            }
        }
    }

    async fn finish_ready(&self, name: &str, vm: Machine0Vm) -> Result<SandboxHandle> {
        self.ensure_provisioned(name).await?;
        let host = vm.address.unwrap_or_default();
        self.record_ssh_custody(name).await?;
        Ok(SandboxHandle {
            id: name.to_string(),
            exec: ExecKind::Ssh(SshTarget::plain(host, 22, false)),
        })
    }

    async fn record_ssh_custody(&self, name: &str) -> Result<()> {
        let account = thegn_core::managed_ssh::account_label(&self.spec.key_path);
        let key_path = self.spec.key_path.clone();
        let public_key = self.spec.pubkey.clone();
        let name = name.to_string();
        tokio::task::spawn_blocking(move || {
            thegn_core::managed_ssh::record_authorized(
                "machine0",
                &account,
                &name,
                &key_path,
                &public_key,
            )
        })
        .await
        .context("machine0: managed SSH custody worker failed")?
        .context("machine0: record managed SSH key custody")
    }

    async fn has_ssh_custody(&self, name: &str) -> Result<bool> {
        let account = thegn_core::managed_ssh::account_label(&self.spec.key_path);
        let name = name.to_string();
        tokio::task::spawn_blocking(move || {
            thegn_core::managed_ssh::read("machine0", &account, &name).map(|row| row.is_some())
        })
        .await
        .context("machine0: managed SSH custody worker failed")?
        .context("machine0: read managed SSH custody")
    }

    pub(crate) async fn adopt_listed_pending(&self, name: &str) -> Result<()> {
        let names = self.pending_names().await?;
        match listed_pending_action(&names, name) {
            ListedPending::Settled if self.has_ssh_custody(name).await? => return Ok(()),
            ListedPending::Settled => return Err(unowned_vm_error(name, "adopt")),
            ListedPending::Unknown => {
                Self::warn_pending_names_unknown(name);
                anyhow::ensure!(
                    self.has_ssh_custody(name).await?,
                    unowned_vm_error(name, "adopt")
                );
                return Ok(());
            }
            ListedPending::Adopt => {}
        }

        let guard = create_lock().await?;
        let names = self.pending_names().await?;
        let action = listed_pending_action(&names, name);
        if action != ListedPending::Adopt {
            drop(guard);
            if action == ListedPending::Unknown {
                Self::warn_pending_names_unknown(name);
            }
            anyhow::ensure!(
                self.has_ssh_custody(name).await?,
                unowned_vm_error(name, "adopt")
            );
            return Ok(());
        }

        let (vm, record) = self.adopt(name).await?;
        self.finish_ready(name, vm).await?;
        if self.list().await?.iter().any(|listed| listed == name) {
            self.remove_pending_record(name, &record.generation, &guard)
                .await;
        }
        drop(guard);
        Ok(())
    }

    /// Explicitly reconcile a legacy unscoped intent after a complete provider
    /// inventory confirms that its name is absent. Ordinary create and destroy
    /// paths never remove a legacy file because it has no account or generation.
    pub async fn reconcile_legacy_pending(&self, name: &str) -> Result<()> {
        let guard = create_lock().await?;
        let inventory = self.list().await?;
        anyhow::ensure!(
            !inventory.iter().any(|listed| listed == name),
            "machine0: cannot reconcile legacy intent for visible VM {name}"
        );
        let registry = crate::vps::registry::dir();
        let name = name.to_string();
        let lock_guard = guard.try_clone()?;
        tokio::task::spawn_blocking(move || {
            let _lock_guard = lock_guard;
            pending::reconcile_legacy_at(&registry, &name)
        })
        .await
        .context("machine0: legacy pending reconciliation worker failed")??;
        drop(guard);
        Ok(())
    }

    /// The ssh user for a VM: the configured `ssh_user`, else the VM's own
    /// `defaultSSHUsername` (e.g. `ubuntu` for ubuntu images, `root` for NixOS),
    /// else `root`.
    fn ssh_user_for(&self, vm: &Machine0Vm) -> String {
        let u = self.spec.ssh_user.trim();
        if !u.is_empty() {
            return u.to_string();
        }
        vm.user
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .unwrap_or(DEFAULT_USER)
            .to_string()
    }

    /// Poll `vm_get_by_name` until the VM is RUNNING with an address, **starting
    /// it** when it is in a startable state (STOPPED/SUSPENDED/ERRORED) and simply
    /// waiting through transitional states (CREATING/SUSPENDING/STOPPING/…).
    /// machine0 says provisioning takes 1–3 min; bounded. Unifies the
    /// create-wait and the resume-on-claim wait.
    async fn ensure_running_vm(&self, name: &str) -> Result<Machine0Vm> {
        let budget = crate::op_budget::OpBudget::start(VM_READY_BUDGET);
        let mut last = "in-flight call exceeded the budget".to_owned();
        loop {
            // A transient control-plane blip (or brief post-create not-found from
            // eventual consistency) must not abort a multi-minute wait — poll
            // through it until the budget, surfacing the last state on timeout.
            // A cancelled MCP call drops its control-gate permit.
            let vm_result = match budget.within(self.vm_by_name(name)).await {
                Some(result) => result,
                None => {
                    return Err(anyhow!(
                        "machine0: vm {name} not RUNNING after {}s (last {last})",
                        VM_READY_BUDGET.as_secs(),
                    ));
                }
            };
            match vm_result {
                Ok(Some(vm)) => {
                    if status_running(&vm.status) && vm.address.is_some() {
                        return Ok(vm);
                    }
                    last = vm.status.clone();
                    // (Re-)issue vm_start whenever the VM is settled-startable:
                    // there is no `started` latch, so a VM that settled back to a
                    // startable state (an earlier start that did not take) is
                    // retried instead of idling out the budget. Fold a start
                    // error into `last` and keep polling — a single 409/5xx (e.g.
                    // mid-SUSPENDING) must not abort the wait; the next poll
                    // retries. Transitional states aren't startable, so this does
                    // not spam vm_start while the VM is booting.
                    if should_attempt_start(vm.id.is_empty(), &vm.status) {
                        match budget
                            .within(self.call(tools::VM_START, json!({ "id": vm.id })))
                            .await
                        {
                            Some(Ok(_)) => {}
                            Some(Err(e)) => last = format!("start-transient: {e}"),
                            None => {
                                return Err(anyhow!(
                                    "machine0: vm {name} not RUNNING after {}s (last {last})",
                                    VM_READY_BUDGET.as_secs(),
                                ));
                            }
                        }
                    }
                }
                Ok(None) => last = "not-found".into(),
                Err(e) => last = format!("transient: {e}"),
            }
            if budget.expired() {
                return Err(anyhow!(
                    "machine0: vm {name} not RUNNING after {}s (last {last})",
                    VM_READY_BUDGET.as_secs(),
                ));
            }
            budget.pause(VM_READY_POLL).await;
        }
    }

    /// Poll `vm_get_by_name` until `pred(status)` holds (e.g. STOPPED before an
    /// image). Bounded; `label` names the target state for the timeout error.
    async fn wait_status(&self, name: &str, pred: fn(&str) -> bool, label: &str) -> Result<()> {
        const BUDGET: std::time::Duration = std::time::Duration::from_secs(180);
        let budget = crate::op_budget::OpBudget::start(BUDGET);
        match Self::poll_vm_status(&budget, VM_READY_POLL, || self.vm_by_name(name), pred).await {
            Ok(()) => Ok(()),
            Err(last) => Err(anyhow!(
                "machine0: vm {name} not {label} after {}s (last {last})",
                BUDGET.as_secs(),
            )),
        }
    }

    /// Wait until a freshly-created/resumed VM actually accepts an ssh **exec** as
    /// `user` — not merely a TCP :22 connect. A NixOS (cloud-init) image opens the
    /// listening socket before it has injected the authorized key, so a TCP-only
    /// gate races key provisioning and the first `run_exec` fails with ssh's 255.
    /// Two bounded phases: TCP reachability, then an auth+shell probe (`true`).
    async fn wait_reachable(&self, name: &str, ip: &str, user: &str) -> Result<()> {
        if let Some(check) = &self.readiness_check {
            return check(name.to_string(), ip.to_string(), user.to_string()).await;
        }
        self.wait_ssh_ready(name, ip, user).await
    }

    async fn wait_ssh_ready(&self, name: &str, ip: &str, user: &str) -> Result<()> {
        const TCP_BUDGET: std::time::Duration = std::time::Duration::from_secs(120);
        let start = std::time::Instant::now();
        loop {
            match tokio::time::timeout(
                std::time::Duration::from_secs(3),
                tokio::net::TcpStream::connect((ip, 22u16)),
            )
            .await
            {
                Ok(Ok(_)) => break,
                _ if start.elapsed() >= TCP_BUDGET => {
                    return Err(anyhow!(
                        "machine0: {name} ({ip}) sshd not reachable after {}s",
                        TCP_BUDGET.as_secs()
                    ));
                }
                _ => tokio::time::sleep(std::time::Duration::from_secs(2)).await,
            }
        }
        // sshd is listening — now wait for key-auth + a working shell.
        const AUTH_BUDGET: std::time::Duration = std::time::Duration::from_secs(120);
        let shim = SshShim {
            name: name.to_string(),
            ip: ip.to_string(),
            user: user.to_string(),
            key_path: self.spec.key_path.clone(),
            scope: None,
        };
        let budget = crate::op_budget::OpBudget::start(AUTH_BUDGET);
        loop {
            match budget
                .within(shim.run_exec(&["/bin/sh".into(), "-lc".into(), "true".into()], None, &[]))
                .await
            {
                Some(Ok((0, _))) => return Ok(()),
                Some(Ok(_)) | Some(Err(_)) => {}
                // SshShim kills the ssh child on drop, so cancelling this exec
                // bounds the auth probe without leaving a process behind.
                None => {
                    return Err(anyhow!(
                        "machine0: {name} ({ip}) ssh auth as {user} not ready after {}s",
                        AUTH_BUDGET.as_secs()
                    ));
                }
            }
            if budget.expired() {
                return Err(anyhow!(
                    "machine0: {name} ({ip}) ssh auth as {user} not ready after {}s",
                    AUTH_BUDGET.as_secs()
                ));
            }
            budget.pause(std::time::Duration::from_secs(3)).await;
        }
    }

    async fn poll_vm_status<F, Fut>(
        budget: &crate::op_budget::OpBudget,
        poll: std::time::Duration,
        mut probe: F,
        pred: fn(&str) -> bool,
    ) -> std::result::Result<(), String>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<Option<Machine0Vm>>>,
    {
        let mut last = "in-flight call exceeded the budget".to_owned();
        loop {
            match budget.within(probe()).await {
                Some(Ok(Some(vm))) if pred(&vm.status) => return Ok(()),
                Some(Ok(Some(vm))) => last = vm.status,
                Some(Ok(None)) => last = "not-found".into(),
                Some(Err(error)) => last = format!("transient: {error}"),
                None => return Err(last),
            }
            if budget.expired() {
                return Err(last);
            }
            budget.pause(poll).await;
        }
    }

    // --- data plane (ssh) ---------------------------------------------------

    /// Resolve a live, awake VM's `(address, ssh user)` — starting it first if it
    /// was suspended/stopped (the warm-pool resume-on-claim path). Cached after
    /// first hit.
    async fn awake_endpoint(&self, name: &str) -> Result<(String, String)> {
        if let Some(ep) = self.endpoint.lock().unwrap().clone() {
            return Ok(ep);
        }
        let vm = self.ensure_running_vm(name).await?;
        let ip = vm
            .address
            .clone()
            .ok_or_else(|| anyhow!("machine0: vm {name} has no address"))?;
        let user = self.ssh_user_for(&vm);
        // RUNNING != auth-ready: a NixOS/cloud-init image opens the sshd socket
        // before it has injected the authorized key, so gate on a real ssh exec
        // (not merely a TCP :22 connect) before handing the endpoint to the pane
        // bridge or a control-plane exec — otherwise the first attach races key
        // provisioning and fails with ssh's 255, flapping the pane back to the
        // loading splash. This is the single wake choke point (resolve_endpoint
        // for the interactive pane, shim() for control execs); it only fires on
        // the first fresh resolve, since a cached endpoint short-circuits above.
        // Off-loop; bounded (see wait_reachable). Mirrors resume()/spawn().
        self.wait_reachable(name, &ip, &user).await?;
        let ep = (ip, user);
        *self.endpoint.lock().unwrap() = Some(ep.clone());
        Ok(ep)
    }

    async fn shim(&self, name: &str) -> Result<SshShim> {
        let (ip, user) = self.awake_endpoint(name).await?;
        Ok(SshShim {
            name: name.to_string(),
            ip,
            user,
            key_path: self.spec.key_path.clone(),
            scope: None,
        })
    }

    /// Resolve the VM's `(address, ssh user)` for an **interactive** attach,
    /// starting a suspended/stopped VM first (resume-on-open). The public entry
    /// the `machine0-ssh` pane bridge uses.
    pub async fn resolve_endpoint(&self, name: &str) -> Result<(String, String)> {
        self.awake_endpoint(name).await
    }

    /// Resolve the VM's `(address, ssh user)` **without waking it** — the
    /// control-plane read path (chrome git/fs polls). `Err` when the VM is not
    /// RUNNING/reachable (suspended, stopped, transitional, or gone), so callers
    /// serve cached state instead of resuming a parked VM.
    pub async fn peek_endpoint(&self, name: &str) -> Result<(String, String)> {
        let vm = self
            .vm_by_name(name)
            .await?
            .ok_or_else(|| anyhow!("machine0: vm {name} not found"))?;
        if !status_running(&vm.status) {
            return Err(anyhow!(
                "machine0: vm {name} is not running (status {})",
                vm.status
            ));
        }
        let ip = vm
            .address
            .clone()
            .ok_or_else(|| anyhow!("machine0: vm {name} has no address"))?;
        Ok((ip, self.ssh_user_for(&vm)))
    }

    /// Idempotent NixOS provisioning: (re-)apply unless the host attestation
    /// matches this VM generation and flake identity. This is the re-checkable
    /// entry point (create AND the resume/claim path both call it): if a prior
    /// `nixos-rebuild` failed — transient network blip, flake-fetch error, or the
    /// 1800s timeout — `create()` returned Err but the VM already exists and
    /// billed, and nothing ever re-provisioned it (the ensure-exists retry path
    /// finds the VM name in `vm_list` and never re-runs create). The attestation closes
    /// that hole: an unattested VM is re-provisioned on the next wake.
    async fn ensure_provisioned(&self, name: &str) -> Result<()> {
        let Some(plan) = self.plan_flake().await? else {
            return Ok(());
        };
        let vm = self
            .vm_by_name(name)
            .await?
            .filter(|vm| !vm.id.is_empty())
            .ok_or_else(|| anyhow!("machine0: vm {name} vanished before provisioning"))?;
        let endpoint = self.spec.endpoint.trim();
        let endpoint = if endpoint.is_empty() {
            mcp::DEFAULT_ENDPOINT
        } else {
            endpoint
        };
        let provider_authority = crate::provider::authority_key(endpoint)
            .context("machine0: canonicalize provisioning provider authority")?;
        let controller_id = tokio::task::spawn_blocking(crate::vps::controller::controller_id)
            .await
            .context("machine0: controller identity worker failed")?
            .context("machine0: load controller identity for provisioning attestation")?;
        let vm_name = name.to_string();
        let record =
            tokio::task::spawn_blocking(move || attest::load_in(&attest::state_root(), &vm_name))
                .await
                .context("machine0: attestation read worker failed")?;
        if attest::attested(
            record.as_ref(),
            &vm.id,
            &controller_id,
            &provider_authority,
            &plan.identity,
        ) {
            return Ok(());
        }
        self.provision_nixos_with(name, &plan).await?;
        let attestation = attest::Attestation {
            version: 2,
            vm_name: name.to_string(),
            vm_id: vm.id,
            controller_id,
            provider_authority,
            flake_identity: plan.identity,
            attested_at: match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
                Ok(duration) => duration.as_secs() as i64,
                Err(_) => 0,
            },
        };
        match tokio::task::spawn_blocking(move || {
            attest::store_in(&attest::state_root(), &attestation)
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, "machine0: provision succeeded but attestation could not be stored; next wake will re-provision")
            }
            Err(error) => {
                tracing::warn!(%error, "machine0: provision succeeded but attestation worker failed; next wake will re-provision")
            }
        }
        Ok(())
    }

    async fn plan_flake(&self) -> Result<Option<FlakePlan>> {
        let flake = self.spec.provision_flake.trim();
        if flake.is_empty() {
            return Ok(None);
        }
        if attribute_is_empty(flake) {
            return Err(anyhow!(
                "machine0: provision_flake has an empty output attribute"
            ));
        }
        let (loc, attr) = match flake.split_once('#') {
            Some((loc, attr)) => (loc, Some(attr.to_string())),
            None => (flake, None),
        };
        let local_ref = loc.to_string();
        let limits = FLAKE_UPLOAD_LIMITS;
        let tree = if Path::new(&local_ref).is_absolute() {
            tokio::task::spawn_blocking(move || {
                let root = local_flake_root(&local_ref)?
                    .ok_or_else(|| anyhow!("machine0: local provision flake does not exist"))?;
                collect_flake_tree(&root, &limits).map(Some)
            })
            .await
            .context("machine0: flake collection worker failed")??
        } else {
            validate_immutable_remote_flake_ref(flake)?;
            None
        };
        let (identity, remote_ref, gen_dir) = if let Some(tree) = &tree {
            let digest = match attr.as_deref() {
                Some(attribute) => flake_generation_digest(&tree.files, Some(attribute)),
                None => tree.digest.clone(),
            };
            let gen_dir = format!("/root/thegn-provision/{}", &digest[..32]);
            let remote_ref = match attr.as_deref() {
                Some(attribute) => format!("{gen_dir}#{attribute}"),
                None => gen_dir.clone(),
            };
            (
                flake_identity_for(Some(&digest), flake),
                remote_ref,
                Some(gen_dir),
            )
        } else {
            (flake_identity_for(None, flake), flake.to_string(), None)
        };
        Ok(Some(FlakePlan {
            identity,
            remote_ref,
            gen_dir,
            tree,
        }))
    }

    /// NixOS flake apply over ssh (there is no `provision` MCP tool). A local
    /// flake is resolved to its canonical root and uploaded into a digest-named
    /// generation directory; immutable remote refs are applied directly.
    /// Bounded — a rebuild takes minutes.
    async fn provision_nixos_with(&self, name: &str, plan: &FlakePlan) -> Result<()> {
        if let Some(tree) = &plan.tree {
            let gen_dir = plan
                .gen_dir
                .as_deref()
                .ok_or_else(|| anyhow!("machine0: local flake plan has no generation directory"))?;
            for rel in &tree.skipped {
                tracing::warn!(path = %rel, "machine0: skipped non-regular flake upload entry");
            }
            for (rel, bytes) in &tree.files {
                let remote_path = crate::provider::join_remote(gen_dir, rel);
                self.write(name, &remote_path, bytes).await?;
            }
        }
        let script = rebuild_script(&plan.remote_ref);
        let argv = vec!["/bin/sh".to_string(), "-lc".to_string(), script];
        let shim = self.shim(name).await?;
        const BUDGET: std::time::Duration = std::time::Duration::from_secs(1800);
        match tokio::time::timeout(
            BUDGET,
            shim.run_exec_capped(&argv, None, &[], REBUILD_OUTPUT_CAP),
        )
        .await
        {
            Ok(Ok(exec)) => rebuild_outcome(&plan.remote_ref, &exec),
            Ok(Err(error)) => {
                Err(error).context("machine0: nixos-rebuild over ssh failed; remote state unknown")
            }
            Err(_) => {
                let stop_argv = vec!["/bin/sh".into(), "-lc".into(), stop_script()];
                match tokio::time::timeout(
                    REBUILD_STOP_BUDGET,
                    shim.run_exec(&stop_argv, None, &[]),
                )
                .await
                {
                    Ok(Ok((0, _))) => Err(anyhow!(
                        "machine0: nixos-rebuild timed out after {}s; the remote provisioning unit was stopped",
                        BUDGET.as_secs()
                    )),
                    Ok(Ok((code, output))) => Err(anyhow!(
                        "machine0: nixos-rebuild timed out after {}s; remote state unknown: the provisioning unit could not be confirmed stopped (stop exited {code}: {output})",
                        BUDGET.as_secs()
                    )),
                    Ok(Err(error)) => Err(anyhow!(
                        "machine0: nixos-rebuild timed out after {}s; remote state unknown: the provisioning unit could not be confirmed stopped (stop command failed: {error:#})",
                        BUDGET.as_secs()
                    )),
                    Err(_) => Err(anyhow!(
                        "machine0: nixos-rebuild timed out after {}s; remote state unknown: the provisioning unit could not be confirmed stopped (stop timed out)",
                        BUDGET.as_secs()
                    )),
                }
            }
        }
    }

    /// One-shot exec `(exit_code, combined output)` over ssh — the pipeline's
    /// control-plane primitive (mirrors [`crate::vps::VpsProvider::run_exec`]).
    pub async fn run_exec(
        &self,
        id: &str,
        argv: &[String],
        cwd: Option<&str>,
        env: &[(String, String)],
    ) -> Result<(i32, String)> {
        self.shim(id).await?.run_exec(argv, cwd, env).await
    }

    /// Suspend the VM (scale-to-zero park). Concrete — called by the warm-pool
    /// park path, not enum-dispatched.
    pub async fn suspend(&self, name: &str) -> Result<()> {
        let vm = self.vm_by_name(name).await?;
        // A suspended/absent VM must not leave a stale cached endpoint behind
        // for resolve_endpoint to hand to a new pane. Invalidate after the
        // lookup so a resolve that ran concurrently during it cannot leave its
        // freshly cached endpoint behind.
        *self.endpoint.lock().unwrap() = None;
        let Some(vm) = vm else {
            return Ok(());
        };
        if vm.id.is_empty() || !status_running(&vm.status) {
            return Ok(()); // already parked / transitioning
        }
        self.call(tools::VM_SUSPEND, json!({ "id": vm.id }))
            .await
            .map(|_| ())
    }

    /// Resume a suspended VM and wait until it is reachable again (claim path).
    /// Re-applies the provisioning flake if the VM lacks a matching host
    /// attestation (a create-time provision that failed after the VM was already
    /// billing), so a stock image whose declared environment never applied is
    /// healed on the next claim rather than persisting forever.
    pub async fn resume(&self, name: &str) -> Result<()> {
        anyhow::ensure!(
            self.has_ssh_custody(name).await?,
            unowned_vm_error(name, "resume and provision")
        );
        *self.endpoint.lock().unwrap() = None;
        // awake_endpoint now gates on wait_reachable itself (a fresh resolve after
        // clearing the cache), so this no longer needs an explicit second probe.
        self.awake_endpoint(name).await?;
        self.ensure_provisioned(name).await
    }

    async fn retire_local_state(&self, name: &str, create_guard: &std::fs::File) -> Result<()> {
        let name = name.to_string();
        let lock_guard = create_guard.try_clone()?;
        match tokio::task::spawn_blocking(move || {
            let _lock_guard = lock_guard;
            retire_local_state_in(&attest::state_root(), &crate::vps::registry::dir(), &name)
        })
        .await
        {
            Ok(result) => result,
            Err(error) => Err(error.into()),
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    thegn_core::util::hex_lower(Sha256::digest(bytes))
}

fn retire_local_state_in(thegn_root: &Path, registry: &Path, name: &str) -> Result<()> {
    let attestation_result = attest::remove_in(thegn_root, name)
        .context("machine0: failed to remove the local provisioning attestation");
    let pin_result = crate::vps::registry::remove_known_hosts_pin_at(registry, name)
        .context("machine0: failed to remove the local known_hosts pin");
    match attestation_result {
        Err(error) => Err(error),
        Ok(()) => match pin_result {
            Err(error) => Err(error),
            Ok(()) => Ok(()),
        },
    }
}

async fn after_vm_create<T>(
    registry: PathBuf,
    name: String,
    ready: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::task::spawn_blocking(move || {
        crate::vps::registry::remove_known_hosts_pin_at(&registry, &name)
    })
    .await
    .context("machine0: stale known_hosts pin removal worker failed")?
    .context("machine0: cannot clear the stale known_hosts pin for a new VM")?;
    ready.await
}

#[derive(Debug)]
struct PendingOutcomeUnknown(String);

impl std::fmt::Display for PendingOutcomeUnknown {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for PendingOutcomeUnknown {}

fn pending_outcome_unknown(name: &str) -> PendingOutcomeUnknown {
    PendingOutcomeUnknown(format!(
        "machine0: the create outcome for {name} is still unknown (pending reservation); retry later, or destroy {name} to retire the reservation"
    ))
}

fn retire_pending_after_create_error_at(
    registry: &Path,
    scope: &str,
    name: &str,
    generation: &str,
    definite_refusal: bool,
) -> Result<()> {
    if definite_refusal {
        pending::remove_generation_at(registry, scope, name, generation).map(|_| ())
    } else {
        Ok(())
    }
}

/// What warm-on-open does with a machine0 VM that is already listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListedPending {
    /// No pending create from this machine: the VM simply exists.
    Settled,
    /// This machine's create for it never finished: adopt it.
    Adopt,
    /// The pending store cannot be read: keep any record, adopt nothing.
    Unknown,
}

fn listed_pending_action(pending_names: &Result<Vec<String>>, name: &str) -> ListedPending {
    match pending_names {
        Ok(names) if names.iter().any(|pending_name| pending_name == name) => ListedPending::Adopt,
        Ok(_) => ListedPending::Settled,
        Err(_) => ListedPending::Unknown,
    }
}

fn unowned_vm_error(name: &str, action: &str) -> anyhow::Error {
    anyhow!(
        "machine0: vm {name} has no create record or managed SSH custody on this host; refusing to {action} a VM thegn did not create"
    )
}

fn validate_adoption_record(record: &pending::PendingCreate) -> Result<()> {
    anyhow::ensure!(
        record.accepted,
        "machine0: pending create has no correlated provider acceptance; refusing adoption"
    );
    Ok(())
}

/// Refuse creation when live or pending capacity is unknown or already at the cap.
/// Provider error text is intentionally excluded because it may contain a
/// credential or endpoint.
fn admit_create(
    listed: Result<Vec<String>>,
    pending_names: Result<Vec<String>>,
    name: &str,
    max: usize,
) -> Result<pending::Admission> {
    let listed = match listed {
        Ok(listed) => listed,
        Err(error) if crate::provider::is_provider_auth_expired(&error) => {
            return Err(error.context(
                "machine0: cannot count existing VMs before create; refusing to create past max_instances",
            ));
        }
        Err(_) => {
            return Err(anyhow!(
                "machine0: cannot count existing VMs before create (provider/API list error); refusing to create past max_instances"
            ));
        }
    };
    let pending_names = pending_names.map_err(|_| {
        anyhow!("machine0: cannot read pending create reservations; refusing to create past max_instances")
    })?;
    if listed.iter().any(|listed_name| listed_name == name) {
        if pending_names
            .iter()
            .any(|pending_name| pending_name == name)
        {
            return Ok(pending::Admission::Adopt);
        }
        return Err(anyhow!(
            "machine0: a VM named {name} already exists but this machine has no pending create for it; refusing to create a duplicate (destroy it or pick another sandbox name)"
        ));
    }
    if pending_names
        .iter()
        .any(|pending_name| pending_name == name)
    {
        return Ok(pending::Admission::Unresolved);
    }
    let pending_unlisted = pending_names
        .iter()
        .filter(|pending_name| {
            !listed
                .iter()
                .any(|listed_name| listed_name == *pending_name)
        })
        .collect::<Vec<_>>();
    let occupied: usize = listed.len() + pending_unlisted.len();
    if occupied >= max {
        if pending_unlisted.is_empty() {
            return Err(anyhow!(
                "machine0: {} VMs already exist (max_instances = {max}); destroy one or raise \
                 `[env.<name>.provider] max_instances`",
                listed.len()
            ));
        }
        let pending_display = pending_unlisted
            .iter()
            .map(|pending_name| pending_name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(anyhow!(
            "machine0: {} VMs exist and {} creates are pending ({pending_display}) (max_instances = {max}); destroy one or raise `[env.<name>.provider] max_instances`",
            listed.len(),
            pending_unlisted.len()
        ));
    }
    Ok(pending::Admission::Create)
}

impl RemoteProvider for Machine0Provider {
    fn create<'a>(&'a self) -> BoxFuture<'a, Result<SandboxHandle>> {
        Box::pin(async move {
            let name = self.spec.name.trim().to_string();
            if name.is_empty() {
                return Err(anyhow!("machine0: the sandbox name is empty"));
            }
            let create_guard = create_lock().await?;
            let pending_names = self.pending_names().await?;
            let admission = admit_create(
                self.list().await,
                pending_names,
                &name,
                self.spec.max_instances(),
            )?;
            let (vm, record) = match admission {
                pending::Admission::Create => {
                    self.spawn(&name, &self.spec.image, &create_guard).await
                }
                pending::Admission::Adopt => self.adopt(&name).await,
                pending::Admission::Unresolved => match self.vm_by_name(&name).await {
                    Ok(Some(_)) => self.adopt(&name).await,
                    Ok(None) => Err(pending_outcome_unknown(&name).into()),
                    Err(error) if crate::provider::is_provider_auth_expired(&error) => Err(error
                        .context(format!(
                            "machine0: cannot resolve pending create for {name}"
                        ))),
                    Err(_) => Err(pending_outcome_unknown(&name).into()),
                },
            }?;
            // NixOS flake apply (no-op unless `provision_flake` is set). Attestation-gated
            // so a failed apply here is re-attempted on the next wake rather than
            // leaving a permanently half-provisioned VM.
            let handle = self.finish_ready(&name, vm).await?;
            // Point lookup/readiness can lead the complete admission inventory.
            // Keep the reservation until a fresh list accounts for the VM.
            if self.list().await?.iter().any(|listed| listed == &name) {
                self.remove_pending_record(&name, &record.generation, &create_guard)
                    .await;
            }
            drop(create_guard);
            Ok(handle)
        })
    }

    fn destroy<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let create_guard = create_lock().await?;
            let custody_account = thegn_core::managed_ssh::account_label(&self.spec.key_path);
            let custody = thegn_core::managed_ssh::read("machine0", &custody_account, id)
                .context("machine0: validate managed SSH custody before destroy")?;
            let Some(vm) = self.vm_by_name_for_destroy(id).await? else {
                let inventory = self.list().await?;
                anyhow::ensure!(
                    !inventory.iter().any(|name| name == id),
                    "machine0: vm {id} is visible in inventory; refusing to retire local state"
                );
                let record = self.pending_record(id, &create_guard).await?;
                anyhow::ensure!(
                    record.is_none(),
                    "machine0: vm {id} is absent from inventory but its create outcome remains unresolved; keeping its reservation"
                );
                *self.endpoint.lock().unwrap() = None;
                self.retire_local_state(id, &create_guard).await?;
                thegn_core::managed_ssh::record_revoked("machine0", &custody_account, id)
                    .context("machine0: retire managed SSH custody")?;
                return Ok(()); // already gone
            };
            if custody.is_none() && self.pending_record(id, &create_guard).await?.is_none() {
                return Err(unowned_vm_error(id, "destroy"));
            }
            *self.endpoint.lock().unwrap() = None;
            match self
                .call_priority(tools::VM_DESTROY, json!({ "id": vm.id }))
                .await
            {
                Ok(_) => {
                    let inventory = self.list().await?;
                    anyhow::ensure!(
                        !inventory.iter().any(|name| name == id),
                        "machine0: destroy returned but vm {id} remains in inventory; keeping its reservation"
                    );
                    if let Some(record) = self.pending_record(id, &create_guard).await? {
                        let registry = crate::vps::registry::dir();
                        let scope = self.pending_scope();
                        let name = id.to_string();
                        let generation = record.generation;
                        let lock_guard = create_guard.try_clone()?;
                        tokio::task::spawn_blocking(move || {
                            let _lock_guard = lock_guard;
                            pending::remove_generation_at(&registry, &scope, &name, &generation)
                        })
                        .await
                        .context("machine0: destroy reservation retirement worker failed")??;
                    }
                    self.retire_local_state(id, &create_guard).await?;
                    thegn_core::managed_ssh::record_revoked("machine0", &custody_account, id)
                        .context("machine0: retire managed SSH custody")
                }
                Err(e) if is_not_found(&e.to_string()) => {
                    let inventory = self.list().await?;
                    anyhow::ensure!(
                        !inventory.iter().any(|name| name == id),
                        "machine0: destroy reported not-found but vm {id} remains in inventory; keeping its reservation"
                    );
                    anyhow::ensure!(
                        self.pending_record(id, &create_guard).await?.is_none(),
                        "machine0: destroy reported not-found while a create intent remains unresolved; keeping its reservation"
                    );
                    self.retire_local_state(id, &create_guard).await?;
                    thegn_core::managed_ssh::record_revoked("machine0", &custody_account, id)
                        .context("machine0: retire managed SSH custody")
                }
                Err(e) => Err(e),
            }
        })
    }

    fn list<'a>(&'a self) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move {
            let v = self.call(tools::VM_LIST, json!({})).await?;
            parse_vm_list(&v)
        })
    }
}

impl Machine0Provider {
    /// The typed `thegn fleet` inventory: one unpaged `vm_list` call, parsed
    /// by [`parse_vm_infos`] (complete or an error, like [`RemoteProvider::list`]).
    pub async fn sandbox_inventory(&self) -> Result<crate::provider::InventoryReport> {
        let v = self.call(tools::VM_LIST, json!({})).await?;
        Ok(crate::provider::InventoryReport::Complete(parse_vm_infos(
            &v,
        )?))
    }
}

impl ProviderFiles for Machine0Provider {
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

impl ProviderCheckpoints for Machine0Provider {
    fn checkpoint<'a>(
        &'a self,
        id: &'a str,
        label: Option<&'a str>,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            let vm = self
                .vm_by_name(id)
                .await?
                .ok_or_else(|| anyhow!("machine0: vm {id} not found"))?;
            // machine0 images a **stopped** machine: drive it to STOPPED, then
            // `image_create` by instance name. The VM is left stopped — the next exec
            // resumes it via `ensure_running_vm` (STOPPED is startable).
            let image_name = label
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("{id}-{}", thegn_core::util::now()));
            // machine0 can only image a fully-STOPPED disk. Drive the VM to STOPPED
            // from whatever state it's in — not just RUNNING. A SUSPENDED spare (the
            // normal warm-pool parked state) or a mid-transition VM would otherwise
            // be imaged in an inconsistent state (or the image_create is rejected).
            // Without an id the stop cannot be issued, and imaging a live disk gives
            // an inconsistent image (THE-3328): refuse rather than skip the stop.
            if !status_stopped(&vm.status) {
                if vm.id.is_empty() {
                    return Err(anyhow!(
                        "machine0: vm {id} is {} but has no id — cannot stop it to image, \
                         refusing the checkpoint",
                        vm.status
                    ));
                }
                *self.endpoint.lock().unwrap() = None;
                self.stop_to_imageable(id, &vm).await?;
            }
            let created = self
                .call(
                    tools::IMAGE_CREATE,
                    json!({ "instanceName": id, "imageName": image_name }),
                )
                .await?;
            Ok(parse_created_id(&created).unwrap_or(image_name))
        })
    }

    fn list_checkpoints<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Result<Vec<CheckpointInfo>>> {
        Box::pin(async move {
            let v = self.call(tools::IMAGE_LIST, json!({})).await?;
            parse_image_list(&v)
        })
    }

    fn restore<'a>(&'a self, id: &'a str, checkpoint: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            // machine0 images have no in-place restore: destroy + recreate from the
            // saved image (recreate semantics — the VM's underlying id changes; the
            // sandbox name/id is stable). Validate the checkpoint image EXISTS before
            // the destructive destroy: machine0's create silently accepts an unknown
            // imageName (and even if it errored, the live VM would already be gone),
            // so a typo'd/GC'd checkpoint would otherwise turn a restore into an
            // irrecoverable destroy of the VM and all state since the last image.
            if !restore_checkpoint_present(&self.list_checkpoints(id).await?, checkpoint) {
                return Err(anyhow!(
                    "machine0: checkpoint {checkpoint:?} not found — refusing to destroy vm {id} for a \
                     restore that cannot succeed (run `thegn env checkpoints` to list valid images)"
                ));
            }
            self.destroy(id).await?;
            let restore_guard = create_lock().await?;
            let admission = admit_create(
                self.list().await,
                self.pending_names().await?,
                id,
                self.spec.max_instances(),
            )?;
            anyhow::ensure!(
                admission == pending::Admission::Create,
                "machine0: restore cannot replace {id} while another create intent is unresolved"
            );
            *self.endpoint.lock().unwrap() = None;
            let (vm, record) = self.spawn(id, checkpoint, &restore_guard).await?;
            self.finish_ready(id, vm).await?;
            if self.list().await?.iter().any(|listed| listed == id) {
                self.remove_pending_record(id, &record.generation, &restore_guard)
                    .await;
            }
            drop(restore_guard);
            Ok(())
        })
    }
}

impl Machine0Provider {
    /// Drive a non-STOPPED VM to STOPPED so it can be imaged. A RUNNING VM stops
    /// directly; a SUSPENDED or mid-transition VM is first brought back to a
    /// settled RUNNING state (`ensure_running_vm` starts it and waits) before the
    /// stop, since machine0 only transitions cleanly to STOPPED from RUNNING. In
    /// all cases we wait for STOPPED before returning.
    async fn stop_to_imageable(&self, id: &str, vm: &Machine0Vm) -> Result<()> {
        // Resolve the VM id to stop: for a RUNNING VM use the one we already have;
        // otherwise settle it to RUNNING first and use that (its id is stable).
        let vm_id = if status_running(&vm.status) {
            vm.id.clone()
        } else {
            let running = self.ensure_running_vm(id).await?;
            running.id
        };
        if vm_id.is_empty() {
            return Err(anyhow!(
                "machine0: vm {id} has no id after starting — cannot stop it to image"
            ));
        }
        self.call(tools::VM_STOP, json!({ "id": vm_id })).await?;
        self.wait_status(id, status_stopped, "STOPPED").await
    }
}

// --- pure request/response shaping (unit-tested) ---------------------------

/// The `vm_create` arguments: name always; image/size/region/sshKeyId only when
/// set (empty ⇒ machine0's default). Pure.
pub fn vm_create_args(
    name: &str,
    image: &str,
    size: &str,
    region: &str,
    ssh_key_id: &str,
) -> Value {
    let mut m = serde_json::Map::new();
    m.insert("name".into(), name.into());
    for (k, v) in [
        ("imageName", image),
        ("size", size),
        ("region", region),
        ("sshKeyId", ssh_key_id),
    ] {
        if !v.trim().is_empty() {
            m.insert(k.into(), v.trim().into());
        }
    }
    Value::Object(m)
}

/// Whether a VM status string names the RUNNING state. Pure.
pub fn status_running(status: &str) -> bool {
    status.trim().eq_ignore_ascii_case("running")
}

/// Whether a VM status string names a paused/off state that needs a `vm_start`
/// before exec. Pure.
pub fn status_suspended(status: &str) -> bool {
    let s = status.trim();
    ["suspended", "stopped", "off", "paused", "suspend"]
        .iter()
        .any(|k| s.eq_ignore_ascii_case(k))
}

/// Whether a VM is in a **settled, startable** state (`vm_start` accepts
/// STOPPED / SUSPENDED / ERRORED; transitional CREATING/SUSPENDING/STOPPING are
/// NOT startable — wait through them). Pure.
pub fn status_startable(status: &str) -> bool {
    let s = status.trim();
    ["stopped", "suspended", "errored"]
        .iter()
        .any(|k| s.eq_ignore_ascii_case(k))
}

/// Whether a VM is fully stopped (the pre-image state). Pure.
pub fn status_stopped(status: &str) -> bool {
    status.trim().eq_ignore_ascii_case("stopped")
}

/// Whether `ensure_running_vm` should (re-)issue a `vm_start` for a VM observed
/// in `status`. `true` iff the VM has an id and is in a settled startable state
/// (STOPPED/SUSPENDED/ERRORED). This is intentionally **not** latched on a prior
/// start: a VM seen back in a startable state means the earlier start did not
/// take (raced/rejected server-side) and must be retried, and re-issuing
/// `vm_start` on an already-starting VM is idempotent. Keeping this pure lets the
/// resume state-machine be unit-tested without a live control plane. Pure.
fn should_attempt_start(id_empty: bool, status: &str) -> bool {
    !id_empty && status_startable(status)
}

/// Whether `checkpoint` names an existing image in `available` (matched on the
/// checkpoint id — machine0's image **name**, what `vm_create.imageName` /
/// restore consumes). Trimmed exact match. Guards the destructive destroy in
/// `restore` against a typo'd/GC'd checkpoint. Pure.
fn restore_checkpoint_present(available: &[CheckpointInfo], checkpoint: &str) -> bool {
    let want = checkpoint.trim();
    !want.is_empty() && available.iter().any(|c| c.id.trim() == want)
}

/// Whether a control-plane error says the named VM does not exist. A
/// non-success HTTP status of the MCP endpoint itself never does: a stateful
/// server answers an expired session with 404 Not Found, and so does a wrong
/// endpoint path, while the VM may still be live and billing.
fn names_absent_vm(error: &anyhow::Error) -> bool {
    mcp::is_vm_absence(error)
}

/// Whether an error string names a "does not exist" condition (idempotent
/// destroy / existence checks). Pure.
fn is_not_found(msg: &str) -> bool {
    // A transport-level `HTTP 404 Not Found` is a session/route miss, not a
    // provider statement that the machine is absent.
    let m = msg.to_ascii_lowercase().replace("http 404 not found", "");
    m.contains("not found")
        || m.contains("does not exist")
        || m.contains("no such")
        || m.contains("no machine")
        || m.contains("unknown machine")
        || m.contains("unknown vm")
}

fn explicit_vm_absence(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    let names_vm = m.contains("vm") || m.contains("machine") || m.contains("instance");
    names_vm && is_not_found(&m)
}

/// Pull a usable address out of a VM object, tolerating the many field names a
/// provider might use (and one level of nesting). Pure.
fn extract_address(v: &Value) -> Option<String> {
    const KEYS: &[&str] = &[
        "publicIp",
        "public_ip",
        "publicIpv4",
        "ipv4",
        "ip",
        "ipAddress",
        "address",
        "host",
        "hostname",
        "fqdn",
    ];
    for k in KEYS {
        if let Some(s) = v.get(k).and_then(Value::as_str) {
            let s = s.trim();
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    for container in ["network", "networking", "net"] {
        if let Some(inner) = v.get(container)
            && let Some(a) = extract_address(inner)
        {
            return Some(a);
        }
    }
    for arr_key in ["networks", "addresses", "interfaces"] {
        if let Some(arr) = v.get(arr_key).and_then(Value::as_array) {
            for item in arr {
                if let Some(a) = extract_address(item) {
                    return Some(a);
                }
            }
        }
    }
    None
}

/// Parse a single VM object (tolerating a `{machine|vm: {...}}` envelope). Pure.
pub fn parse_vm(v: &Value) -> Option<Machine0Vm> {
    let obj = v.get("machine").or_else(|| v.get("vm")).unwrap_or(v);
    let id = obj
        .get("id")
        .or_else(|| obj.get("uuid"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let status = obj
        .get("status")
        .or_else(|| obj.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let address = extract_address(obj);
    let user = obj
        .get("defaultSSHUsername")
        .or_else(|| obj.get("sshUser"))
        .and_then(Value::as_str)
        .map(str::to_string);
    if id.is_empty() && name.is_empty() && address.is_none() {
        return None;
    }
    Some(Machine0Vm {
        id,
        name,
        status,
        address,
        user,
    })
}

/// Validate a by-name VM lookup before destroy can act on it or retire local
/// state. The raw response is deliberately excluded from refusal messages.
fn vm_for_destroy(v: &Value, name: &str) -> Result<Machine0Vm> {
    let Some(vm) = parse_vm(v) else {
        return Err(anyhow!(
            "machine0: vm_get_by_name returned an unrecognized response for {name}; refusing to treat it as already destroyed"
        ));
    };
    if vm.id.is_empty() {
        return Err(anyhow!(
            "machine0: vm_get_by_name returned no VM id for {name}; refusing to treat it as already destroyed"
        ));
    }
    if !vm.name.is_empty() && vm.name != name {
        return Err(anyhow!(
            "machine0: vm_get_by_name for {name} returned a different VM; refusing to destroy or retire it"
        ));
    }
    Ok(vm)
}

/// Treat a plain-text not-found answer as absence, while keeping every other
/// unrecognized response fail-closed for destroy.
fn vm_for_destroy_response(v: &Value, name: &str) -> Result<Option<Machine0Vm>> {
    if let Value::String(message) = v
        && explicit_vm_absence(message)
    {
        return Ok(None);
    }
    vm_for_destroy(v, name).map(Some)
}

/// Parse a `vm_list` response (array, or `{machines|vms|items: [...]}`) into
/// names (falling back to ids). Refuses unknown shapes and unidentifiable rows.
pub fn parse_vm_list(v: &Value) -> Result<Vec<String>> {
    Ok(parse_vm_infos(v)?.into_iter().map(|row| row.id).collect())
}

/// The typed `vm_list` view for `thegn fleet`: the same envelope and row
/// refusals as [`parse_vm_list`] (whose ids these rows carry), plus the
/// optional `status|state`, `size|plan|type`, `region|location` and
/// `created_at|createdAt` (RFC 3339 or epoch) read tolerantly — an absent or
/// wrong-typed optional field is `None`, never an error. `name` is the VM's
/// machine0 id when it reports one.
pub fn parse_vm_infos(v: &Value) -> Result<Vec<crate::provider::SandboxInfo>> {
    use crate::provider::{SandboxInfo, inventory_text, inventory_time_ms};
    let rows = strict_array_field(v, &["machines", "vms", "items"]).map_err(|_| {
        anyhow!("machine0: vm_list returned an unrecognised response shape; refusing to treat it as an empty VM list")
    })?;
    let mut names = std::collections::HashSet::with_capacity(rows.len());
    rows.iter()
        .enumerate()
        .map(|(index, row)| {
            let obj = row.get("machine").or_else(|| row.get("vm")).unwrap_or(row);
            let name = obj
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let id = obj
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let name = name
                .or(id)
                .map(str::to_string)
                .ok_or_else(|| anyhow!("machine0: vm_list element {index} has no name or id"))?;
            anyhow::ensure!(
                names.insert(name.clone()),
                "machine0: vm_list names {name} twice"
            );
            Ok(SandboxInfo {
                id: name,
                name: id.map(str::to_string),
                state: inventory_text(obj, &["status", "state"]),
                size: inventory_text(obj, &["size", "plan", "type"]),
                region: inventory_text(obj, &["region", "location"]),
                created_at_ms: inventory_time_ms(obj, &["created_at", "createdAt"]),
            })
        })
        .collect()
}

/// Parse an `image_list` response into checkpoints. The `id` is the image
/// **name** (what `vm_create.imageName` / restore consumes). Pure.
pub fn parse_image_list(v: &Value) -> Result<Vec<CheckpointInfo>> {
    let rows = strict_array_field(v, &["images", "items"]).map_err(|_| {
        anyhow!("machine0: image_list returned an unrecognised response shape; refusing to treat it as an empty image list")
    })?;
    let mut ids = std::collections::HashSet::with_capacity(rows.len());
    rows.iter()
        .enumerate()
        .map(|(index, e)| {
            let obj = e
                .get("image")
                .filter(|value| value.is_object())
                .unwrap_or(e);
            let id = obj
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .or_else(|| {
                    obj.get("id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                })
                .map(str::to_string)
                .ok_or_else(|| anyhow!("machine0: image_list element {index} has no name or id"))?;
            anyhow::ensure!(
                ids.insert(id.clone()),
                "machine0: image_list names image {id} twice"
            );
            let label = obj
                .get("description")
                .or_else(|| obj.get("label"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            Ok(CheckpointInfo { id, label })
        })
        .collect()
}

/// Parse a `size_list` response into sizes. A size is NVMe-backed when its name
/// carries the `-nvme` suffix; GPU when the `gpu` field is non-null. Rows with
/// unsigned `vcpu`/`ramGb`/`diskGb` values above `u32::MAX` are skipped. Pure.
pub fn parse_size_list(v: &Value) -> Vec<Machine0Size> {
    array_field(v, &["sizes", "items"])
        .iter()
        .filter_map(|e| {
            let name = e
                .get("size")
                .or_else(|| e.get("name"))
                .and_then(Value::as_str)?;
            // A dimension that does not fit u32 is bogus: drop the row rather than
            // wrap it into a plausible value pick_size would rank (THE-3328).
            let dim = |key: &str| u32::try_from(e.get(key).and_then(Value::as_u64).unwrap_or(0));
            Some(Machine0Size {
                name: name.to_string(),
                vcpu: dim("vcpu").ok()?,
                ram_gb: dim("ramGb").ok()?,
                disk_gb: dim("diskGb").ok()?,
                gpu: e.get("gpu").map(|g| !g.is_null()).unwrap_or(false),
                nvme: name.to_ascii_lowercase().contains("nvme"),
                price_micro: e
                    .get("pricePerHourMicro")
                    .and_then(Value::as_u64)
                    .unwrap_or(u64::MAX),
            })
        })
        .collect()
}

/// Pick the **cheapest** size meeting every requirement in `req`. Ties break on
/// the smaller footprint (vcpu then ram) for determinism. `None` if nothing
/// fits. Pure (unit-tested).
pub fn pick_size(sizes: &[Machine0Size], req: &SizeReq) -> Option<String> {
    sizes
        .iter()
        .filter(|s| {
            s.vcpu >= req.min_vcpu
                && s.ram_gb >= req.min_ram_gb
                && s.disk_gb >= req.min_disk_gb
                && (!req.gpu || s.gpu)
                && (!req.nvme || s.nvme)
                // Don't hand a GPU box to a request that didn't ask for one
                // (GPU sizes are pricey + often gpuOnly-imaged).
                && (req.gpu || !s.gpu)
        })
        .min_by(|a, b| {
            a.price_micro
                .cmp(&b.price_micro)
                .then(a.vcpu.cmp(&b.vcpu))
                .then(a.ram_gb.cmp(&b.ram_gb))
        })
        .map(|s| s.name.clone())
}

/// Parse an ssh-key list into `(id, publicKey)` pairs. Pure.
pub fn parse_ssh_key_list(v: &Value) -> Result<Vec<(String, String)>> {
    let rows = strict_array_field(v, &["sshKeys", "keys", "items"]).map_err(|_| {
        anyhow!("machine0: ssh_key_list returned an unrecognised response shape; refusing to treat it as an empty key list")
    })?;
    let mut ids = std::collections::HashSet::with_capacity(rows.len());
    rows.iter()
        .enumerate()
        .map(|(index, e)| {
            let obj = e
                .get("sshKey")
                .or_else(|| e.get("key"))
                .filter(|value| value.is_object())
                .unwrap_or(e);
            let id = obj
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| anyhow!("machine0: ssh_key_list element {index} has no id"))?
                .to_string();
            anyhow::ensure!(
                ids.insert(id.clone()),
                "machine0: ssh_key_list repeats key id {id}"
            );
            let pk = obj
                .get("publicKey")
                .or_else(|| obj.get("public_key"))
                .or_else(|| obj.get("key"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            Ok((id, pk))
        })
        .collect()
}

/// Extract the created object's id (tolerating `{sshKey|key|image: {...}}`
/// envelopes and `id`/`sshKeyId`/`keyId`/`name` fields). Pure.
pub fn parse_created_id(v: &Value) -> Option<String> {
    let obj = v
        .get("sshKey")
        .or_else(|| v.get("key"))
        .or_else(|| v.get("image"))
        .or_else(|| v.get("machine"))
        .unwrap_or(v);
    [
        obj.get("id"),
        obj.get("sshKeyId"),
        obj.get("keyId"),
        obj.get("name"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .map(str::trim)
    .find(|id| !id.is_empty())
    .map(str::to_string)
}

/// The first array under any of `keys` at the top level, or `v` itself if it is
/// an array. Pure helper for `parse_size_list`.
fn array_field(v: &Value, keys: &[&str]) -> Vec<Value> {
    if let Some(a) = v.as_array() {
        return a.clone();
    }
    for k in keys {
        if let Some(a) = v.get(k).and_then(Value::as_array) {
            return a.clone();
        }
    }
    Vec::new()
}

/// Borrow list rows only when the response has one recognized list shape.
fn strict_array_field<'a>(v: &'a Value, keys: &[&str]) -> Result<&'a [Value]> {
    if let Some(rows) = v.as_array() {
        return Ok(rows);
    }
    let Some(object) = v.as_object() else {
        return Err(anyhow!("unrecognised list shape"));
    };
    let mut present = keys.iter().filter(|key| object.contains_key(**key));
    let Some(key) = present.next() else {
        return Err(anyhow!("unrecognised list shape"));
    };
    if present.next().is_some() {
        return Err(anyhow!("unrecognised list shape"));
    }
    object
        .get(*key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| anyhow!("unrecognised list shape"))
}

/// Whether two OpenSSH public keys are the same material (compare `type base64`,
/// ignoring the trailing comment). Pure.
fn same_pubkey(a: &str, b: &str) -> bool {
    fn norm(s: &str) -> String {
        s.split_whitespace().take(2).collect::<Vec<_>>().join(" ")
    }
    let (a, b) = (a.trim(), b.trim());
    !a.is_empty() && !b.is_empty() && norm(a) == norm(b)
}

#[derive(Clone, Copy)]
struct UploadLimits {
    max_depth: usize,
    max_files: usize,
    max_file_bytes: u64,
    max_total_bytes: u64,
}

const FLAKE_UPLOAD_LIMITS: UploadLimits = UploadLimits {
    max_depth: crate::provider::DOWNLOAD_MAX_DEPTH,
    max_files: crate::provider::DOWNLOAD_MAX_FILES,
    max_file_bytes: crate::provider::DOWNLOAD_MAX_FILE_BYTES,
    max_total_bytes: crate::provider::DOWNLOAD_MAX_TOTAL_BYTES,
};

struct FlakeTree {
    files: Vec<(String, Vec<u8>)>,
    skipped: Vec<String>,
    digest: String,
}

fn local_flake_root(loc: &str) -> Result<Option<PathBuf>> {
    let path = Path::new(loc);
    if !path.is_absolute() {
        return Err(anyhow!(
            "machine0: provision_flake needs an absolute local path or immutable remote revision"
        ));
    }
    if !path
        .try_exists()
        .with_context(|| format!("machine0: inspect local provision flake {loc:?}"))?
    {
        return Ok(None);
    }

    let canonical = std::fs::canonicalize(path)
        .with_context(|| format!("machine0: canonicalize local provision flake {loc:?}"))?;
    let root = if canonical.is_file() {
        if canonical.file_name().is_some_and(|name| name == "flake.nix") {
            canonical.parent().map(Path::to_path_buf)
        } else {
            None
        }
    } else if canonical.is_dir() {
        Some(canonical)
    } else {
        None
    }
    .ok_or_else(|| anyhow!("machine0: local provision flake {loc:?} is not a directory containing a regular flake.nix"))?;

    let flake_nix = root.join("flake.nix");
    let metadata = std::fs::symlink_metadata(&flake_nix)
        .with_context(|| format!("machine0: inspect {}", flake_nix.display()))?;
    if !metadata.file_type().is_file() {
        return Err(anyhow!(
            "machine0: local provision flake {loc:?} is not a directory containing a regular flake.nix"
        ));
    }
    Ok(Some(root))
}

fn validate_immutable_remote_flake_ref(reference: &str) -> Result<()> {
    let source = reference
        .split_once('#')
        .map_or(reference, |(source, _)| source);
    if attribute_is_empty(reference) {
        return Err(anyhow!(
            "machine0: provision_flake has an empty output attribute"
        ));
    }
    let (kind, path) = source
        .split_once(':')
        .ok_or_else(|| anyhow!("machine0: unrecognised remote provision_flake source"))?;
    if !matches!(kind, "github" | "gitlab" | "sourcehut") {
        return Err(anyhow!(
            "machine0: remote provision_flake needs a pinned revision from github:, gitlab:, or sourcehut:"
        ));
    }
    let mut parts = path.split('/');
    let owner = parts.next().unwrap_or_default();
    let repo = parts.next().unwrap_or_default();
    let revision = parts.next().unwrap_or_default();
    let valid_revision =
        matches!(revision.len(), 40 | 64) && revision.bytes().all(|byte| byte.is_ascii_hexdigit());
    if owner.is_empty() || repo.is_empty() || !valid_revision || parts.next().is_some() {
        return Err(anyhow!(
            "machine0: remote provision_flake must pin a 40- or 64-digit hexadecimal revision"
        ));
    }
    Ok(())
}

fn attribute_is_empty(reference: &str) -> bool {
    reference
        .split_once('#')
        .is_some_and(|(_, attribute)| attribute.trim().is_empty())
}

fn admit_walk_item(
    item: std::result::Result<ignore::DirEntry, ignore::Error>,
) -> Result<Option<ignore::DirEntry>> {
    item.map(Some)
        .map_err(|error| anyhow!("machine0: flake walk failed: {error}"))
}

fn collect_flake_tree(root: &Path, limits: &UploadLimits) -> Result<FlakeTree> {
    let mut files = Vec::new();
    let mut skipped = Vec::new();
    let mut total_bytes = 0_u64;
    let walk = ignore::WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(true)
        .git_exclude(true)
        .git_global(true)
        .require_git(false)
        .follow_links(false)
        .filter_entry(|entry| entry.file_name() != ".git")
        .build();

    for item in walk {
        let Some(entry) = admit_walk_item(item)? else {
            continue;
        };
        if entry.depth() > limits.max_depth {
            return Err(anyhow!(
                "machine0: flake upload exceeds depth limit {}",
                limits.max_depth
            ));
        }
        let file_type = entry.file_type().ok_or_else(|| {
            anyhow!(
                "machine0: flake walk entry has no file type: {}",
                entry.path().display()
            )
        })?;
        if file_type.is_dir() {
            continue;
        }
        let relative = entry.path().strip_prefix(root).with_context(|| {
            format!(
                "machine0: flake entry escaped root: {}",
                entry.path().display()
            )
        })?;
        let relative = relative
            .to_str()
            .ok_or_else(|| {
                anyhow!(
                    "machine0: flake path is not valid UTF-8: {}",
                    relative.display()
                )
            })?
            .replace('\\', "/");
        if !file_type.is_file() {
            skipped.push(relative);
            continue;
        }

        let next_count = files
            .len()
            .checked_add(1)
            .ok_or_else(|| anyhow!("machine0: flake file count overflow"))?;
        if next_count > limits.max_files {
            return Err(anyhow!(
                "machine0: flake upload exceeds file limit {}",
                limits.max_files
            ));
        }
        let mut file =
            thegn_core::fsperm::open_regular_file_nofollow(entry.path()).with_context(|| {
                format!(
                    "machine0: open flake file without following links: {}",
                    entry.path().display()
                )
            })?;
        let size = file.metadata()?.len();
        if size > limits.max_file_bytes {
            return Err(anyhow!(
                "machine0: flake file exceeds byte limit {}: {relative}",
                limits.max_file_bytes
            ));
        }
        let remaining_total = limits
            .max_total_bytes
            .checked_sub(total_bytes)
            .ok_or_else(|| anyhow!("machine0: flake total byte count exceeded limit"))?;
        if size > remaining_total {
            return Err(anyhow!(
                "machine0: flake upload exceeds total byte limit {}",
                limits.max_total_bytes
            ));
        }
        let allowed_bytes = limits.max_file_bytes.min(remaining_total);
        let read_limit = allowed_bytes.saturating_add(1);
        let mut bytes = Vec::new();
        file.by_ref()
            .take(read_limit)
            .read_to_end(&mut bytes)
            .with_context(|| format!("machine0: read flake file: {relative}"))?;
        if bytes.len() as u64 > allowed_bytes {
            return Err(anyhow!(
                "machine0: flake file grew past upload byte limit: {relative}"
            ));
        }
        total_bytes = total_bytes
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| anyhow!("machine0: flake total byte count overflow"))?;
        if total_bytes > limits.max_total_bytes {
            return Err(anyhow!(
                "machine0: flake upload exceeds total byte limit {}",
                limits.max_total_bytes
            ));
        }
        files.push((relative, bytes));
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));
    let digest = flake_generation_digest(&files, None);
    Ok(FlakeTree {
        files,
        skipped,
        digest,
    })
}

fn flake_generation_digest(files: &[(String, Vec<u8>)], attr: Option<&str>) -> String {
    let mut digest = Sha256::new();
    for (relative, contents) in files {
        digest.update(relative.as_bytes());
        digest.update([0]);
        digest.update(contents.len().to_string().as_bytes());
        digest.update([0]);
        digest.update(Sha256::digest(contents));
    }
    if let Some(attr) = attr {
        digest.update(attr.as_bytes());
    }
    thegn_core::util::hex_lower(digest.finalize())
}

fn flake_identity_for(tree_digest: Option<&str>, flake: &str) -> String {
    match tree_digest {
        Some(digest) => format!("tree:{digest}"),
        None => format!(
            "ref:{}",
            thegn_core::util::hex_lower(Sha256::digest(flake.trim().as_bytes()))
        ),
    }
}

#[cfg(test)]
mod wait_budget_tests {
    use super::{Machine0Provider, Machine0Vm};
    use crate::op_budget::OpBudget;
    use std::future;
    use std::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn stalled_probe_ends_at_the_budget() {
        let budget = OpBudget::start(Duration::from_secs(180));
        let started = tokio::time::Instant::now();
        let mut probe_calls: usize = 0;
        let result = tokio::time::timeout(
            Duration::from_secs(600),
            Machine0Provider::poll_vm_status(
                &budget,
                Duration::from_secs(4),
                || {
                    probe_calls += 1;
                    let stalled = probe_calls > 1;
                    let vm = Machine0Vm {
                        id: "vm-1".into(),
                        name: "test-vm".into(),
                        status: "STOPPING".into(),
                        address: None,
                        user: None,
                    };
                    async move {
                        if stalled {
                            future::pending::<anyhow::Result<Option<Machine0Vm>>>().await
                        } else {
                            Ok(Some(vm))
                        }
                    }
                },
                |status| status == "STOPPED",
            ),
        )
        .await
        .expect("stalled probe must be bounded by the operation budget");
        let elapsed = started.elapsed();

        assert_eq!(result, Err("STOPPING".into()));
        assert!(
            elapsed <= Duration::from_secs(180),
            "budget elapsed {elapsed:?} exceeded 180s"
        );
        assert_eq!(elapsed, Duration::from_secs(180));
    }

    #[tokio::test(start_paused = true)]
    async fn probe_reaching_the_state_returns_ok() {
        let budget = OpBudget::start(Duration::from_secs(180));
        let result = Machine0Provider::poll_vm_status(
            &budget,
            Duration::from_secs(4),
            || async {
                Ok(Some(Machine0Vm {
                    id: "vm-1".into(),
                    name: "test-vm".into(),
                    status: "STOPPED".into(),
                    address: None,
                    user: None,
                }))
            },
            |status| status == "STOPPED",
        )
        .await;

        assert_eq!(result, Ok(()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_SCOPE: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn tool_drift_reports_missing() {
        let listed = tools::ALL
            .iter()
            .filter(|name| **name != tools::VM_STOP)
            .map(|name| (*name).to_string())
            .collect::<Vec<_>>();

        assert_eq!(tool_drift(&listed), vec!["vm_stop"]);
    }

    #[test]
    fn tool_drift_empty_when_all_present() {
        let listed = tools::ALL
            .iter()
            .map(|name| (*name).to_string())
            .collect::<Vec<_>>();

        assert!(tool_drift(&listed).is_empty());
    }

    fn provider_for_scope(
        endpoint: &str,
        api_key: &str,
        account_identity: &str,
    ) -> Machine0Provider {
        Machine0Provider::new(Machine0Spec {
            endpoint: endpoint.to_string(),
            api_key: api_key.to_string(),
            account_identity: account_identity.to_string(),
            name: "dev".to_string(),
            image: String::new(),
            size: String::new(),
            size_req: SizeReq::default(),
            region: String::new(),
            provision_flake: String::new(),
            ssh_user: String::new(),
            key_path: "/tmp/test-key".into(),
            pubkey: String::new(),
            max_instances: 1,
            max_lifetime_secs: 0,
            skip_ready_wait: true,
        })
    }

    async fn listed_vm_provider(
        name: &str,
    ) -> (
        Machine0Provider,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<usize>,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let name = name.to_string();
        let reply_name = name.clone();
        let forbidden_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let server_calls = std::sync::Arc::clone(&forbidden_calls);
        let (endpoint, server) = mcp::tests::fault_server(move |request| {
            let id = mcp::tests::request_rpc_id(request);
            let tool = if request.contains("vm_get_by_name") {
                serde_json::json!({
                    "id": "vm-1",
                    "name": reply_name.clone(),
                    "status": "RUNNING"
                })
            } else if request.contains("vm_list") {
                serde_json::json!({
                    "vms": [{"id": "vm-1", "name": reply_name.clone(), "status": "RUNNING"}]
                })
            } else {
                if request.contains("vm_create")
                    || request.contains("vm_destroy")
                    || request.contains("vm_start")
                {
                    server_calls.fetch_add(1, Ordering::SeqCst);
                }
                serde_json::json!({"ok": true})
            };
            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"structuredContent": tool}
            })
            .to_string();
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
        })
        .await;
        let provider = Machine0Provider::new(Machine0Spec {
            endpoint,
            api_key: "k".into(),
            account_identity: "test-account".into(),
            name: name.clone(),
            image: String::new(),
            size: String::new(),
            size_req: SizeReq::default(),
            region: String::new(),
            provision_flake: String::new(),
            ssh_user: String::new(),
            key_path: std::env::temp_dir().join("thegn-test-machine0-key"),
            pubkey: String::new(),
            max_instances: 1,
            max_lifetime_secs: 0,
            skip_ready_wait: true,
        });
        (provider, forbidden_calls, server)
    }

    #[tokio::test]
    async fn destroy_refuses_a_listed_vm_without_custody_or_pending_record() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-m0-unowned-destroy";
        let (provider, forbidden_calls, _server) = listed_vm_provider(name).await;

        let error = provider
            .destroy(name)
            .await
            .expect_err("destroy must refuse an unowned listed VM");

        assert!(
            format!("{error:#}").contains("refusing to destroy"),
            "{error:#}"
        );
        assert_eq!(forbidden_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn adopt_listed_pending_refuses_a_listed_vm_without_custody() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-m0-unowned-adopt";
        let (provider, forbidden_calls, _server) = listed_vm_provider(name).await;

        let error = crate::provider::Provider::Machine0(provider)
            .ensure_exists(name)
            .await
            .expect_err("ensure-exists must refuse an unowned listed VM");

        assert!(
            format!("{error:#}").contains("refusing to adopt"),
            "{error:#}"
        );
        assert_eq!(forbidden_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn adopt_listed_pending_accepts_a_listed_vm_with_custody() {
        let _state = thegn_core::testenv::IsolatedState::new();
        const PUBKEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIgVgF3FLyN2aHUalBpkk3cMVfTgD+7TrbdfTAcSvLvB thegn";
        let name = "tg-m0-owned-adopt";
        let (provider, forbidden_calls, _server) = listed_vm_provider(name).await;
        let account = thegn_core::managed_ssh::account_label(&provider.spec.key_path);
        thegn_core::managed_ssh::record_authorized(
            "machine0",
            &account,
            name,
            &provider.spec.key_path,
            PUBKEY,
        )
        .unwrap();

        let created = crate::provider::Provider::Machine0(provider)
            .ensure_exists(name)
            .await
            .expect("custody proves the listed VM is managed");

        assert!(!created);
        assert_eq!(forbidden_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn resume_refuses_without_custody() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-m0-unowned-resume";
        let (provider, forbidden_calls, _server) = listed_vm_provider(name).await;

        let error = provider
            .resume(name)
            .await
            .expect_err("resume must refuse an unowned VM");

        assert!(
            format!("{error:#}").contains("refusing to resume and provision"),
            "{error:#}"
        );
        assert_eq!(forbidden_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn pending_scope_survives_credential_rotation_and_default_port_spelling() {
        let old_key = provider_for_scope(
            "https://example-host.test/mcp",
            "credential-a",
            "MACHINE0_API_KEY",
        );
        let rotated_key = provider_for_scope(
            "https://example-host.test:443/mcp",
            "credential-b",
            "MACHINE0_API_KEY",
        );
        assert_eq!(old_key.pending_scope(), rotated_key.pending_scope());

        let root = tempfile::tempdir().unwrap();
        let registry = root.path().join("vps");
        pending::record_at(&registry, &old_key.pending_scope(), "accepted").unwrap();
        let admission = admit_create(
            Ok(vec![]),
            pending::names_at(&registry, &rotated_key.pending_scope()),
            "next",
            1,
        );
        assert!(
            admission.is_err(),
            "the unresolved slot must count after rotation"
        );
    }

    #[test]
    fn create_admission_fails_closed_when_the_list_errors() {
        let secret_error = "https://secret.example/token=abc";
        let cases = [
            (
                "provider failure",
                Err(anyhow!("{secret_error}")),
                false,
                true,
            ),
            (
                "authentication failure",
                Err(anyhow!("HTTP 401 unauthorized")),
                false,
                true,
            ),
            (
                "list timeout",
                Err(anyhow!("request timed out")),
                false,
                true,
            ),
            ("empty list", Ok(vec![]), true, false),
            (
                "under cap",
                Ok(vec!["a", "b", "c", "d"]
                    .into_iter()
                    .map(str::to_string)
                    .collect()),
                true,
                false,
            ),
            (
                "at cap",
                Ok(vec!["a", "b", "c", "d", "e"]
                    .into_iter()
                    .map(str::to_string)
                    .collect()),
                false,
                false,
            ),
            (
                "over cap",
                Ok(vec!["a", "b", "c", "d", "e", "f"]
                    .into_iter()
                    .map(str::to_string)
                    .collect()),
                false,
                false,
            ),
        ];

        for (case_name, listed, admits, expect_list_error) in cases {
            let result = admit_create(listed, Ok(vec![]), "new", 5);
            assert_eq!(
                matches!(result.as_ref(), Ok(pending::Admission::Create)),
                admits,
                "{case_name}"
            );
            if expect_list_error {
                match result {
                    Err(error) => {
                        let message = error.to_string();
                        assert!(message.contains("provider/API list error"));
                        assert!(!message.contains(secret_error));
                    }
                    Ok(_) => panic!("list error must refuse creation"),
                }
            }
        }

        assert!(admit_create(parse_vm_list(&json!({ "data": [] })), Ok(vec![]), "new", 5).is_err());
    }

    #[test]
    fn pending_creates_count_against_the_cap() {
        let listed = || {
            Ok(vec!["a", "b", "c"]
                .into_iter()
                .map(str::to_string)
                .collect())
        };
        let pending_names = || Ok(vec!["d", "e"].into_iter().map(str::to_string).collect());
        let error = admit_create(listed(), pending_names(), "f", 5).unwrap_err();
        assert!(error.to_string().contains("d, e"));
        assert_eq!(
            admit_create(listed(), pending_names(), "f", 6).unwrap(),
            pending::Admission::Create
        );
        assert_eq!(
            admit_create(
                Ok(vec!["a", "d"].into_iter().map(str::to_string).collect()),
                Ok(vec!["d".to_string()]),
                "f",
                3,
            )
            .unwrap(),
            pending::Admission::Create
        );
    }

    #[test]
    fn a_pending_create_for_this_name_adopts_the_listed_vm() {
        assert_eq!(
            admit_create(
                Ok(vec!["dev".to_string()]),
                Ok(vec!["dev".to_string()]),
                "dev",
                1,
            )
            .unwrap(),
            pending::Admission::Adopt
        );
    }

    #[test]
    fn stale_or_unaccepted_intent_cannot_authorize_adoption() {
        let root = tempfile::tempdir().unwrap();
        let record = pending::record_at(&root.path().join("vps"), TEST_SCOPE, "dev").unwrap();

        let error = validate_adoption_record(&record).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("no correlated provider acceptance")
        );
        assert_eq!(
            pending::read_at(&root.path().join("vps"), TEST_SCOPE, "dev").unwrap(),
            Some(record)
        );
    }

    #[test]
    fn an_unlisted_pending_create_is_unresolved_not_created_again() {
        assert_eq!(
            admit_create(Ok(vec![]), Ok(vec!["dev".to_string()]), "dev", 5,).unwrap(),
            pending::Admission::Unresolved
        );
        let refusal: anyhow::Error = pending_outcome_unknown("dev").into();
        assert!(refusal.downcast_ref::<PendingOutcomeUnknown>().is_some());
        assert!(refusal.to_string().contains("retry later, or destroy dev"));
    }

    #[test]
    fn definite_refusal_retires_but_mismatched_reply_keeps_the_generation_counted() {
        let root = tempfile::tempdir().unwrap();
        let registry = root.path().join("vps");
        let definite_record = pending::record_at(&registry, TEST_SCOPE, "definite").unwrap();
        let refusal = mcp::DefiniteRefusal::new("machine0 vm_create: invalid image".to_string());
        let refusal: anyhow::Error = refusal.into();
        assert!(mcp::is_definite_refusal(&refusal));
        retire_pending_after_create_error_at(
            &registry,
            TEST_SCOPE,
            "definite",
            &definite_record.generation,
            mcp::is_definite_refusal(&refusal),
        )
        .unwrap();
        assert!(pending::names_at(&registry, TEST_SCOPE).unwrap().is_empty());

        let auth_record = pending::record_at(&registry, TEST_SCOPE, "auth-refused").unwrap();
        let auth_refusal = crate::provider::lifecycle_status_error(
            "machine0",
            "mcp vm_create",
            reqwest::StatusCode::UNAUTHORIZED,
        );
        assert!(crate::provider::is_provider_auth_expired(&auth_refusal));
        retire_pending_after_create_error_at(
            &registry,
            TEST_SCOPE,
            "auth-refused",
            &auth_record.generation,
            mcp::is_definite_refusal(&auth_refusal)
                || crate::provider::is_provider_auth_expired(&auth_refusal),
        )
        .unwrap();
        assert!(pending::names_at(&registry, TEST_SCOPE).unwrap().is_empty());

        let ambiguous_record = pending::record_at(&registry, TEST_SCOPE, "ambiguous").unwrap();
        let ambiguous =
            anyhow!("machine0 mcp vm_create: response id did not match persisted request id");
        assert!(!mcp::is_definite_refusal(&ambiguous));
        retire_pending_after_create_error_at(
            &registry,
            TEST_SCOPE,
            "ambiguous",
            &ambiguous_record.generation,
            mcp::is_definite_refusal(&ambiguous),
        )
        .unwrap();
        assert_eq!(
            pending::names_at(&registry, TEST_SCOPE).unwrap(),
            vec!["ambiguous".to_string()]
        );
        assert_eq!(
            pending::read_at(&registry, TEST_SCOPE, "ambiguous").unwrap(),
            Some(ambiguous_record)
        );
    }

    #[test]
    fn an_unreserved_same_name_vm_is_refused_not_duplicated() {
        let error = admit_create(Ok(vec!["dev".to_string()]), Ok(vec![]), "dev", 5).unwrap_err();
        assert!(error.to_string().contains("refusing to create a duplicate"));
    }

    #[test]
    fn an_unreadable_pending_store_refuses_creation() {
        let error = admit_create(Ok(vec![]), Err(anyhow!("boom")), "dev", 5).unwrap_err();
        assert!(error.to_string().contains("pending create reservations"));
    }

    #[test]
    fn listed_pending_without_a_record_is_settled() {
        assert_eq!(
            listed_pending_action(&Ok(vec!["other".to_string()]), "dev"),
            ListedPending::Settled
        );
        assert_eq!(
            listed_pending_action(&Ok(vec![]), "dev"),
            ListedPending::Settled
        );
    }

    #[test]
    fn listed_pending_with_a_record_adopts() {
        assert_eq!(
            listed_pending_action(&Ok(vec!["dev".to_string(), "web".to_string()]), "dev"),
            ListedPending::Adopt
        );
    }

    #[test]
    fn listed_pending_with_an_unreadable_store_is_unknown() {
        assert_eq!(
            listed_pending_action(&Err(anyhow!("boom")), "dev"),
            ListedPending::Unknown
        );
    }

    #[test]
    fn vm_create_args_omits_empty_flags() {
        let full = vm_create_args("dev", "nixos-25-11-loaded", "large", "us-east", "key-1");
        assert_eq!(full["name"], "dev");
        assert_eq!(full["imageName"], "nixos-25-11-loaded");
        assert_eq!(full["size"], "large");
        assert_eq!(full["region"], "us-east");
        assert_eq!(full["sshKeyId"], "key-1");
        // Empties are dropped so machine0 applies its defaults.
        let bare = vm_create_args("dev", "", "", "  ", "");
        assert_eq!(bare["name"], "dev");
        assert!(bare.get("imageName").is_none());
        assert!(bare.get("size").is_none());
        assert!(bare.get("region").is_none());
        assert!(bare.get("sshKeyId").is_none());
    }

    #[test]
    fn status_helpers() {
        assert!(status_running("RUNNING"));
        assert!(status_running("running"));
        assert!(!status_running("SUSPENDED"));
        assert!(status_suspended("SUSPENDED"));
        assert!(status_suspended("stopped"));
        assert!(!status_suspended("RUNNING"));
        // startable = settled off-states; transitional states are NOT startable.
        assert!(status_startable("STOPPED"));
        assert!(status_startable("SUSPENDED"));
        assert!(status_startable("ERRORED"));
        assert!(!status_startable("SUSPENDING"));
        assert!(!status_startable("CREATING"));
        assert!(!status_startable("RUNNING"));
        assert!(status_stopped("STOPPED"));
        assert!(!status_stopped("SUSPENDED"));
    }

    #[test]
    fn should_attempt_start_retries_a_start_that_did_not_take() {
        // Settled off-states get a start — including when a prior start "took"
        // but the VM settled back to startable (no latch pins it): the audit's
        // "started == true prevents any further start" bug is gone.
        assert!(should_attempt_start(false, "STOPPED"));
        assert!(should_attempt_start(false, "SUSPENDED"));
        assert!(should_attempt_start(false, "ERRORED"));
        // No id ⇒ nothing to start.
        assert!(!should_attempt_start(true, "STOPPED"));
        // Transitional / already-running states are not (re-)started, so a
        // booting VM is never spammed with vm_start.
        assert!(!should_attempt_start(false, "CREATING"));
        assert!(!should_attempt_start(false, "SUSPENDING"));
        assert!(!should_attempt_start(false, "STOPPING"));
        assert!(!should_attempt_start(false, "RUNNING"));
    }

    #[test]
    fn restore_checkpoint_present_guards_against_missing_image() {
        let images = parse_image_list(&json!({ "images": [
            { "name": "gm-1" }, { "name": "dev-1700" }
        ]}))
        .unwrap();
        // Present ⇒ restore may proceed (destroy is safe).
        assert!(restore_checkpoint_present(&images, "gm-1"));
        assert!(restore_checkpoint_present(&images, "  dev-1700  ")); // trimmed
        // Absent (typo / GC'd) ⇒ refuse BEFORE the destructive destroy.
        assert!(!restore_checkpoint_present(&images, "gm-2"));
        assert!(!restore_checkpoint_present(&images, ""));
        assert!(!restore_checkpoint_present(&[], "gm-1"));
    }

    #[test]
    fn attest_flake_identity_tracks_tree_ref_and_attribute() {
        let files = [("flake.nix".to_string(), b"{ }".to_vec())];
        let base_tree = flake_generation_digest(&files, None);
        let host = flake_generation_digest(&files, Some("host"));
        let other_attr = flake_generation_digest(&files, Some("other"));
        let changed_tree = flake_generation_digest(
            &[("flake.nix".to_string(), b"{ changed = true; }".to_vec())],
            Some("host"),
        );
        let host_identity = flake_identity_for(Some(&host), "/local/flake#host");
        assert!(host_identity.starts_with("tree:"));
        assert_ne!(
            host_identity,
            flake_identity_for(Some(&base_tree), "/local/flake")
        );
        assert_ne!(
            host_identity,
            flake_identity_for(Some(&other_attr), "/local/flake#other")
        );
        assert_ne!(
            host_identity,
            flake_identity_for(Some(&changed_tree), "/local/flake#host")
        );

        let url = flake_identity_for(None, "github:me/env#host");
        assert!(url.starts_with("ref:"));
        assert_eq!(url, flake_identity_for(None, "  github:me/env#host  "));
        assert_ne!(url, flake_identity_for(None, "github:me/env#other"));
    }

    #[test]
    fn flake_upload_root_must_hold_a_regular_flake_nix() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        std::fs::create_dir(&missing).unwrap();
        assert!(local_flake_root(missing.to_str().unwrap()).is_err());

        let root = dir.path().join("flake");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("flake.nix"), "{ }").unwrap();
        let canonical = std::fs::canonicalize(&root).unwrap();
        assert_eq!(
            local_flake_root(root.to_str().unwrap()).unwrap(),
            Some(canonical.clone())
        );
        assert!(local_flake_root("./flake").is_err());
        assert_eq!(
            local_flake_root(root.join("flake.nix").to_str().unwrap()).unwrap(),
            Some(canonical.clone())
        );
        assert_eq!(
            local_flake_root(dir.path().join("does-not-exist").to_str().unwrap()).unwrap(),
            None
        );

        let linked = dir.path().join("flake-link");
        match thegn_core::fsperm::create_symlink(&root, &linked, true) {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                return;
            }
            Err(error) => panic!("create root symlink: {error}"),
        }
        assert_eq!(
            local_flake_root(linked.to_str().unwrap()).unwrap(),
            Some(canonical)
        );
    }

    #[test]
    fn remote_flake_refs_require_pinned_immutable_revisions() {
        let revision = "0123456789abcdef0123456789abcdef01234567";
        for reference in [
            format!("github:owner/repo/{revision}#host"),
            format!("gitlab:owner/repo/{revision}"),
            format!("sourcehut:owner/repo/{revision}#nixosConfigurations.host"),
        ] {
            assert!(validate_immutable_remote_flake_ref(&reference).is_ok());
        }

        for reference in [
            "github:owner/repo#host".to_string(),
            "github:owner/repo/main#host".to_string(),
            "github:owner/repo/0123#host".to_string(),
            "https://example.invalid/flake.tar.gz#host".to_string(),
            "github:owner/repo/0123456789abcdef0123456789abcdef01234567#".to_string(),
        ] {
            assert!(
                validate_immutable_remote_flake_ref(&reference).is_err(),
                "accepted mutable or ambiguous ref {reference:?}"
            );
        }
    }

    #[test]
    fn flake_upload_walk_error_propagates() {
        let error = ignore::Error::Io(std::io::Error::other("boom"));
        assert!(admit_walk_item(Err(error)).is_err());
    }

    #[test]
    fn flake_upload_enforces_file_and_byte_limits() {
        let limits = UploadLimits {
            max_depth: 8,
            max_files: 2,
            max_file_bytes: 4,
            max_total_bytes: 6,
        };
        let dir = tempfile::tempdir().unwrap();

        let three_files = dir.path().join("three");
        std::fs::create_dir(&three_files).unwrap();
        for name in ["a", "b", "c"] {
            std::fs::write(three_files.join(name), "x").unwrap();
        }
        assert!(collect_flake_tree(&three_files, &limits).is_err());

        let oversized = dir.path().join("oversized");
        std::fs::create_dir(&oversized).unwrap();
        std::fs::write(oversized.join("a"), "12345").unwrap();
        assert!(collect_flake_tree(&oversized, &limits).is_err());

        let aggregate = dir.path().join("aggregate");
        std::fs::create_dir(&aggregate).unwrap();
        std::fs::write(aggregate.join("a"), "1234").unwrap();
        std::fs::write(aggregate.join("b"), "5678").unwrap();
        assert!(collect_flake_tree(&aggregate, &limits).is_err());

        let within = dir.path().join("within");
        std::fs::create_dir(&within).unwrap();
        std::fs::write(within.join("a"), "123").unwrap();
        std::fs::write(within.join("b"), "45").unwrap();
        assert_eq!(collect_flake_tree(&within, &limits).unwrap().files.len(), 2);

        let too_deep = dir.path().join("too-deep");
        std::fs::create_dir_all(too_deep.join("nested")).unwrap();
        std::fs::write(too_deep.join("nested").join("a"), "x").unwrap();
        let depth_limits = UploadLimits {
            max_depth: 1,
            ..limits
        };
        assert!(collect_flake_tree(&too_deep, &depth_limits).is_err());
    }

    #[test]
    fn flake_upload_skips_symlinks_without_reading_them() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let outside = dir.path().join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(&outside, "secret").unwrap();
        let link = root.join("outside-link");
        match thegn_core::fsperm::create_symlink(&outside, &link, false) {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                return;
            }
            Err(error) => panic!("create file symlink: {error}"),
        }
        let tree = collect_flake_tree(&root, &FLAKE_UPLOAD_LIMITS).unwrap();
        assert!(tree.files.is_empty());
        assert_eq!(tree.skipped, vec!["outside-link".to_string()]);
    }

    #[test]
    fn flake_upload_generation_digest_changes_with_content() {
        let files = vec![("flake.nix".to_string(), b"{ }".to_vec())];
        let digest = flake_generation_digest(&files, Some("host"));
        assert_eq!(digest, flake_generation_digest(&files, Some("host")));
        assert_ne!(
            digest,
            flake_generation_digest(&[("flake.nix".to_string(), b"{x}".to_vec())], Some("host"))
        );
        assert_ne!(
            digest,
            flake_generation_digest(&[("other.nix".to_string(), b"{ }".to_vec())], Some("host"))
        );
        assert_ne!(digest, flake_generation_digest(&files, Some("other")));
    }

    #[tokio::test]
    async fn plan_flake_refuses_a_local_ref_with_an_empty_attribute() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("flake.nix"), b"{ }").unwrap();
        let mut provider = provider_for_scope("https://example-host.test/mcp", "k", "acct");
        provider.spec.provision_flake = format!("{}#  ", root.path().display());

        let error = provider
            .plan_flake()
            .await
            .err()
            .expect("a local flake with an empty output attribute must be refused");
        assert!(
            error.to_string().contains("empty output attribute"),
            "unexpected error: {error:#}"
        );
    }

    #[tokio::test]
    async fn suspend_clears_an_endpoint_cached_by_a_concurrent_resolve() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let _state = thegn_core::testenv::IsolatedState::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let lookup_started = Arc::new(tokio::sync::Notify::new());
        let release_lookup = Arc::new(tokio::sync::Notify::new());
        let lookups = Arc::new(AtomicUsize::new(0));
        let server_lookup_started = Arc::clone(&lookup_started);
        let server_release_lookup = Arc::clone(&release_lookup);
        let server_lookups = Arc::clone(&lookups);
        let _server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let lookup_started = Arc::clone(&server_lookup_started);
                let release_lookup = Arc::clone(&server_release_lookup);
                let lookups = Arc::clone(&server_lookups);
                tokio::spawn(async move {
                    let mut bytes = Vec::new();
                    let mut buffer = [0_u8; 4096];
                    let body_end = loop {
                        if let Some(header_start) =
                            bytes.windows(4).position(|window| window == b"\r\n\r\n")
                        {
                            let header_end = header_start + 4;
                            let headers = String::from_utf8_lossy(&bytes[..header_start]);
                            let Some(content_length) = headers.lines().find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            }) else {
                                return;
                            };
                            let Some(body_end) = header_end.checked_add(content_length) else {
                                return;
                            };
                            if bytes.len() >= body_end {
                                break body_end;
                            }
                        }
                        let Ok(count) = stream.read(&mut buffer).await else {
                            return;
                        };
                        if count == 0 {
                            return;
                        }
                        bytes.extend_from_slice(&buffer[..count]);
                    };
                    bytes.truncate(body_end);
                    let request = String::from_utf8_lossy(&bytes).into_owned();
                    let response = if request.contains("tools/call") {
                        let id = mcp::tests::request_rpc_id(&request);
                        if request.contains("vm_get_by_name") {
                            if lookups.fetch_add(1, Ordering::SeqCst) == 0 {
                                lookup_started.notify_one();
                                release_lookup.notified().await;
                            }
                            let body = format!(
                                r#"{{"jsonrpc":"2.0","id":{id},"result":{{"structuredContent":{{"id":"vm-1","name":"dev","status":"RUNNING","address":"192.0.2.20","defaultSSHUsername":"root"}}}}}}"#
                            );
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        } else {
                            let body = format!(
                                r#"{{"jsonrpc":"2.0","id":{id},"result":{{"structuredContent":{{"ok":true}}}}}}"#
                            );
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        }
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_string()
                    };
                    if let Err(error) = stream.write_all(response.as_bytes()).await {
                        tracing::debug!(%error, "fixture client hung up early");
                    }
                });
            }
        });

        let provider = Arc::new(
            provider_for_scope(&format!("http://{address}/mcp"), "k", "acct")
                .with_readiness_check(|_, _, _| Box::pin(async { Ok::<(), anyhow::Error>(()) })),
        );
        let suspend_provider = Arc::clone(&provider);
        let suspend = tokio::spawn(async move { suspend_provider.suspend("dev").await });

        lookup_started.notified().await;
        let (ip, user) = provider
            .resolve_endpoint("dev")
            .await
            .expect("resolve succeeds while the suspend lookup is in flight");
        assert_eq!((ip.as_str(), user.as_str()), ("192.0.2.20", "root"));
        assert!(
            provider.endpoint.lock().unwrap().is_some(),
            "the concurrent resolve cached the endpoint"
        );

        release_lookup.notify_one();
        suspend
            .await
            .expect("suspend task")
            .expect("suspend succeeds");

        assert!(
            provider.endpoint.lock().unwrap().is_none(),
            "suspend must invalidate an endpoint cached by a concurrent resolve"
        );
    }

    #[tokio::test]
    async fn suspend_of_an_already_parked_vm_clears_the_cached_endpoint() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let (endpoint, _server) = mcp::tests::fault_server(|request| {
            let id = mcp::tests::request_rpc_id(request);
            let body = format!(
                r#"{{"jsonrpc":"2.0","id":{id},"result":{{"structuredContent":{{"id":"vm-1","name":"dev","status":"SUSPENDED"}}}}}}"#
            );
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
        })
        .await;
        let provider = provider_for_scope(&endpoint, "k", "acct");
        *provider.endpoint.lock().unwrap() = Some(("192.0.2.10".to_string(), "root".to_string()));

        provider
            .suspend("dev")
            .await
            .expect("suspending an already-parked VM is a no-op");

        assert!(
            provider.endpoint.lock().unwrap().is_none(),
            "a parked VM must not leave a stale endpoint cache"
        );
    }

    #[tokio::test]
    async fn destroy_of_an_already_absent_vm_clears_the_cached_endpoint() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let (endpoint, _server) = mcp::tests::fault_server(|request| {
            let id = mcp::tests::request_rpc_id(request);
            let body = if request.contains("vm_get_by_name") {
                format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"structuredContent":{{"error":"not_found","message":"VM not found"}}}}}}"#
                )
            } else {
                format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"structuredContent":{{"vms":[]}}}}}}"#
                )
            };
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
        })
        .await;
        let provider = provider_for_scope(&endpoint, "k", "acct");
        *provider.endpoint.lock().unwrap() = Some(("192.0.2.10".to_string(), "root".to_string()));

        provider
            .destroy("dev")
            .await
            .expect("destroying an already-absent VM succeeds");

        assert!(
            provider.endpoint.lock().unwrap().is_none(),
            "an absent VM must not leave a stale endpoint cache"
        );
    }

    fn sample_sizes() -> Vec<Machine0Size> {
        // Trimmed from a live machine0 `size_list`.
        parse_size_list(&json!([
            {"size":"small","vcpu":1,"ramGb":1,"diskGb":25,"pricePerHourMicro":13000,"gpu":null},
            {"size":"large","vcpu":2,"ramGb":4,"diskGb":80,"pricePerHourMicro":52000,"gpu":null},
            {"size":"large-nvme","vcpu":2,"ramGb":4,"diskGb":80,"pricePerHourMicro":61000,"gpu":null},
            {"size":"xl","vcpu":4,"ramGb":8,"diskGb":160,"pricePerHourMicro":104000,"gpu":null},
            {"size":"gpu-h100","vcpu":8,"ramGb":64,"diskGb":200,"pricePerHourMicro":825000,"gpu":"h100"}
        ]))
    }

    #[test]
    fn parse_size_list_reads_dims_and_flags() {
        let s = sample_sizes();
        assert_eq!(s.len(), 5);
        let nvme = s.iter().find(|z| z.name == "large-nvme").unwrap();
        assert!(nvme.nvme);
        assert_eq!(nvme.ram_gb, 4);
        assert!(s.iter().find(|z| z.name == "gpu-h100").unwrap().gpu);
        assert!(!s.iter().find(|z| z.name == "large").unwrap().gpu);
    }

    #[test]
    fn parse_size_list_skips_rows_whose_dims_overflow_u32() {
        // THE-3328: `as u32` wrapped 2^32 + 1 to 1, so a bogus row could be
        // ranked by pick_size on a wrapped dimension.
        let over = u64::from(u32::MAX) + 2;
        for field in ["vcpu", "ramGb", "diskGb"] {
            let mut row =
                json!({"size":"bogus","vcpu":4,"ramGb":8,"diskGb":80,"pricePerHourMicro":1});
            row[field] = json!(over);
            let sizes = parse_size_list(&json!({ "sizes": [
                row,
                {"size":"ok","vcpu":2,"ramGb":4,"diskGb":40,"pricePerHourMicro":10}
            ]}));
            let names: Vec<&str> = sizes.iter().map(|s| s.name.as_str()).collect();
            assert_eq!(names, vec!["ok"], "{field} overflow must drop the row");
        }
        // u32::MAX itself still fits.
        let max = parse_size_list(&json!({ "sizes": [
            {"size":"max","vcpu":u32::MAX,"ramGb":1,"diskGb":1}
        ]}));
        assert_eq!(max[0].vcpu, u32::MAX);
    }

    #[test]
    fn pick_size_cheapest_meeting_all_dims() {
        let s = sample_sizes();
        // ≥2 cpu / ≥4 GB ⇒ cheapest is "large" (not the pricier nvme/xl).
        assert_eq!(
            pick_size(
                &s,
                &SizeReq {
                    min_vcpu: 2,
                    min_ram_gb: 4,
                    ..Default::default()
                }
            )
            .as_deref(),
            Some("large")
        );
        // NVMe required ⇒ the nvme variant despite being pricier.
        assert_eq!(
            pick_size(
                &s,
                &SizeReq {
                    nvme: true,
                    ..Default::default()
                }
            )
            .as_deref(),
            Some("large-nvme")
        );
        // GPU required ⇒ the gpu box (and non-gpu asks never get a gpu box).
        assert_eq!(
            pick_size(
                &s,
                &SizeReq {
                    gpu: true,
                    ..Default::default()
                }
            )
            .as_deref(),
            Some("gpu-h100")
        );
        // Big disk ⇒ xl (160 GB) is the cheapest that fits ≥120.
        assert_eq!(
            pick_size(
                &s,
                &SizeReq {
                    min_disk_gb: 120,
                    ..Default::default()
                }
            )
            .as_deref(),
            Some("xl")
        );
        // Unsatisfiable ⇒ None.
        assert_eq!(
            pick_size(
                &s,
                &SizeReq {
                    min_vcpu: 99,
                    ..Default::default()
                }
            ),
            None
        );
        // No constraints, no gpu ⇒ cheapest non-gpu = "small".
        assert_eq!(pick_size(&s, &SizeReq::default()).as_deref(), Some("small"));
    }

    #[test]
    fn parse_vm_extracts_id_status_and_address() {
        let v = json!({
            "id": "uuid-1", "name": "dev", "status": "RUNNING",
            "publicIp": "203.0.113.7", "defaultSSHUsername": "root"
        });
        let vm = parse_vm(&v).unwrap();
        assert_eq!(vm.id, "uuid-1");
        assert_eq!(vm.name, "dev");
        assert!(status_running(&vm.status));
        assert_eq!(vm.address.as_deref(), Some("203.0.113.7"));
        assert_eq!(vm.user.as_deref(), Some("root"));
        // envelope + nested address variants
        let nested = json!({ "machine": { "id": "u2", "state": "running",
            "network": { "ipv4": "198.51.100.9" } } });
        let vm = parse_vm(&nested).unwrap();
        assert_eq!(vm.id, "u2");
        assert_eq!(vm.address.as_deref(), Some("198.51.100.9"));
        // networks array
        let arr = json!({ "id": "u3", "networks": [ { "ip": "192.0.2.5" } ] });
        assert_eq!(
            parse_vm(&arr).unwrap().address.as_deref(),
            Some("192.0.2.5")
        );
        assert!(parse_vm(&json!({})).is_none());
    }

    #[test]
    fn parse_vm_list_names_or_ids() {
        let arr = json!([{ "name": "a" }, { "id": "b" }, { "vm": { "name": "c" } }]);
        assert_eq!(parse_vm_list(&arr).unwrap(), vec!["a", "b", "c"]);
        let env = json!({ "machines": [{ "name": "x" }] });
        assert_eq!(parse_vm_list(&env).unwrap(), vec!["x"]);
    }

    #[test]
    fn parse_vm_list_refuses_unknown_shapes() {
        let cases = [
            json!({}),
            json!(null),
            json!("x"),
            json!({ "data": [{ "name": "a" }] }),
            json!({ "machines": null }),
            json!({ "machines": { "name": "a" } }),
            json!({ "machines": [], "vms": [] }),
        ];

        for response in cases {
            let result = parse_vm_list(&response);
            assert!(result.is_err(), "accepted response shape: {response}");
            let error = result.expect_err("response should have been rejected");
            assert!(
                !error.to_string().contains(&response.to_string()),
                "error exposed response body: {error}"
            );
        }
    }

    #[test]
    fn parse_vm_infos_reads_optional_fields_tolerantly() {
        use crate::provider::SandboxInfo;
        let rows = parse_vm_infos(&json!({ "machines": [
            {
                "name": "tg-full",
                "id": "vm-1",
                "status": "running",
                "size": "small",
                "region": "us-east",
                "created_at": "2026-11-16T10:00:00Z"
            },
            { "vm": { "name": "tg-alt", "state": "suspended", "plan": "large",
                      "location": "eu", "createdAt": 1_700_000_000 } },
            { "name": "tg-ms", "type": "tiny", "created_at": 1_700_000_000_123_i64 },
            { "name": "tg-bare" },
            { "name": "tg-wrong", "id": 7, "status": 3, "size": ["x"],
              "region": { "slug": "eu" }, "created_at": "yesterday" }
        ] }))
        .unwrap();
        let expected_ms = chrono::DateTime::parse_from_rfc3339("2026-11-16T10:00:00Z")
            .unwrap()
            .timestamp_millis();
        assert_eq!(
            rows,
            vec![
                SandboxInfo {
                    id: "tg-full".into(),
                    name: Some("vm-1".into()),
                    state: Some("running".into()),
                    size: Some("small".into()),
                    region: Some("us-east".into()),
                    created_at_ms: Some(expected_ms),
                },
                SandboxInfo {
                    id: "tg-alt".into(),
                    state: Some("suspended".into()),
                    size: Some("large".into()),
                    region: Some("eu".into()),
                    created_at_ms: Some(1_700_000_000_000),
                    ..SandboxInfo::default()
                },
                SandboxInfo {
                    id: "tg-ms".into(),
                    size: Some("tiny".into()),
                    created_at_ms: Some(1_700_000_000_123),
                    ..SandboxInfo::default()
                },
                SandboxInfo::id_only("tg-bare"),
                SandboxInfo::id_only("tg-wrong"),
            ]
        );
        // `parse_vm_list` is the id projection of the same rows.
        assert_eq!(
            parse_vm_list(&json!([{ "name": "a", "status": 1 }, { "id": "b" }])).unwrap(),
            vec!["a", "b"]
        );
    }

    #[test]
    fn parse_vm_infos_keeps_the_strict_refusals() {
        for response in [
            json!({}),
            json!({ "data": [{ "name": "a" }] }),
            json!({ "machines": [], "vms": [] }),
            json!([{ "status": "running" }]),
            json!([{ "name": "" }]),
            json!([{ "name": "a" }, { "name": "a" }]),
        ] {
            let error = parse_vm_infos(&response).expect_err("response should be refused");
            assert!(
                !error.to_string().contains(&response.to_string()),
                "error exposed response body: {error}"
            );
        }
    }

    #[test]
    fn parse_vm_list_refuses_unidentifiable_rows() {
        let result = parse_vm_list(&json!([{ "name": "a" }, { "vmName": "b" }]));
        assert!(matches!(result, Err(error) if error.to_string().contains("element 1")));
        assert!(parse_vm_list(&json!([{ "name": "" }])).is_err());
    }

    #[test]
    fn parse_vm_list_accepts_known_shapes_and_empty() {
        assert_eq!(parse_vm_list(&json!([])).unwrap(), Vec::<String>::new());
        for (response, expected) in [
            (json!({ "machines": [{ "name": "machine" }] }), "machine"),
            (json!({ "vms": [{ "name": "vm" }] }), "vm"),
            (json!({ "items": [{ "name": "item" }] }), "item"),
        ] {
            assert_eq!(
                parse_vm_list(&response).unwrap(),
                vec![expected.to_string()]
            );
        }
        assert_eq!(
            parse_vm_list(&json!({ "machines": [] })).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            parse_vm_list(&json!([{ "vm": { "id": "vm-id" } }])).unwrap(),
            vec!["vm-id"]
        );
        assert_eq!(
            parse_vm_list(&json!([{ "name": "", "id": "fallback-id" }])).unwrap(),
            vec!["fallback-id"]
        );
    }

    #[test]
    fn parse_created_id_ignores_empty_ids() {
        assert_eq!(parse_created_id(&json!({ "id": "" })), None);
        assert_eq!(parse_created_id(&json!({ "id": "   " })), None);
        assert_eq!(parse_created_id(&json!({ "sshKey": { "id": "" } })), None);
        assert_eq!(
            parse_created_id(&json!({ "id": "", "sshKeyId": "sk-9" })).as_deref(),
            Some("sk-9")
        );
    }

    #[test]
    fn parse_image_list_prefers_name() {
        let v = json!({ "images": [
            { "name": "gm-1", "description": "golden" },
            { "id": "img-2" }
        ]});
        let cps = parse_image_list(&v).unwrap();
        assert_eq!(cps.len(), 2);
        assert_eq!(cps[0].id, "gm-1");
        assert_eq!(cps[0].label.as_deref(), Some("golden"));
        assert_eq!(cps[1].id, "img-2");
        assert!(cps[1].label.is_none());
    }

    #[test]
    fn parse_ssh_keys_and_created_id() {
        let list = json!({ "sshKeys": [
            { "id": "k1", "publicKey": "ssh-ed25519 AAA me@host" }
        ]});
        let ks = parse_ssh_key_list(&list).unwrap();
        assert_eq!(ks[0].0, "k1");
        assert!(same_pubkey(&ks[0].1, "ssh-ed25519 AAA other@comment"));
        assert!(!same_pubkey(&ks[0].1, "ssh-ed25519 BBB me@host"));
        assert_eq!(
            parse_created_id(&json!({ "id": "new-key" })).as_deref(),
            Some("new-key")
        );
        assert_eq!(
            parse_created_id(&json!({ "sshKey": { "sshKeyId": "sk-9" } })).as_deref(),
            Some("sk-9")
        );
    }

    #[tokio::test]
    async fn destroy_keeps_local_state_when_the_mcp_endpoint_answers_404() {
        let _state = thegn_core::testenv::IsolatedState::new();
        const PUBKEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIgVgF3FLyN2aHUalBpkk3cMVfTgD+7TrbdfTAcSvLvB thegn";
        // A stateful MCP server answers an expired session with HTTP 404 Not
        // Found; that says nothing about whether the VM still exists.
        let (endpoint, _server) = mcp::tests::fault_server(|_| {
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 15\r\nConnection: close\r\n\r\nsession expired"
                .to_vec()
        })
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let key_path = tmp.path().join("id_ed25519");
        let name = "tg-m0-session";
        let provider = Machine0Provider::new(Machine0Spec {
            endpoint,
            api_key: "k".into(),
            name: name.into(),
            image: String::new(),
            size: String::new(),
            size_req: SizeReq::default(),
            region: String::new(),
            provision_flake: String::new(),
            ssh_user: String::new(),
            key_path: key_path.clone(),
            pubkey: PUBKEY.into(),
            max_instances: 0,
            max_lifetime_secs: 0,
            skip_ready_wait: true,
            account_identity: String::new(),
        });
        let account = thegn_core::managed_ssh::account_label(&key_path);
        thegn_core::managed_ssh::record_authorized("machine0", &account, name, &key_path, PUBKEY)
            .unwrap();
        pending::record_at(
            &crate::vps::registry::dir(),
            &provider.pending_scope(),
            name,
        )
        .unwrap();

        let error = provider
            .destroy(name)
            .await
            .expect_err("a transport 404 must not read as an already-destroyed VM");

        assert!(format!("{error:#}").contains("404"), "{error:#}");
        assert!(
            thegn_core::managed_ssh::read("machine0", &account, name)
                .unwrap()
                .is_some(),
            "SSH custody must survive a refused destroy"
        );
        assert_eq!(
            pending::names_at(&crate::vps::registry::dir(), &provider.pending_scope()).unwrap(),
            vec![name.to_string()]
        );
    }

    #[tokio::test]
    async fn destroy_does_not_treat_json_rpc_method_not_found_as_vm_absence() {
        let _state = thegn_core::testenv::IsolatedState::new();
        const PUBKEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIgVgF3FLyN2aHUalBpkk3cMVfTgD+7TrbdfTAcSvLvB thegn";
        let (endpoint, _server) = mcp::tests::fault_server(|request| {
            let id = mcp::tests::request_rpc_id(request);
            let body = format!(
                r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32601,"message":"Method not found"}}}}"#
            );
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
        })
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let key_path = tmp.path().join("id_ed25519");
        let name = "tg-m0-rpc-error";
        let provider = Machine0Provider::new(Machine0Spec {
            endpoint,
            api_key: "k".into(),
            name: name.into(),
            image: String::new(),
            size: String::new(),
            size_req: SizeReq::default(),
            region: String::new(),
            provision_flake: String::new(),
            ssh_user: String::new(),
            key_path: key_path.clone(),
            pubkey: PUBKEY.into(),
            max_instances: 0,
            max_lifetime_secs: 0,
            skip_ready_wait: true,
            account_identity: String::new(),
        });
        let account = thegn_core::managed_ssh::account_label(&key_path);
        thegn_core::managed_ssh::record_authorized("machine0", &account, name, &key_path, PUBKEY)
            .unwrap();
        pending::record_at(
            &crate::vps::registry::dir(),
            &provider.pending_scope(),
            name,
        )
        .unwrap();

        let error = provider
            .destroy(name)
            .await
            .expect_err("JSON-RPC Method not found is not proof the VM is absent");

        assert!(format!("{error:#}").contains("Method not found"));
        assert!(
            thegn_core::managed_ssh::read("machine0", &account, name)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            pending::names_at(&crate::vps::registry::dir(), &provider.pending_scope()).unwrap(),
            vec![name]
        );
    }

    #[tokio::test]
    async fn destroy_keeps_local_state_when_vm_destroy_transport_is_404() {
        let _state = thegn_core::testenv::IsolatedState::new();
        const PUBKEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIgVgF3FLyN2aHUalBpkk3cMVfTgD+7TrbdfTAcSvLvB thegn";
        let (endpoint, _server) = mcp::tests::fault_server(|request| {
            if request.contains("vm_get_by_name") {
                let id = mcp::tests::request_rpc_id(request);
                let body = format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"structuredContent":{{"id":"vm-1","name":"tg-m0-destroy-404","status":"RUNNING"}}}}}}"#
                );
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .into_bytes()
            } else {
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 15\r\nConnection: close\r\n\r\nsession expired".to_vec()
            }
        })
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let key_path = tmp.path().join("id_ed25519");
        let name = "tg-m0-destroy-404";
        let provider = Machine0Provider::new(Machine0Spec {
            endpoint,
            api_key: "k".into(),
            name: name.into(),
            image: String::new(),
            size: String::new(),
            size_req: SizeReq::default(),
            region: String::new(),
            provision_flake: String::new(),
            ssh_user: String::new(),
            key_path: key_path.clone(),
            pubkey: PUBKEY.into(),
            max_instances: 0,
            max_lifetime_secs: 0,
            skip_ready_wait: true,
            account_identity: String::new(),
        });
        let account = thegn_core::managed_ssh::account_label(&key_path);
        thegn_core::managed_ssh::record_authorized("machine0", &account, name, &key_path, PUBKEY)
            .unwrap();
        pending::record_at(
            &crate::vps::registry::dir(),
            &provider.pending_scope(),
            name,
        )
        .unwrap();

        let error = provider
            .destroy(name)
            .await
            .expect_err("transport 404 after a successful lookup is not VM absence");

        assert!(format!("{error:#}").contains("404"));
        assert!(
            thegn_core::managed_ssh::read("machine0", &account, name)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            pending::names_at(&crate::vps::registry::dir(), &provider.pending_scope()).unwrap(),
            vec![name]
        );
    }

    #[test]
    fn not_found_detection() {
        assert!(!is_not_found(
            "machine0 mcp vm_get_by_name: HTTP 404 Not Found"
        ));
        assert!(is_not_found("machine not found"));
        assert!(!is_not_found("machine0 mcp vm_list: HTTP 500"));
    }

    #[test]
    fn rebuild_script_runs_nixos_rebuild_in_the_named_transient_unit() {
        let script = rebuild_script("/root/thegn-provision/abc#host");
        for expected in [
            "unit=thegn-provision",
            "--unit=\"$unit\"",
            "--wait",
            "--collect",
            "--pipe",
            "</dev/null",
            "switch --flake '/root/thegn-provision/abc#host'",
            "exit 75",
        ] {
            assert!(
                script.contains(expected),
                "missing {expected:?} in {script}"
            );
        }
    }

    #[test]
    fn rebuild_script_quotes_a_hostile_flake_ref() {
        let remote_ref = "x'; touch /tmp/pwned; '";
        let quoted = thegn_core::util::sh_quote(remote_ref);
        let script = rebuild_script(remote_ref);
        assert!(script.contains(&quoted));
        assert_eq!(script.matches("; touch /tmp/pwned;").count(), 1);
        assert!(script.contains(&format!("--flake {quoted} </dev/null")));
    }

    #[test]
    fn stop_script_stops_and_verifies_the_provisioning_unit() {
        let script = stop_script();
        assert!(script.contains("systemctl stop thegn-provision.service"));
        assert!(script.contains("systemctl is-active --quiet thegn-provision.service"));
    }

    #[test]
    fn rebuild_outcome_maps_still_active_missing_tool_and_truncation() {
        assert!(
            rebuild_outcome(
                "flake#host",
                &CappedExec {
                    code: 0,
                    output: String::new(),
                    dropped: 0,
                }
            )
            .is_ok()
        );

        let cases = [
            (75, "", 0, "still active", ""),
            (
                127,
                "systemd-run not found",
                0,
                "systemd-run",
                "systemd-run not found",
            ),
            (1, "boom", 0, "exit 1", "boom"),
            (1, "boom", 5, "truncated: 5 bytes", "boom"),
            (
                255,
                "connection reset",
                0,
                "remote state unknown",
                "connection reset",
            ),
        ];
        for (code, output, dropped, expected_message, expected_output) in cases {
            let error = rebuild_outcome(
                "flake#host",
                &CappedExec {
                    code,
                    output: output.to_string(),
                    dropped,
                },
            )
            .expect_err("nonzero rebuild result must fail");
            let message = error.to_string();
            assert!(message.contains(expected_message), "{message}");
            assert!(message.contains(expected_output), "{message}");
        }
    }

    #[test]
    fn retire_local_state_removes_attestation_and_known_hosts_pin() {
        let root = tempfile::tempdir().unwrap();
        attest::store_in(
            root.path(),
            &attest::Attestation {
                version: 2,
                vm_name: "dev".into(),
                vm_id: "vm-1".into(),
                controller_id: "controller-1".into(),
                provider_authority: "https://app.machine0.io:443".into(),
                flake_identity: "ref:x".into(),
                attested_at: 1,
            },
        )
        .unwrap();
        let known_hosts =
            crate::vps::registry::ensure_known_hosts_dir_at(&root.path().join("vps")).unwrap();
        std::fs::write(known_hosts.join("dev"), b"dev key").unwrap();
        std::fs::write(known_hosts.join("other"), b"other key").unwrap();

        retire_local_state_in(root.path(), &root.path().join("vps"), "dev").unwrap();

        assert!(attest::load_in(root.path(), "dev").is_none());
        assert!(!known_hosts.join("dev").exists());
        assert!(known_hosts.join("other").exists());
    }

    #[test]
    fn local_state_retirement_keeps_pending_create_until_explicit_resolution() {
        let root = tempfile::tempdir().unwrap();
        let registry = root.path().join("vps");
        pending::record_at(&registry, TEST_SCOPE, "dev").unwrap();
        pending::record_at(&registry, TEST_SCOPE, "other").unwrap();

        retire_local_state_in(root.path(), &root.path().join("vps"), "dev").unwrap();

        assert_eq!(
            pending::names_at(&registry, TEST_SCOPE).unwrap(),
            vec!["dev".to_string(), "other".to_string()]
        );
    }

    #[test]
    fn concurrent_creates_with_lost_responses_never_exceed_the_cap() {
        let root = tempfile::tempdir().unwrap();
        let registry = root.path().join("vps");
        let visible = std::sync::Mutex::new(Vec::<String>::new());
        let created = std::sync::atomic::AtomicUsize::new(0);

        // Each thread holds the same OS file lock through admission and record publication.
        // The vendor list stays empty to model eight lost create responses and delayed visibility.
        std::thread::scope(|scope| {
            for index in 0..8 {
                let registry = registry.clone();
                let visible = &visible;
                let created = &created;
                scope.spawn(move || {
                    let lock = crate::vps::registry::open_lock_at(
                        &registry,
                        crate::vps::registry::MACHINE0_CREATE_LOCK,
                    )
                    .unwrap();
                    lock.lock().unwrap();
                    let listed = visible
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    if matches!(
                        admit_create(
                            Ok(listed),
                            pending::names_at(&registry, TEST_SCOPE),
                            &format!("vm-{index}"),
                            3,
                        ),
                        Ok(pending::Admission::Create)
                    ) {
                        pending::record_at(&registry, TEST_SCOPE, &format!("vm-{index}")).unwrap();
                        created.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                });
            }
        });

        assert_eq!(
            created.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "pending reservations must cap lost-response creates at three"
        );
    }

    #[test]
    fn multi_process_admission_worker() {
        let Ok(registry) = std::env::var("THEGN_M0_ADMISSION_WORKER") else {
            return;
        };
        let registry = PathBuf::from(registry);
        let index = std::env::var("THEGN_M0_ADMISSION_INDEX").unwrap();
        let lock = crate::vps::registry::open_lock_at(
            &registry,
            crate::vps::registry::MACHINE0_CREATE_LOCK,
        )
        .unwrap();
        lock.lock().unwrap();
        let admitted = matches!(
            admit_create(
                Ok(vec![]),
                pending::names_at(&registry, TEST_SCOPE),
                &format!("process-{index}"),
                3,
            ),
            Ok(pending::Admission::Create)
        );
        if admitted {
            pending::record_at(&registry, TEST_SCOPE, &format!("process-{index}")).unwrap();
        }
    }

    #[test]
    fn separate_processes_share_the_admission_reservation_lock() {
        let root = tempfile::tempdir().unwrap();
        let executable = std::env::current_exe().unwrap();
        let mut children = Vec::new();
        for index in 0..8 {
            children.push(
                std::process::Command::new(&executable)
                    .arg("multi_process_admission_worker")
                    .env("THEGN_M0_ADMISSION_WORKER", root.path())
                    .env("THEGN_M0_ADMISSION_INDEX", index.to_string())
                    .spawn()
                    .unwrap(),
            );
        }
        for mut child in children {
            assert!(child.wait().unwrap().success());
        }
        assert_eq!(pending::names_at(root.path(), TEST_SCOPE).unwrap().len(), 3);
    }

    #[test]
    fn retire_local_state_keeps_a_vps_record_of_the_same_name() {
        let root = tempfile::tempdir().unwrap();
        let vps = root.path().join("vps");
        crate::vps::registry::write_at(
            &vps,
            &crate::vps::registry::VpsRecord {
                name: "dev".into(),
                provider: "hetzner".into(),
                state: "ready".into(),
                instance_id: "instance-1".into(),
                ip: "192.0.2.1".into(),
                created_at: 1,
                intent_id: None,
                owner: String::new(),
                account: String::new(),
                worktree: String::new(),
            },
        )
        .unwrap();

        retire_local_state_in(root.path(), &root.path().join("vps"), "dev").unwrap();

        assert!(crate::vps::registry::read_at(&vps, "dev").is_some());
    }

    #[tokio::test]
    async fn new_vm_pin_is_cleared_before_ready_wait() {
        let root = tempfile::tempdir().unwrap();
        let known_hosts =
            crate::vps::registry::ensure_known_hosts_dir_at(&root.path().join("vps")).unwrap();
        std::fs::write(known_hosts.join("dev"), b"stale key").unwrap();

        let ready_root = known_hosts.clone();
        after_vm_create(root.path().join("vps"), "dev".to_string(), async move {
            assert!(
                !ready_root.join("dev").exists(),
                "the SSH readiness probe must not see the stale pin"
            );
            Ok(())
        })
        .await
        .unwrap();

        assert!(!known_hosts.join("dev").exists());
    }

    #[tokio::test]
    async fn create_lock_busy_refuses_immediately_with_a_zero_wait() {
        let root = tempfile::tempdir().unwrap();
        let held = crate::vps::registry::open_lock_at(
            root.path(),
            crate::vps::registry::MACHINE0_CREATE_LOCK,
        )
        .unwrap();
        held.try_lock().unwrap();
        let second = crate::vps::registry::open_lock_at(
            root.path(),
            crate::vps::registry::MACHINE0_CREATE_LOCK,
        )
        .unwrap();

        let result = acquire_create_lock(second, std::time::Duration::ZERO).await;
        match result {
            Err(error) => assert!(
                error
                    .to_string()
                    .contains("another thegn process is creating a machine0 VM")
            ),
            Ok(_) => panic!("a held create lock must refuse immediately"),
        }
    }

    #[tokio::test]
    async fn create_lock_is_acquired_once_the_holder_releases() {
        let root = tempfile::tempdir().unwrap();
        let held = crate::vps::registry::open_lock_at(
            root.path(),
            crate::vps::registry::MACHINE0_CREATE_LOCK,
        )
        .unwrap();
        held.try_lock().unwrap();
        drop(held);

        let acquired = acquire_create_lock(
            crate::vps::registry::open_lock_at(
                root.path(),
                crate::vps::registry::MACHINE0_CREATE_LOCK,
            )
            .unwrap(),
            std::time::Duration::ZERO,
        )
        .await
        .unwrap();
        let third = crate::vps::registry::open_lock_at(
            root.path(),
            crate::vps::registry::MACHINE0_CREATE_LOCK,
        )
        .unwrap();
        let result = acquire_create_lock(third, std::time::Duration::ZERO).await;
        assert!(result.is_err(), "the returned file must hold the lock");
        drop(acquired);
    }

    #[test]
    fn strict_inventory_image_list_refuses_unknown_shapes() {
        for response in [
            json!({ "data": [] }),
            json!({ "images": [], "items": [] }),
            json!("x"),
        ] {
            assert!(parse_image_list(&response).is_err(), "{response}");
        }
    }

    #[test]
    fn strict_inventory_image_list_refuses_unidentifiable_and_duplicate_rows() {
        assert!(parse_image_list(&json!([{ "description": "x" }])).is_err());
        assert!(
            parse_image_list(&json!([
                { "name": "a" },
                { "image": { "name": "a" } }
            ]))
            .is_err()
        );
    }

    #[test]
    fn strict_inventory_ssh_key_list_refuses_unknown_shapes_and_bad_rows() {
        assert!(parse_ssh_key_list(&json!({ "data": [] })).is_err());
        assert!(parse_ssh_key_list(&json!([{ "publicKey": "ssh-ed25519 AAA" }])).is_err());
        assert!(
            parse_ssh_key_list(&json!([
                { "id": "k1", "publicKey": "ssh-ed25519 AAA" },
                { "key": { "id": "k1", "publicKey": "ssh-ed25519 BBB" } }
            ]))
            .is_err()
        );
    }

    #[test]
    fn strict_inventory_vm_list_refuses_duplicate_names() {
        assert!(parse_vm_list(&json!([{ "name": "a" }, { "name": "a" }])).is_err());
    }

    #[test]
    fn strict_inventory_accepts_todays_shapes() {
        let expected_image = vec![CheckpointInfo {
            id: "img-a".to_string(),
            label: Some("label".to_string()),
        }];
        for response in [
            json!([{ "name": "img-a", "label": "label" }]),
            json!({ "images": [{ "image": { "name": "img-a", "label": "label" } }] }),
            json!({ "items": [{ "id": "img-a", "label": "label" }] }),
        ] {
            assert_eq!(parse_image_list(&response).unwrap(), expected_image);
        }
        assert!(parse_image_list(&json!([])).unwrap().is_empty());
        assert!(
            parse_image_list(&json!({ "images": [] }))
                .unwrap()
                .is_empty()
        );

        let expected_key = vec![("k1".to_string(), "ssh-ed25519 AAA".to_string())];
        for response in [
            json!([{ "id": "k1", "publicKey": "ssh-ed25519 AAA" }]),
            json!({ "sshKeys": [{ "sshKey": { "id": "k1", "publicKey": "ssh-ed25519 AAA" } }] }),
            json!({ "keys": [{ "key": { "id": "k1", "public_key": "ssh-ed25519 AAA" } }] }),
            json!({ "items": [{ "key": { "id": "k1", "key": "ssh-ed25519 AAA" } }] }),
        ] {
            assert_eq!(parse_ssh_key_list(&response).unwrap(), expected_key);
        }
        assert_eq!(
            parse_ssh_key_list(&json!([
                { "id": "k1", "key": "ssh-ed25519 AAA" }
            ]))
            .unwrap(),
            expected_key
        );
        assert!(parse_ssh_key_list(&json!([])).unwrap().is_empty());
        assert!(
            parse_ssh_key_list(&json!({ "keys": [] }))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            parse_ssh_key_list(&json!([{ "id": "k2" }])).unwrap(),
            vec![("k2".to_string(), String::new())]
        );
    }

    #[test]
    fn vm_for_destroy_refuses_an_unrecognized_shape() {
        for response in [json!({}), json!({ "error": "x" })] {
            let error = vm_for_destroy(&response, "dev").unwrap_err();
            assert!(error.to_string().contains("unrecognized response"));
            assert!(!error.to_string().contains("x"));
        }
    }

    #[test]
    fn vm_for_destroy_treats_plain_text_not_found_as_absent() {
        assert!(
            vm_for_destroy_response(&Value::String("VM not found".into()), "dev")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn vm_for_destroy_only_accepts_explicit_vm_absence_messages() {
        assert!(
            vm_for_destroy_response(&Value::String("VM not found".into()), "dev")
                .unwrap()
                .is_none()
        );
        assert!(vm_for_destroy_response(&Value::String("Method not found".into()), "dev").is_err());
        let business: anyhow::Error =
            mcp::DefiniteRefusal::new("machine0 vm_get_by_name: not_found: VM not found".into())
                .into();
        assert!(names_absent_vm(&business));
    }

    #[test]
    fn vm_for_destroy_refuses_a_vm_without_an_id() {
        let error =
            vm_for_destroy(&json!({ "name": "dev", "status": "RUNNING" }), "dev").unwrap_err();
        assert!(error.to_string().contains("no VM id"));
    }

    #[test]
    fn vm_for_destroy_refuses_a_different_vm_name() {
        let error = vm_for_destroy(&json!({ "id": "u1", "name": "other" }), "dev").unwrap_err();
        assert!(error.to_string().contains("different VM"));
    }

    #[test]
    fn vm_for_destroy_accepts_envelopes_and_a_matching_name() {
        let matching = vm_for_destroy(&json!({ "id": "u1", "name": "dev" }), "dev").unwrap();
        assert_eq!(matching.id, "u1");

        let envelope = vm_for_destroy(
            &json!({ "machine": { "id": "u2", "state": "running" } }),
            "dev",
        )
        .unwrap();
        assert_eq!(envelope.id, "u2");
    }
}
