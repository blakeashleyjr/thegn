//! Per-sandbox VPN/tunnel attachment.
//!
//! thegn attaches a worktree's sandbox to its OWN overlay/tunnel (Tailscale,
//! Headscale, WireGuard, OpenVPN, NetBird, ZeroTier, or a custom tunnel) with
//! its own identity, leaving host networking untouched. It does NOT embed a
//! tunnel datapath: each tunnel daemon runs as a per-worktree **sidecar**
//! container (or, for the host-toolchain backends, a userspace proxy), exactly
//! as the sandbox already shells out to `podman` rather than embedding a
//! container runtime.
//!
//! This module owns provider *knowledge*: given a resolved [`VpnSpec`], build
//! the (pure, testable) [`SidecarPlan`] — image, flags, env, mounts, daemon
//! command, readiness probe — resolve its secrets, and run/probe/tear-down the
//! sidecar. The *wiring* (joining the worktree container to the sidecar's netns
//! via `--network container:<sidecar>`, suppressing `--dns`/`-p`, teardown
//! ordering) lives in `thegn_core::sandbox`, and the host sequences the two.
//!
//! Division of labor mirrors the other svc seams: the pure plan builders are
//! unit-tested here; the subprocess execution is the I/O seam (exercised by
//! `test/smoke.sh`).

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
use thegn_core::config::{VpnDnsMode, VpnMode, VpnProviderKind};
use thegn_core::sandbox::{VpnParams, VpnSpec};
use thegn_core::sandbox_manage::{OWNED_LABEL, owner_label_arg};
use thegn_core::secretref::{BareAs, SecretRef};
use thegn_proc::{End, GroupState, Leader, Limits, Run, Stream};

pub const VPN_PLAN_LABEL: &str = "thegn.vpn.plan";

/// A running sidecar was created from a different resolved tunnel plan.
#[derive(Debug)]
pub struct VpnSidecarDrift {
    pub sidecar: String,
    pub found: Option<String>,
}

impl std::fmt::Display for VpnSidecarDrift {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.found.is_none() {
            write!(
                f,
                "vpn: sidecar {} is running with a different tunnel configuration (provider, credentials, routes or image changed, or an unlabelled pre-upgrade sidecar)",
                self.sidecar
            )?;
        } else {
            write!(
                f,
                "vpn: sidecar {} is running with a different tunnel configuration (provider, credentials, routes or image changed)",
                self.sidecar
            )?;
        }
        write!(
            f,
            "; stop this worktree's sandbox (close the worktree, or remove both the worktree container and {}) so both are recreated with the new configuration",
            self.sidecar
        )
    }
}

impl std::error::Error for VpnSidecarDrift {}

/// How to invoke the container CLI for the sidecar — the same runtime the
/// worktree container uses, so the two share a user namespace and `--network
/// container:` works. The prefix is an argv (e.g. `["podman"]` or
/// `["sudo", "-n", "podman"]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OciRuntime {
    pub prefix: Vec<String>,
}

impl OciRuntime {
    pub fn new(prefix: Vec<String>) -> Self {
        OciRuntime { prefix }
    }
    pub fn podman() -> Self {
        OciRuntime::new(vec!["podman".into()])
    }
    pub fn docker() -> Self {
        OciRuntime::new(vec!["docker".into()])
    }
    /// Full argv for a subcommand: `<prefix> <args...>`.
    fn argv(&self, args: &[&str]) -> Vec<String> {
        let mut v = self.prefix.clone();
        v.extend(args.iter().map(|s| s.to_string()));
        v
    }
}

/// Runtime and immutable container identity for a VPN sidecar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedSidecar {
    pub runtime: OciRuntime,
    pub id: String,
    /// Persisted owner and placement for share operations across restart.
    pub worktree: Option<String>,
    pub placement: Option<String>,
    pub generation: Option<u64>,
}

#[derive(Serialize, Deserialize)]
struct SidecarRecord {
    version: u8,
    container: String,
    prefix: Vec<String>,
    id: String,
    #[serde(default)]
    worktree: Option<String>,
    #[serde(default)]
    generation: Option<u64>,
    #[serde(default)]
    placement: Option<String>,
    /// Ports whose share teardown no runtime verified (THE-330). Sorted,
    /// deduplicated, at most [`MAX_PENDING_TEARDOWN`] entries; cleared only by
    /// a later verified teardown. Absent in older records.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_teardown: Vec<u16>,
}

/// One sidecar record that still holds unverified share teardowns (THE-330).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingTeardownRow {
    pub container: String,
    pub worktree: Option<String>,
    pub ports: Vec<u16>,
}

/// Most share ports one sidecar record retains as pending teardown.
pub const MAX_PENDING_TEARDOWN: usize = 16;

/// Most sidecar records one listing reads.
pub const MAX_LISTED_SIDECAR_RECORDS: usize = 256;

/// A sidecar record was written for a different worktree than the caller.
#[derive(Debug)]
pub struct SidecarWorktreeMismatch {
    pub expected: String,
    pub found: String,
}

impl std::fmt::Display for SidecarWorktreeMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "vpn: sidecar belongs to {} (caller worktree is {})",
            self.found, self.expected
        )
    }
}

impl std::error::Error for SidecarWorktreeMismatch {}

/// A sidecar record is older than the generation already observed for it.
#[derive(Debug)]
pub struct SidecarGenerationStale {
    pub found: u64,
    pub stored: u64,
}

impl std::fmt::Display for SidecarGenerationStale {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "vpn: stale sidecar generation {} (stored generation is {})",
            self.found, self.stored
        )
    }
}

impl std::error::Error for SidecarGenerationStale {}

/// What the provider produced — consumed by `thegn_core::sandbox` to splice
/// the tunnel into the worktree sandbox. Fields compose: a userspace sidecar
/// yields both a `join_netns` and a `proxy`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Attachment {
    /// Worktree OCI container should be created with
    /// `--network container:<this>`.
    pub join_netns: Option<String>,
    /// Worktree process should be pointed at this proxy via `ALL_PROXY` etc.
    pub proxy: Option<Proxy>,
    /// bwrap/systemd should join this host-prepared netns path.
    pub host_netns: Option<String>,
}

/// A SOCKS5/HTTP proxy endpoint a userspace tunnel exposes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proxy {
    pub all_proxy: String,
    pub no_proxy: Vec<String>,
}

impl Proxy {
    /// `export` lines for `wrap_script` injection. Sorted for determinism.
    pub fn env_exports(&self) -> Vec<(String, String)> {
        let no = self.no_proxy.join(",");
        vec![
            ("ALL_PROXY".into(), self.all_proxy.clone()),
            ("all_proxy".into(), self.all_proxy.clone()),
            ("HTTP_PROXY".into(), self.all_proxy.clone()),
            ("HTTPS_PROXY".into(), self.all_proxy.clone()),
            ("NO_PROXY".into(), no.clone()),
            ("no_proxy".into(), no),
        ]
    }
}

/// DNS the sandbox should use inside the tunnel.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DnsConfig {
    /// Resolver to inject (e.g. Tailscale MagicDNS `100.100.100.100`). `None`
    /// means "the overlay's pushed resolver / the sidecar's resolv.conf governs".
    pub nameserver: Option<String>,
    pub search: Vec<String>,
}

/// Capability/device requirements a tunnel imposes — surfaced so the sandbox can
/// reconcile them with the hardening profile. In `sidecar` mode the NET_ADMIN/
/// TUN burden lands on the **sidecar**, leaving the worktree's caps untouched.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Requirements {
    pub worktree_needs_net_admin: bool,
    pub worktree_needs_tun: bool,
    pub sidecar_needs_net_admin: bool,
    pub sidecar_needs_tun: bool,
}

/// How to decide a readiness probe succeeded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadyWhen {
    /// The probe command exits 0.
    ExitZero,
    /// The probe's stdout contains this substring.
    StdoutContains(String),
}

/// A readiness probe `exec`'d inside the sidecar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadyProbe {
    pub argv: Vec<String>,
    pub when: ReadyWhen,
}

/// A file the provider needs materialized on the host (0600) and bind-mounted
/// into the sidecar — e.g. a wg `.conf` resolved from an inline secrets-ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidecarFile {
    pub contents: String,
    /// Destination path inside the sidecar.
    pub dest: String,
}

/// A pure, fully-resolved plan for the sidecar container. Built from a
/// `VpnSpec` (with secrets already dereferenced); executed by `run_sidecar`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidecarPlan {
    pub container: String,
    pub image: String,
    /// `run -d` flags emitted between `--name <container>` and the image
    /// (caps, devices, sysctls, hostname).
    pub run_flags: Vec<String>,
    /// `-e KEY=VAL` environment (secrets already resolved).
    pub env: Vec<(String, String)>,
    /// Read-only bind mounts: `(host_path, dest_path)`.
    pub mounts: Vec<(String, String)>,
    /// Files to materialize on the host before run and bind-mount in.
    pub files: Vec<SidecarFile>,
    /// Command/args after the image (the daemon). Empty = image default entrypoint.
    pub command: Vec<String>,
    pub ready: ReadyProbe,
    /// Whether the worktree must use a proxy (userspace mode) and at what address.
    pub proxy: Option<Proxy>,
}

/// Fingerprint the complete resolved sidecar plan without exposing its values.
pub(crate) fn plan_fingerprint(plan: &SidecarPlan) -> String {
    let mut hash = Sha256::new();
    hash.update(b"thegn/vpn-sidecar-plan/v1\0");
    hash_plan_field(&mut hash, "image", plan.image.as_bytes());
    for flag in &plan.run_flags {
        hash_plan_field(&mut hash, "run-flag", flag.as_bytes());
    }
    for (key, value) in &plan.env {
        hash_plan_field(&mut hash, "env-key", key.as_bytes());
        hash_plan_field(&mut hash, "env-value", value.as_bytes());
    }
    for (host, dest) in &plan.mounts {
        hash_plan_field(&mut hash, "mount-host", host.as_bytes());
        hash_plan_field(&mut hash, "mount-dest", dest.as_bytes());
    }
    for file in &plan.files {
        hash_plan_field(&mut hash, "file-dest", file.dest.as_bytes());
        hash_plan_field(&mut hash, "file-contents", file.contents.as_bytes());
    }
    for arg in &plan.command {
        hash_plan_field(&mut hash, "command-arg", arg.as_bytes());
    }
    for arg in &plan.ready.argv {
        hash_plan_field(&mut hash, "ready-argv", arg.as_bytes());
    }
    match &plan.ready.when {
        ReadyWhen::ExitZero => hash_plan_field(&mut hash, "ready-when", b"exit-zero"),
        ReadyWhen::StdoutContains(text) => {
            hash_plan_field(&mut hash, "ready-when", b"stdout-contains");
            hash_plan_field(&mut hash, "ready-stdout-contains", text.as_bytes());
        }
    }
    match &plan.proxy {
        Some(proxy) => {
            hash_plan_field(&mut hash, "proxy", b"some");
            hash_plan_field(&mut hash, "proxy-all", proxy.all_proxy.as_bytes());
            for entry in &proxy.no_proxy {
                hash_plan_field(&mut hash, "proxy-no", entry.as_bytes());
            }
        }
        None => hash_plan_field(&mut hash, "proxy", b"none"),
    }
    let digest = hash.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        write!(&mut hex, "{byte:02x}").expect("writing to String cannot fail");
    }
    hex
}

fn hash_plan_field(hash: &mut Sha256, name: &str, value: &[u8]) {
    hash.update((name.len() as u64).to_be_bytes());
    hash.update(name.as_bytes());
    hash.update((value.len() as u64).to_be_bytes());
    hash.update(value);
}

/// The internal VPN dispatcher. One built-in impl ([`BuiltinProvider`])
/// dispatches on the resolved provider kind; adding providers is core/service
/// work.
///
/// Methods are synchronous (blocking subprocess work, like
/// `thegn_core::sandbox::ensure`); the host runs them off the event loop on a
/// blocking thread, the same place sandbox bring-up already lives.
pub trait VpnProvider: Send + Sync {
    /// Stable id for logging/bookkeeping.
    fn kind(&self) -> &'static str;
    /// Capability/device requirements (available before bring-up).
    fn requirements(&self) -> Requirements;
    /// DNS the sandbox should use.
    fn dns(&self) -> DnsConfig;
    /// Build the (secrets-resolved) sidecar plan. Errors if a required secret
    /// (auth key, config) can't be resolved. Reads env/files.
    fn sidecar_plan(&self, container: &str) -> Result<SidecarPlan>;
    /// Bring the tunnel up and return the attachment the sandbox splices in.
    fn up(&self, rt: &OciRuntime, container: &str) -> Result<Attachment>;
    /// Bring the tunnel up while binding its record to the owning worktree.
    /// Implementations without sidecar records inherit the compatibility path.
    fn up_for_worktree(
        &self,
        rt: &OciRuntime,
        container: &str,
        worktree: &Path,
        placement: &str,
    ) -> Result<Attachment> {
        let _ = (worktree, placement);
        self.up(rt, container)
    }
    /// Block until ready or `timeout` elapses.
    fn ready(&self, rt: &OciRuntime, container: &str, timeout: Duration) -> Result<()>;
    /// Run a configured custom teardown hook or de-register an ephemeral node;
    /// then the sidecar is `rm -f`'d by `thegn_core::sandbox::teardown`.
    /// Best-effort.
    fn down(&self, rt: &OciRuntime, container: &str) -> Result<()>;
}

/// Pick the provider implementation for a resolved [`VpnSpec`]. Returns the
/// concrete [`BuiltinProvider`] (the `async fn` methods make the trait not
/// dyn-compatible without an `async_trait` shim; a concrete return keeps the
/// seam zero-cost while [`VpnProvider`] documents the contract).
pub fn for_provider(spec: &VpnSpec) -> BuiltinProvider<'_> {
    BuiltinProvider { spec }
}

/// The single built-in provider; dispatches on `spec.params`.
pub struct BuiltinProvider<'a> {
    spec: &'a VpnSpec,
}

impl VpnProvider for BuiltinProvider<'_> {
    fn kind(&self) -> &'static str {
        match self.spec.provider {
            VpnProviderKind::None => "none",
            VpnProviderKind::Tailscale => "tailscale",
            VpnProviderKind::Headscale => "headscale",
            VpnProviderKind::Wireguard => "wireguard",
            VpnProviderKind::Openvpn => "openvpn",
            VpnProviderKind::Netbird => "netbird",
            VpnProviderKind::Zerotier => "zerotier",
            VpnProviderKind::Custom => "custom",
        }
    }

    fn requirements(&self) -> Requirements {
        requirements_for(self.spec)
    }

    fn dns(&self) -> DnsConfig {
        dns_for(self.spec)
    }

    fn sidecar_plan(&self, container: &str) -> Result<SidecarPlan> {
        plan_for(self.spec, container)
    }

    fn up(&self, rt: &OciRuntime, container: &str) -> Result<Attachment> {
        self.up_for_worktree(
            rt,
            container,
            &std::env::current_dir().context("vpn: read the sidecar worktree")?,
            "local",
        )
    }

    fn up_for_worktree(
        &self,
        rt: &OciRuntime,
        container: &str,
        worktree: &Path,
        placement: &str,
    ) -> Result<Attachment> {
        let plan = self.sidecar_plan(container)?;
        run_sidecar(rt, &plan)?;
        // Fail closed if identity cannot be recorded. The host launch path
        // rolls back failed up calls.
        if let Err(error) = record_sidecar_for_worktree(rt, container, worktree, placement) {
            // Record creation can fail after the runtime started the sidecar.
            // Only run the hook after resolving its immutable id, so rollback
            // cannot affect a same-named container in another runtime.
            if let Ok(id) = sidecar_container_id(rt, container) {
                run_down_hook(self.spec, rt, container, &id);
            }
            cleanup_staged(container);
            return Err(error).context("vpn: record the sidecar runtime");
        }
        Ok(Attachment {
            join_netns: matches!(self.spec.mode, VpnMode::Sidecar | VpnMode::Proxy)
                .then(|| container.to_string()),
            proxy: plan.proxy.clone(),
            host_netns: None,
        })
    }

    fn ready(&self, rt: &OciRuntime, container: &str, timeout: Duration) -> Result<()> {
        let plan = self.sidecar_plan(container)?;
        poll_ready(rt, container, &plan.ready, timeout)
    }

    fn down(&self, rt: &OciRuntime, container: &str) -> Result<()> {
        // Execute only against the recorded runtime and immutable container.
        // This also prevents wrapper runtimes (e.g. docker -> podman) from
        // running the hook twice against the same sidecar.
        if let Ok(recorded) = recorded_sidecar(container)
            && recorded.runtime.prefix == rt.prefix
            && sidecar_container_id(rt, container).is_ok_and(|id| id == recorded.id)
        {
            run_down_hook(self.spec, rt, container, &recorded.id);
        }
        remove_sidecar_record(rt, container);
        // Secret material must not outlive the tunnel it was minted for.
        cleanup_staged(container);
        Ok(())
    }
}

fn run_down_hook(spec: &VpnSpec, rt: &OciRuntime, container: &str, id: &str) {
    if let Some(argv) = deregister_argv(spec, container) {
        let _ = exec_in(rt, id, &argv); // best-effort during teardown
    }
}

/// Inspect and persist the exact runtime and immutable id for a started sidecar.
#[cfg(test)]
fn record_sidecar(rt: &OciRuntime, container: &str) -> Result<RecordedSidecar> {
    let worktree = std::env::current_dir().context("vpn: read the sidecar worktree")?;
    record_sidecar_for_worktree(rt, container, &worktree, "local")
}

fn record_sidecar_for_worktree(
    rt: &OciRuntime,
    container: &str,
    worktree: &Path,
    placement: &str,
) -> Result<RecordedSidecar> {
    validate_container_name(container)?;
    if rt.prefix.is_empty() {
        bail!("vpn: sidecar {container} has no runtime prefix to record");
    }
    let id = sidecar_container_id(rt, container)?;
    let worktree = std::fs::canonicalize(worktree)
        .or_else(|_| std::path::absolute(worktree))
        .with_context(|| format!("vpn: resolve sidecar worktree {}", worktree.display()))?
        .to_string_lossy()
        .into_owned();
    if placement != "local" && placement.trim().is_empty() {
        bail!("vpn: sidecar {container} has an empty placement");
    }
    let dir = sidecar_record_dir()?;
    let _lock = lock_sidecar_record(&dir, container)?;
    let previous = read_sidecar_record(container).ok();
    let previous_generation = previous.as_ref().and_then(|record| record.generation);
    let generation = previous_generation
        .map(|generation| {
            generation
                .checked_add(1)
                .context("vpn: sidecar record generation exhausted")
        })
        .transpose()?
        .unwrap_or(1);
    let record = SidecarRecord {
        version: 1,
        container: container.to_string(),
        prefix: rt.prefix.clone(),
        id: id.clone(),
        worktree: Some(worktree.clone()),
        generation: Some(generation),
        placement: Some(placement.into()),
        pending_teardown: carried_pending_teardown(previous.as_ref(), &id),
    };
    write_sidecar_record(container, &record)?;
    Ok(RecordedSidecar {
        runtime: rt.clone(),
        id,
        worktree: Some(worktree),
        placement: Some(placement.into()),
        generation: Some(generation),
    })
}

/// Pending teardowns survive a reused sidecar (same container id) and are
/// dropped with a replaced one, whose ingress state is new.
fn carried_pending_teardown(previous: Option<&SidecarRecord>, id: &str) -> Vec<u16> {
    match previous {
        Some(record) if record.id == id && valid_pending_teardown(&record.pending_teardown) => {
            record.pending_teardown.clone()
        }
        _ => Vec::new(),
    }
}

/// Test fixture: write a podman sidecar record bound to `worktree`.
#[cfg(test)]
pub(crate) fn write_sidecar_record_for_test(
    container: &str,
    worktree: &Path,
    id: &str,
    generation: u64,
    pending_teardown: Vec<u16>,
) -> Result<()> {
    let worktree = canonical_caller_worktree(worktree)?
        .to_string_lossy()
        .into_owned();
    write_sidecar_record(
        container,
        &SidecarRecord {
            version: 1,
            container: container.to_string(),
            prefix: vec!["podman".into()],
            id: id.to_string(),
            worktree: Some(worktree),
            generation: Some(generation),
            placement: Some("local".into()),
            pending_teardown,
        },
    )
}

/// Serialize read-modify-write of one sidecar record across processes. The
/// lock is held until the returned file drops. The lock file is never
/// removed, because removing a held flock file breaks the exclusion.
fn lock_sidecar_record(
    dir: &thegn_core::fsperm::PrivateDir,
    container: &str,
) -> Result<std::fs::File> {
    let file = dir
        .open_or_create_regular_nofollow(&format!("{container}.lock"))
        .with_context(|| format!("vpn: open runtime record lock for sidecar {container}"))?;
    file.lock()
        .with_context(|| format!("vpn: lock runtime record for sidecar {container}"))?;
    Ok(file)
}

fn write_sidecar_record(container: &str, record: &SidecarRecord) -> Result<()> {
    let bytes = serde_json::to_vec(record).context("vpn: encode sidecar runtime record")?;
    if bytes.len() > SIDECAR_RECORD_MAX_BYTES {
        bail!("vpn: sidecar runtime record for {container} exceeds the size limit");
    }
    sidecar_record_dir()?
        .write_owner_only_atomic(&sidecar_record_name(container), &bytes)
        .map(|_| ())
        .context("vpn: write sidecar runtime record")
}

/// Record that a share teardown of `port` was not verified, in the sidecar
/// record bound to `worktree`. Idempotent; the record's generation is kept.
/// Refuses once [`MAX_PENDING_TEARDOWN`] ports are already pending.
pub fn mark_teardown_pending(container: &str, worktree: &Path, port: u16) -> Result<()> {
    update_pending_teardown(container, worktree, |pending| {
        match pending.binary_search(&port) {
            Ok(_) => Ok(false),
            Err(_) if pending.len() >= MAX_PENDING_TEARDOWN => bail!(
                "vpn: sidecar {container} already has {MAX_PENDING_TEARDOWN} pending share teardowns (the cap); port {port} was not recorded"
            ),
            Err(index) => {
                pending.insert(index, port);
                Ok(true)
            }
        }
    })
}

/// Drop `port` from the pending teardowns after a verified teardown. A port
/// that is not pending leaves the record untouched.
pub fn clear_teardown_pending(container: &str, worktree: &Path, port: u16) -> Result<()> {
    update_pending_teardown(container, worktree, |pending| {
        match pending.binary_search(&port) {
            Ok(index) => {
                pending.remove(index);
                Ok(true)
            }
            Err(_) => Ok(false),
        }
    })
}

/// Generation-fenced pending state for a share operation.
pub fn mark_share_teardown_pending(
    container: &str,
    worktree: &Path,
    expected: &RecordedSidecar,
    port: u16,
) -> Result<()> {
    update_pending_teardown_checked(container, worktree, Some(expected), |pending| match pending
        .binary_search(&port)
    {
        Ok(_) => Ok(false),
        Err(_) if pending.len() >= MAX_PENDING_TEARDOWN => bail!(
            "vpn: sidecar {container} already has {MAX_PENDING_TEARDOWN} pending share teardowns (the cap); port {port} was not recorded"
        ),
        Err(index) => {
            pending.insert(index, port);
            Ok(true)
        }
    })
}

pub fn clear_share_teardown_pending(
    container: &str,
    worktree: &Path,
    expected: &RecordedSidecar,
    port: u16,
) -> Result<()> {
    update_pending_teardown_checked(container, worktree, Some(expected), |pending| match pending
        .binary_search(&port)
    {
        Ok(index) => {
            pending.remove(index);
            Ok(true)
        }
        Err(_) => Ok(false),
    })
}

/// Ports whose share teardown is still unverified for `container`.
pub fn pending_teardowns(container: &str) -> Result<Vec<u16>> {
    Ok(read_validated_sidecar_record(container, None, None)?.pending_teardown)
}

/// Like [`pending_teardowns`], but a container with no sidecar record has nothing pending.
pub fn pending_teardowns_if_recorded(container: &str) -> Result<Vec<u16>> {
    validate_container_name(container)?;
    if read_sidecar_record_if_present(container)?.is_none() {
        return Ok(Vec::new());
    }
    pending_teardowns(container)
}

/// Every recorded sidecar with pending share teardowns, sorted by container,
/// plus one message per record that could not be read. A missing record
/// directory is empty. Never edits or removes a record and takes no lock; the
/// only possible write is the one-time migration from a legacy relative state
/// root.
pub fn pending_teardown_rows() -> Result<(Vec<PendingTeardownRow>, Vec<String>)> {
    let path = state_root_path()?.join("vpn-runtime");
    let read_dir = match std::fs::read_dir(&path) {
        Ok(read_dir) => read_dir,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), Vec::new()));
        }
        Err(error) => return Err(error).with_context(|| format!("vpn: read {path:?}")),
    };
    let mut entries = read_dir
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.retain(|name| name.ends_with(".json"));
    entries.sort_unstable();

    let truncated = entries.len() > MAX_LISTED_SIDECAR_RECORDS;
    entries.truncate(MAX_LISTED_SIDECAR_RECORDS);

    let mut rows = Vec::new();
    let mut errors = Vec::new();
    for entry in entries {
        let name = entry.strip_suffix(".json").unwrap_or_default();
        if let Err(error) = validate_container_name(name) {
            errors.push(format!("{name}: {error:#}"));
            continue;
        }
        match read_validated_sidecar_record(name, None, None) {
            Ok(record) if !record.pending_teardown.is_empty() => {
                rows.push(PendingTeardownRow {
                    container: record.container,
                    worktree: record.worktree,
                    ports: record.pending_teardown,
                });
            }
            Ok(_) => {}
            Err(error) => errors.push(format!("{name}: {error:#}")),
        }
    }
    if truncated {
        errors.push(format!(
            "more than {MAX_LISTED_SIDECAR_RECORDS} sidecar records; listing truncated"
        ));
    }
    rows.sort_unstable_by(|left, right| left.container.cmp(&right.container));
    Ok((rows, errors))
}

fn update_pending_teardown(
    container: &str,
    worktree: &Path,
    update: impl FnOnce(&mut Vec<u16>) -> Result<bool>,
) -> Result<()> {
    update_pending_teardown_checked(container, worktree, None, update)
}

fn update_pending_teardown_checked(
    container: &str,
    worktree: &Path,
    expected: Option<&RecordedSidecar>,
    update: impl FnOnce(&mut Vec<u16>) -> Result<bool>,
) -> Result<()> {
    let caller = canonical_caller_worktree(worktree)?;
    let _lock = match sidecar_record_dir_existing()? {
        Some(dir) => Some(lock_sidecar_record(&dir, container)?),
        None => None,
    };
    let mut record = read_validated_sidecar_record(container, Some(&caller), None)?;
    if let Some(expected) = expected {
        let current = RecordedSidecar {
            runtime: OciRuntime::new(record.prefix.clone()),
            id: record.id.clone(),
            worktree: record.worktree.clone(),
            placement: record.placement.clone(),
            generation: record.generation,
        };
        if current != *expected {
            bail!("vpn: refusing to update pending share teardown for a changed sidecar identity");
        }
    }
    if update(&mut record.pending_teardown)? {
        write_sidecar_record(container, &record)?;
    }
    Ok(())
}

fn canonical_caller_worktree(worktree: &Path) -> Result<PathBuf> {
    std::fs::canonicalize(worktree)
        .or_else(|_| std::path::absolute(worktree))
        .with_context(|| format!("vpn: resolve caller worktree {}", worktree.display()))
}

/// Read a bounded, no-follow sidecar runtime record and validate every field.
pub fn recorded_sidecar(container: &str) -> Result<RecordedSidecar> {
    recorded_sidecar_with_context(container, None, None)
}

/// Read a sidecar record and bind it to the caller's worktree. `generation`
/// lets a caller fence a previously captured record against a newer write.
pub fn recorded_sidecar_for_worktree(
    container: &str,
    worktree: &Path,
    generation: Option<u64>,
) -> Result<RecordedSidecar> {
    let caller = canonical_caller_worktree(worktree)?;
    recorded_sidecar_with_context(container, Some(&caller), generation)
}

/// Require a complete owner, placement and generation record for share access.
pub fn recorded_sidecar_for_share(container: &str, worktree: &Path) -> Result<RecordedSidecar> {
    let recorded = recorded_sidecar_for_worktree(container, worktree, None)?;
    if recorded.worktree.is_none() || recorded.placement.is_none() || recorded.generation.is_none()
    {
        bail!(
            "vpn: sidecar {container} record lacks share placement/generation identity; restart the worktree sandbox"
        );
    }
    Ok(recorded)
}

/// Re-read persistent identity and inspect the target immediately before a
/// share command, fencing stale generations and same-name runtime targets.
pub fn attest_sidecar_for_share(
    container: &str,
    worktree: &Path,
    expected: &RecordedSidecar,
) -> Result<()> {
    let current = recorded_sidecar_for_share(container, worktree)?;
    if current != *expected {
        bail!(
            "vpn: sidecar identity changed during share operation (generation/runtime/placement mismatch)"
        );
    }
    let observed_id = sidecar_container_id(&current.runtime, container)
        .context("vpn: could not attest the recorded share sidecar")?;
    if observed_id != current.id {
        bail!("vpn: share sidecar target does not match the recorded immutable container id");
    }
    Ok(())
}

fn recorded_sidecar_with_context(
    container: &str,
    caller_worktree: Option<&Path>,
    expected_generation: Option<u64>,
) -> Result<RecordedSidecar> {
    let parsed = read_validated_sidecar_record(container, caller_worktree, expected_generation)?;
    Ok(RecordedSidecar {
        runtime: OciRuntime::new(parsed.prefix),
        id: parsed.id,
        worktree: parsed.worktree,
        placement: parsed.placement,
        generation: parsed.generation,
    })
}

fn read_validated_sidecar_record(
    container: &str,
    caller_worktree: Option<&Path>,
    expected_generation: Option<u64>,
) -> Result<SidecarRecord> {
    validate_container_name(container)?;
    let parsed = read_sidecar_record(container)?;
    if parsed.version != 1
        || parsed.container != container
        || parsed.prefix.is_empty()
        || !valid_container_id(&parsed.id)
        || !valid_sidecar_record_metadata(&parsed)
    {
        bail!("vpn: malformed runtime record for sidecar {container}");
    }
    validate_sidecar_record_context(&parsed, caller_worktree, expected_generation)?;
    Ok(parsed)
}

fn read_sidecar_record(container: &str) -> Result<SidecarRecord> {
    read_sidecar_record_if_present(container)?.ok_or_else(|| {
        anyhow::anyhow!(
            "vpn: no recorded runtime for VPN sidecar {container}; restart this worktree's sandbox so thegn records which runtime started it"
        )
    })
}

fn read_sidecar_record_if_present(container: &str) -> Result<Option<SidecarRecord>> {
    let name = sidecar_record_name(container);
    let dir = match sidecar_record_dir_existing()? {
        Some(dir) => dir,
        None => return Ok(None),
    };
    let file = match dir.open_regular_nofollow(&name) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("vpn: read runtime record for sidecar {container}"));
        }
    };
    let mut bytes = Vec::new();
    file.take(SIDECAR_RECORD_MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("vpn: read runtime record for sidecar {container}"))?;
    if bytes.len() > SIDECAR_RECORD_MAX_BYTES {
        bail!("vpn: malformed runtime record for sidecar {container}");
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .with_context(|| format!("vpn: malformed runtime record for sidecar {container}"))
}

fn valid_sidecar_record_metadata(record: &SidecarRecord) -> bool {
    let bound = match (&record.worktree, record.generation, &record.placement) {
        (None, None, None) => true,
        (Some(worktree), Some(generation), Some(placement)) => {
            !worktree.is_empty()
                && generation > 0
                && (placement == "local" || !placement.trim().is_empty())
        }
        _ => false,
    };
    bound && valid_pending_teardown(&record.pending_teardown)
}

/// Strictly ascending (so sorted and duplicate-free) and within the cap.
fn valid_pending_teardown(pending: &[u16]) -> bool {
    pending.len() <= MAX_PENDING_TEARDOWN && pending.windows(2).all(|pair| pair[0] < pair[1])
}

fn validate_sidecar_record_context(
    record: &SidecarRecord,
    caller_worktree: Option<&Path>,
    expected_generation: Option<u64>,
) -> Result<()> {
    if let (Some(found), Some(expected)) = (&record.worktree, caller_worktree) {
        let expected = expected.to_string_lossy();
        if found != expected.as_ref() {
            return Err(anyhow::Error::new(SidecarWorktreeMismatch {
                expected: expected.into_owned(),
                found: found.clone(),
            }));
        }
    }
    let Some(generation) = record.generation else {
        return Ok(());
    };
    if let Some(expected) = expected_generation
        && generation < expected
    {
        return Err(anyhow::Error::new(SidecarGenerationStale {
            found: generation,
            stored: expected,
        }));
    }
    Ok(())
}

fn sidecar_container_id(rt: &OciRuntime, container: &str) -> Result<String> {
    let argv = rt.argv(&["inspect", "-f", "{{.Id}}", container]);
    let id = match run_bounded(&argv, INSPECT_TIMEOUT, 128, STDERR_CAPTURE_CAP) {
        Ok(out) if out.success => out.stdout.trim().to_string(),
        _ => String::new(),
    };
    if !valid_container_id(&id) {
        bail!("vpn: sidecar {container} has no readable container id");
    }
    Ok(id)
}

fn valid_container_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn remove_sidecar_record(rt: &OciRuntime, container: &str) {
    let result = (|| -> Result<()> {
        validate_container_name(container)?;
        let Some(dir) = sidecar_record_dir_existing()? else {
            return Ok(());
        };
        let _lock = lock_sidecar_record(&dir, container)?;
        let name = sidecar_record_name(container);
        if let Ok(recorded) = recorded_sidecar(container)
            && recorded.runtime.prefix != rt.prefix
        {
            return Ok(());
        }
        dir.remove_file(&name)
            .with_context(|| format!("vpn: remove runtime record for sidecar {container}"))?;
        Ok(())
    })();
    if let Err(error) = result {
        tracing::debug!(target: "thegn::vpn", %error, "could not remove VPN sidecar runtime record");
    }
}

fn sidecar_record_dir() -> Result<thegn_core::fsperm::PrivateDir> {
    let root = state_root()?;
    thegn_core::fsperm::ensure_private_dir_beneath(&root, Path::new("vpn-runtime"))
        .context("vpn: open private sidecar runtime directory")
}

fn sidecar_record_dir_existing() -> Result<Option<thegn_core::fsperm::PrivateDir>> {
    let path = state_root_path()?.join("vpn-runtime");
    match thegn_core::fsperm::open_private_dir(&path) {
        Ok(dir) => Ok(Some(dir)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("vpn: open private sidecar runtime directory"),
    }
}

fn sidecar_record_name(container: &str) -> String {
    format!("{container}.json")
}

const SIDECAR_RECORD_MAX_BYTES: usize = 4 * 1024;

// ── pure builders (unit-tested) ──────────────────────────────────────────────

/// Default sidecar image per provider (overridable via `[sandbox.vpn]
/// sidecar_image` or the custom sub-table's `image`).
fn default_image(spec: &VpnSpec) -> Option<String> {
    if let Some(img) = &spec.sidecar_image {
        return Some(img.clone());
    }
    let img = match &spec.params {
        VpnParams::Tailscale(_) => "docker.io/tailscale/tailscale:stable",
        VpnParams::Wireguard(_) => "docker.io/linuxserver/wireguard:latest",
        VpnParams::Openvpn(_) => "docker.io/dperson/openvpn-client:latest",
        VpnParams::Netbird(_) => "docker.io/netbirdio/netbird:latest",
        VpnParams::Zerotier(_) => "docker.io/zyclonite/zerotier:latest",
        VpnParams::Custom(c) => {
            return (!c.image.trim().is_empty()).then(|| c.image.trim().to_string());
        }
    };
    Some(img.to_string())
}

/// Whether this provider/mode runs the tunnel transparently (TUN) vs userspace
/// (a SOCKS5/HTTP proxy the worktree opts into). Only Tailscale/NetBird have a
/// first-class userspace mode; everything else is TUN.
fn is_userspace(spec: &VpnSpec) -> bool {
    matches!(spec.mode, VpnMode::Proxy)
        && matches!(
            &spec.params,
            VpnParams::Tailscale(_) | VpnParams::Netbird(_)
        )
}

fn requirements_for(spec: &VpnSpec) -> Requirements {
    // TUN/NET_ADMIN burden, before deciding which container carries it.
    let needs_tun = !is_userspace(spec)
        && !matches!(&spec.params, VpnParams::Zerotier(_) | VpnParams::Custom(_));
    let needs_net_admin = needs_tun || matches!(&spec.params, VpnParams::Zerotier(_));
    match spec.mode {
        // Sidecar/proxy: the burden is on the sidecar; the worktree stays clean.
        VpnMode::Sidecar | VpnMode::Proxy => Requirements {
            worktree_needs_net_admin: false,
            worktree_needs_tun: false,
            sidecar_needs_net_admin: needs_net_admin,
            sidecar_needs_tun: needs_tun,
        },
        // In-container/netns: the worktree itself carries the burden.
        VpnMode::InContainer | VpnMode::Netns => Requirements {
            worktree_needs_net_admin: needs_net_admin,
            worktree_needs_tun: needs_tun,
            sidecar_needs_net_admin: false,
            sidecar_needs_tun: false,
        },
    }
}

fn dns_for(spec: &VpnSpec) -> DnsConfig {
    // `tunnel` keeps the overlay's pushed DNS; `filter-only` suppresses it
    // (the runtime's default resolver is used). `filter-front` is reserved and
    // loads as `tunnel`. No mode filters hostnames.
    if spec.dns_mode == VpnDnsMode::FilterOnly {
        return DnsConfig::default();
    }
    match &spec.params {
        // Tailscale/Headscale MagicDNS.
        VpnParams::Tailscale(_) => DnsConfig {
            nameserver: Some("100.100.100.100".into()),
            search: Vec::new(),
        },
        // Others push DNS via their own config; the sidecar resolv.conf governs.
        _ => DnsConfig::default(),
    }
}

/// Resolve a secrets-ref, erroring with context when a *required* one is missing.
fn require_secret(value: &str, what: &str) -> Result<String> {
    let reference = SecretRef::parse(value, BareAs::Literal);
    crate::secret::resolve_ref(&reference, &format!("vpn:{what}")).ok_or_else(|| {
        anyhow!(
            "vpn: could not resolve {what} (secret ref `{}` is missing or unavailable)",
            reference.audit_name()
        )
    })
}

fn plan_for(spec: &VpnSpec, container: &str) -> Result<SidecarPlan> {
    let image = default_image(spec)
        .ok_or_else(|| anyhow!("vpn: no sidecar image for provider '{}'", spec_kind(spec)))?;
    match &spec.params {
        VpnParams::Tailscale(t) => plan_tailscale(spec, t, container, image),
        VpnParams::Wireguard(w) => plan_wireguard(w, container, image),
        VpnParams::Openvpn(o) => plan_openvpn(o, container, image),
        VpnParams::Netbird(n) => plan_netbird(spec, n, container, image),
        VpnParams::Zerotier(z) => plan_zerotier(z, container, image),
        VpnParams::Custom(c) => plan_custom(spec, c, container, image),
    }
}

fn spec_kind(spec: &VpnSpec) -> &'static str {
    for_provider(spec).kind()
}

fn proxy_for_port(port: u16) -> Proxy {
    Proxy {
        all_proxy: format!("socks5://127.0.0.1:{port}"),
        no_proxy: vec!["localhost".into(), "127.0.0.1".into()],
    }
}

/// The loopback port a userspace tunnel's SOCKS5 listener binds inside the
/// sidecar netns, and that the worktree's `ALL_PROXY` targets. Provider-neutral:
/// each userspace provider is explicitly pinned to it (Tailscale via
/// `TS_SOCKS5_SERVER`, NetBird via `NB_SOCKS5_LISTENER_PORT`) so the injected
/// proxy address always matches the daemon's actual listener.
const USERSPACE_SOCKS_PORT: u16 = 1055;

fn plan_tailscale(
    spec: &VpnSpec,
    t: &thegn_core::config::TailscaleConfig,
    container: &str,
    image: String,
) -> Result<SidecarPlan> {
    let auth = require_secret(&t.auth_key, "tailscale auth_key")?;
    let userspace = is_userspace(spec);

    let mut run_flags = vec!["--hostname".into(), spec.hostname.clone()];
    if !userspace {
        run_flags.extend([
            "--cap-add".into(),
            "NET_ADMIN".into(),
            "--device".into(),
            "/dev/net/tun".into(),
        ]);
    }

    // Build the `tailscale up` extra args carried via TS_EXTRA_ARGS.
    let mut extra: Vec<String> = vec![format!("--hostname={}", spec.hostname)];
    if !t.login_server.trim().is_empty() {
        extra.push(format!("--login-server={}", t.login_server.trim()));
    }
    if !t.tags.is_empty() {
        extra.push(format!("--advertise-tags={}", t.tags.join(",")));
    }
    if !t.exit_node.trim().is_empty() {
        extra.push(format!("--exit-node={}", t.exit_node.trim()));
    }
    if t.accept_routes {
        extra.push("--accept-routes".into());
    }
    if !t.advertise_routes.is_empty() {
        extra.push(format!(
            "--advertise-routes={}",
            t.advertise_routes.join(",")
        ));
    }
    if spec.ephemeral {
        extra.push("--ephemeral".into());
    }
    extra.extend(t.extra_args.iter().cloned());

    let mut env = vec![
        ("TS_AUTHKEY".into(), auth),
        ("TS_EXTRA_ARGS".into(), extra.join(" ")),
        (
            "TS_ACCEPT_DNS".into(),
            (spec.dns_mode != VpnDnsMode::FilterOnly).to_string(),
        ),
    ];
    if userspace {
        env.push(("TS_USERSPACE".into(), "true".into()));
        env.push((
            "TS_SOCKS5_SERVER".into(),
            format!("0.0.0.0:{USERSPACE_SOCKS_PORT}"),
        ));
    } else {
        env.push(("TS_USERSPACE".into(), "false".into()));
    }

    Ok(SidecarPlan {
        container: container.into(),
        image,
        run_flags,
        env,
        mounts: Vec::new(),
        files: Vec::new(),
        command: Vec::new(),
        ready: ReadyProbe {
            argv: vec!["tailscale".into(), "status".into(), "--json".into()],
            when: ReadyWhen::StdoutContains("\"Running\"".into()),
        },
        proxy: userspace.then(|| proxy_for_port(USERSPACE_SOCKS_PORT)),
    })
}

/// A configured host path for a read-only bind mount, with a leading `~`
/// expanded: the OCI runtime treats an unexpanded `~/x` as a volume name.
/// A bare relative name is refused for the same reason: `-v wg0.conf:dest`
/// names a (silently created, empty) volume rather than the file. An explicit
/// relative path beginning with `.` stays a bind source (Podman resolves it
/// against the runtime's working directory), and a leading `/` is a POSIX
/// absolute path even when the host path syntax differs (Windows).
fn host_config_path(path: &str, home: &Path) -> Result<String> {
    let path = path.trim();
    let expanded = if path == "~" {
        home.to_path_buf()
    } else if let Some(rest) = path.strip_prefix("~/") {
        home.join(rest.trim_start_matches('/'))
    } else {
        PathBuf::from(path)
    };
    let explicit_oci_path = path.starts_with('/') || path.starts_with('.');
    if !expanded.is_absolute() && !explicit_oci_path {
        bail!(
            "vpn: bind-mount config path {path:?} must be absolute, start with `~/`, or start with `.` for an explicit relative file; container runtimes read other relative names as a volume name"
        );
    }
    expanded.into_os_string().into_string().map_err(|_| {
        anyhow!("vpn: bind-mount config path contains non-UTF-8 bytes and cannot be passed to OCI")
    })
}

fn plan_wireguard(
    w: &thegn_core::config::WireguardConfig,
    container: &str,
    image: String,
) -> Result<SidecarPlan> {
    let dest = "/etc/wireguard/wg0.conf".to_string();
    let (mounts, files) = if !w.config.trim().is_empty() {
        let body = require_secret(&w.config, "wireguard config")?;
        (
            Vec::new(),
            vec![SidecarFile {
                contents: body,
                dest: dest.clone(),
            }],
        )
    } else if !w.config_path.trim().is_empty() {
        let host = validate_bind_source(
            &host_config_path(&w.config_path, &thegn_core::util::home())?,
            "wireguard config_path",
        )?;
        (vec![(host, dest.clone())], Vec::new())
    } else {
        bail!("vpn: wireguard requires either config_path or config");
    };
    Ok(SidecarPlan {
        container: container.into(),
        image,
        run_flags: vec![
            "--cap-add".into(),
            "NET_ADMIN".into(),
            "--device".into(),
            "/dev/net/tun".into(),
            "--sysctl".into(),
            "net.ipv4.conf.all.src_valid_mark=1".into(),
        ],
        env: Vec::new(),
        mounts,
        files,
        command: Vec::new(),
        ready: ReadyProbe {
            argv: vec!["wg".into(), "show".into()],
            when: ReadyWhen::StdoutContains("interface".into()),
        },
        proxy: None,
    })
}

fn plan_openvpn(
    o: &thegn_core::config::OpenvpnConfig,
    container: &str,
    image: String,
) -> Result<SidecarPlan> {
    if o.config_path.trim().is_empty() {
        bail!("vpn: openvpn requires config_path");
    }
    let dest = "/vpn/config.ovpn".to_string();
    let host = validate_bind_source(
        &host_config_path(&o.config_path, &thegn_core::util::home())?,
        "openvpn config_path",
    )?;
    let mut mounts = vec![(host, dest.clone())];
    let mut command = vec!["openvpn".into(), "--config".into(), dest];
    if !o.auth_user_pass.trim().is_empty() {
        let creds = require_secret(&o.auth_user_pass, "openvpn auth_user_pass")?;
        let cred_dest = "/vpn/creds".to_string();
        command.extend(["--auth-user-pass".into(), cred_dest.clone()]);
        // creds materialized as a file (it may be a literal "user\npass").
        return Ok(SidecarPlan {
            container: container.into(),
            image,
            run_flags: vec![
                "--cap-add".into(),
                "NET_ADMIN".into(),
                "--device".into(),
                "/dev/net/tun".into(),
            ],
            env: Vec::new(),
            mounts,
            files: vec![SidecarFile {
                contents: creds,
                dest: cred_dest,
            }],
            command: {
                command.extend(o.extra_args.iter().cloned());
                command
            },
            ready: ReadyProbe {
                argv: vec![
                    "sh".into(),
                    "-c".into(),
                    "ip link show tun0 >/dev/null 2>&1".into(),
                ],
                when: ReadyWhen::ExitZero,
            },
            proxy: None,
        });
    }
    command.extend(o.extra_args.iter().cloned());
    mounts.shrink_to_fit();
    Ok(SidecarPlan {
        container: container.into(),
        image,
        run_flags: vec![
            "--cap-add".into(),
            "NET_ADMIN".into(),
            "--device".into(),
            "/dev/net/tun".into(),
        ],
        env: Vec::new(),
        mounts,
        files: Vec::new(),
        command,
        ready: ReadyProbe {
            argv: vec![
                "sh".into(),
                "-c".into(),
                "ip link show tun0 >/dev/null 2>&1".into(),
            ],
            when: ReadyWhen::ExitZero,
        },
        proxy: None,
    })
}

fn plan_netbird(
    spec: &VpnSpec,
    n: &thegn_core::config::NetbirdConfig,
    container: &str,
    image: String,
) -> Result<SidecarPlan> {
    let key = require_secret(&n.setup_key, "netbird setup_key")?;
    let userspace = is_userspace(spec);
    let mut run_flags = vec!["--hostname".into(), spec.hostname.clone()];
    if !userspace {
        run_flags.extend([
            "--cap-add".into(),
            "NET_ADMIN".into(),
            "--device".into(),
            "/dev/net/tun".into(),
        ]);
    }
    let mut env = vec![
        ("NB_SETUP_KEY".into(), key),
        ("NB_HOSTNAME".into(), spec.hostname.clone()),
    ];
    if !n.management_url.trim().is_empty() {
        env.push(("NB_MANAGEMENT_URL".into(), n.management_url.trim().into()));
    }
    if userspace {
        env.push(("NB_USE_NETSTACK_MODE".into(), "true".into()));
        // Pin NetBird's netstack SOCKS5 listener to the port the worktree's
        // ALL_PROXY targets. Without this, NetBird defaults to 1080 and every
        // proxied connection to 1055 is refused while readiness reports success.
        env.push((
            "NB_SOCKS5_LISTENER_PORT".into(),
            USERSPACE_SOCKS_PORT.to_string(),
        ));
    }
    Ok(SidecarPlan {
        container: container.into(),
        image,
        run_flags,
        env,
        mounts: Vec::new(),
        files: Vec::new(),
        command: Vec::new(),
        ready: ReadyProbe {
            argv: vec!["netbird".into(), "status".into()],
            when: ReadyWhen::StdoutContains("Connected".into()),
        },
        proxy: userspace.then(|| proxy_for_port(USERSPACE_SOCKS_PORT)),
    })
}

fn plan_zerotier(
    z: &thegn_core::config::ZerotierConfig,
    container: &str,
    image: String,
) -> Result<SidecarPlan> {
    if z.network_id.trim().is_empty() {
        bail!("vpn: zerotier requires network_id");
    }
    let net = z.network_id.trim().to_string();
    Ok(SidecarPlan {
        container: container.into(),
        image,
        run_flags: vec![
            "--cap-add".into(),
            "NET_ADMIN".into(),
            "--device".into(),
            "/dev/net/tun".into(),
        ],
        env: vec![("ZEROTIER_JOIN_NETWORKS".into(), net.clone())],
        mounts: Vec::new(),
        files: Vec::new(),
        command: Vec::new(),
        ready: ReadyProbe {
            argv: vec!["zerotier-cli".into(), "info".into()],
            when: ReadyWhen::StdoutContains("ONLINE".into()),
        },
        proxy: None,
    })
}

fn plan_custom(
    spec: &VpnSpec,
    c: &thegn_core::config::CustomVpnConfig,
    container: &str,
    image: String,
) -> Result<SidecarPlan> {
    if c.up.trim().is_empty() {
        bail!("vpn: custom provider requires an `up` command");
    }
    let up = expand_templates(&c.up, container, &spec.hostname);
    let mut env: Vec<(String, String)> = c
        .env
        .iter()
        .map(|(k, v)| {
            let value = require_secret(v, &format!("custom env {k}"))?;
            Ok((k.clone(), value))
        })
        .collect::<Result<_>>()?;
    env.sort();
    let ready = if c.ready_check.trim().is_empty() {
        ReadyProbe {
            argv: vec!["true".into()],
            when: ReadyWhen::ExitZero,
        }
    } else {
        ReadyProbe {
            argv: vec![
                "sh".into(),
                "-c".into(),
                expand_templates(&c.ready_check, container, &spec.hostname),
            ],
            when: ReadyWhen::ExitZero,
        }
    };
    Ok(SidecarPlan {
        container: container.into(),
        image,
        run_flags: vec![
            "--cap-add".into(),
            "NET_ADMIN".into(),
            "--device".into(),
            "/dev/net/tun".into(),
        ],
        env,
        mounts: Vec::new(),
        files: Vec::new(),
        command: vec!["sh".into(), "-c".into(), up],
        ready,
        proxy: None,
    })
}

/// Expand the `{name}`/`{netns}`/`{worktree}` template vars in a custom command.
fn expand_templates(s: &str, container: &str, hostname: &str) -> String {
    s.replace("{name}", container)
        .replace("{netns}", container)
        .replace("{worktree}", hostname)
}

/// The teardown command run inside the sidecar: a custom provider's `down`
/// (always, with its template vars expanded like `up`/`ready_check`), or the
/// de-registration of an ephemeral node. `None` when there is nothing to do.
fn deregister_argv(spec: &VpnSpec, container: &str) -> Option<Vec<String>> {
    if let VpnParams::Custom(c) = &spec.params {
        return (!c.down.trim().is_empty()).then(|| {
            vec![
                "sh".into(),
                "-c".into(),
                expand_templates(&c.down, container, &spec.hostname),
            ]
        });
    }
    if !spec.ephemeral {
        return None;
    }
    match &spec.params {
        VpnParams::Tailscale(_) => Some(vec!["tailscale".into(), "logout".into()]),
        VpnParams::Netbird(_) => Some(vec!["netbird".into(), "down".into()]),
        VpnParams::Zerotier(z) if !z.network_id.trim().is_empty() => Some(vec![
            "zerotier-cli".into(),
            "leave".into(),
            z.network_id.trim().into(),
        ]),
        _ => None,
    }
}

// ── runtime (I/O seam) ───────────────────────────────────────────────────────

/// Bring up the sidecar: materialize secret files (0600), then `run -d`.
fn run_sidecar(rt: &OciRuntime, plan: &SidecarPlan) -> Result<()> {
    let want = plan_fingerprint(plan);
    match existing_sidecar(rt, &plan.container) {
        ExistingSidecar::Running { plan: Some(found) } if found == want => return Ok(()),
        ExistingSidecar::Running { plan: found } => {
            return Err(anyhow::Error::new(VpnSidecarDrift {
                sidecar: plan.container.clone(),
                found,
            }));
        }
        ExistingSidecar::NotRunning => {}
    }
    // A container that EXISTS but isn't running (Exited/Created — crashed daemon,
    // host reboot, thegn killed mid-teardown) also clashes on `--name`. Remove
    // any stale carcass so bring-up self-heals rather than wedging forever.
    remove_stale_sidecar(rt, &plan.container);

    let (staged, env_file) = stage_all(plan)?;
    // `-v host:dest:ro` is colon-delimited: a host path containing ':' would
    // be split by the runtime and mount the wrong source (or fail to start).
    for (host, _) in plan.mounts.iter().chain(staged.iter()) {
        if let Err(error) = validate_bind_source(host, "bind mount source") {
            cleanup_staged(&plan.container);
            return Err(error);
        }
    }

    let args = sidecar_run_args(plan, &staged, env_file.as_deref());

    let argv = rt.argv(&args.iter().map(|s| s.as_str()).collect::<Vec<_>>());
    let out = match run_bounded(&argv, SIDECAR_RUN_TIMEOUT, 0, STDERR_CAPTURE_CAP) {
        Ok(out) => out,
        Err(error) => {
            cleanup_staged(&plan.container);
            return Err(error).with_context(|| format!("vpn: start sidecar {}", plan.container));
        }
    };
    if !out.success {
        // The sidecar never came up — don't leave minted secret material on disk.
        cleanup_staged(&plan.container);
        bail!(
            "vpn: sidecar '{}' failed to start: {}",
            plan.container,
            out.stderr.trim()
        );
    }
    Ok(())
}

fn sidecar_run_args(
    plan: &SidecarPlan,
    staged: &[(String, String)],
    env_file: Option<&std::path::Path>,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "run".into(),
        "-d".into(),
        "--name".into(),
        plan.container.clone(),
    ];
    args.extend(["--label".into(), OWNED_LABEL.into()]);
    args.extend(["--label".into(), owner_label_arg()]);
    args.extend([
        "--label".into(),
        format!("{VPN_PLAN_LABEL}={}", plan_fingerprint(plan)),
    ]);
    args.extend(plan.run_flags.iter().cloned());
    if let Some(path) = env_file {
        args.push("--env-file".into());
        args.push(path.to_string_lossy().into_owned());
    }
    for (host, dest) in plan.mounts.iter().chain(staged.iter()) {
        args.push("-v".into());
        args.push(format!("{host}:{dest}:ro"));
    }
    args.push(plan.image.clone());
    args.extend(plan.command.iter().cloned());
    args
}

/// Materialize all sidecar environment in a 0600 file and pass only its path
/// to the OCI runtime. Provider auth keys therefore never appear in the
/// parent/child process argv (and cannot leak through process listings).
fn stage_env_file(plan: &SidecarPlan) -> Result<Option<std::path::PathBuf>> {
    if plan.env.is_empty() {
        return Ok(None);
    }
    let dir = open_staged_dir(&plan.container)?;
    let mut body = String::new();
    for (key, value) in &plan.env {
        if key.is_empty()
            || !key.chars().all(|c| c == '_' || c.is_ascii_alphanumeric())
            || key.as_bytes()[0].is_ascii_digit()
        {
            bail!("vpn: invalid environment key {key:?}");
        }
        if value.contains(['\n', '\r', '\0']) {
            bail!("vpn: environment value for {key} contains a line delimiter");
        }
        body.push_str(key);
        body.push('=');
        body.push_str(value);
        body.push('\n');
    }
    let path = dir
        .write_owner_only_atomic("environment", body.as_bytes())
        .context("vpn: write staged environment file")?;
    Ok(Some(path))
}

type StagedSecrets = (Vec<(String, String)>, Option<PathBuf>);

/// Stage both secret classes as one operation so a failure cannot leave only
/// one class of the sidecar's credentials behind.
fn stage_all(plan: &SidecarPlan) -> Result<StagedSecrets> {
    match stage_all_inner(plan) {
        Ok(staged) => Ok(staged),
        Err(error) => {
            cleanup_staged(&plan.container);
            Err(error)
        }
    }
}

fn stage_all_inner(plan: &SidecarPlan) -> Result<StagedSecrets> {
    let staged = stage_files(plan)?;
    let env_file = stage_env_file(plan)?;
    Ok((staged, env_file))
}

/// If a container with this name exists but isn't running, `rm -f` it so the
/// subsequent `run --name` doesn't clash. Best-effort: on any failure we let
/// `run` surface the real error.
fn remove_stale_sidecar(rt: &OciRuntime, container: &str) {
    let exists = {
        let argv = rt.argv(&["inspect", container]);
        match run_bounded(&argv, INSPECT_TIMEOUT, 0, 0) {
            Ok(out) => out.success,
            Err(error) => {
                tracing::debug!(target: "thegn::vpn", %error, "stale sidecar inspect failed");
                false
            }
        }
    };
    if exists {
        let argv = rt.argv(&["rm", "-f", container]);
        match run_bounded(&argv, INSPECT_TIMEOUT, 0, STDERR_CAPTURE_CAP) {
            Ok(out) if out.success => {}
            Ok(out) => {
                tracing::debug!(target: "thegn::vpn", stderr = %out.stderr.trim(), "stale sidecar removal failed")
            }
            Err(error) => {
                tracing::debug!(target: "thegn::vpn", %error, "stale sidecar removal failed")
            }
        }
    }
}

/// Materialize `plan.files` to a 0700 dir under the state home, each file
/// created 0600 *atomically* (never a world-readable window on the secret);
/// return their `(host, dest)` mount pairs.
fn stage_files(plan: &SidecarPlan) -> Result<Vec<(String, String)>> {
    if plan.files.is_empty() {
        return Ok(Vec::new());
    }
    let dir = open_staged_dir(&plan.container)?;
    let mut out = Vec::new();
    for (i, f) in plan.files.iter().enumerate() {
        let name = format!("f{i}");
        let host = dir
            .write_owner_only_atomic(&name, f.contents.as_bytes())
            .with_context(|| format!("vpn: write staged secret file {name}"))?;
        out.push((host.to_string_lossy().into_owned(), f.dest.clone()));
    }
    Ok(out)
}

/// The per-sidecar directory holding its materialized secret files.
fn open_staged_dir(container: &str) -> Result<thegn_core::fsperm::PrivateDir> {
    validate_container_name(container)?;
    let root = state_root()?;
    // Tighten legacy vpn roots before checking the sidecar directory. The
    // final component is chmodded to 0700 by PrivateDir.
    thegn_core::fsperm::ensure_private_dir_beneath(&root, Path::new("vpn"))
        .context("vpn: open private staging root")?;
    thegn_core::fsperm::ensure_private_dir_beneath(&root, &Path::new("vpn").join(container))
        .context("vpn: open private sidecar staging directory")
}

/// Refuse a bind-mount host path the `-v host:dest:ro` spec cannot carry:
/// the OCI runtimes split that argument on ':', so a ':' in the source would
/// mount the wrong path or fail to start the sidecar.
fn validate_bind_source(host: &str, what: &str) -> Result<String> {
    if host.contains(':') {
        bail!(
            "vpn: {what} {host:?} contains ':', which container bind mounts cannot express; rename or move the file"
        );
    }
    if host.contains('\0') {
        bail!("vpn: {what} contains a NUL byte");
    }
    Ok(host.to_string())
}

fn validate_container_name(container: &str) -> Result<()> {
    // The name is used verbatim in record file names and runtime argv, so it
    // must be exactly one normal component: `a/` and `a/.` normalise to `a`
    // under `Path::components` and are refused here by the '/' check.
    let mut components = Path::new(container).components();
    let sole_is_name = matches!(
        components.next(),
        Some(Component::Normal(name)) if name == std::ffi::OsStr::new(container)
    );
    if container.contains(['/', '\0']) || !sole_is_name || components.next().is_some() {
        bail!("vpn: invalid sidecar container name");
    }
    Ok(())
}

fn staged_dir(container: &str) -> Result<PathBuf> {
    validate_container_name(container)?;
    Ok(state_root()?.join("vpn").join(container))
}

/// Remove a sidecar's materialized secret directory (secrets must not outlive
/// the tunnel they were minted for). Best-effort — absence is fine.
pub fn cleanup_staged(container: &str) {
    let dir = match staged_dir(container) {
        Ok(dir) => dir,
        Err(error) => {
            tracing::debug!(target: "thegn::vpn", %error, "could not resolve staged secret directory for cleanup");
            return;
        }
    };
    let root = match state_root() {
        Ok(root) => root,
        Err(error) => {
            tracing::debug!(target: "thegn::vpn", %error, "could not resolve VPN secret root for cleanup");
            return;
        }
    };
    if let Err(error) = thegn_core::fsperm::ensure_private_dir_beneath(&root, Path::new("vpn")) {
        tracing::debug!(target: "thegn::vpn", %error, "could not verify VPN secret root for cleanup");
        return;
    }
    // best-effort: secret-file teardown; a leftover dir is a security issue but
    // a failed remove must not take down teardown.
    if let Err(error) = std::fs::remove_dir_all(&dir) {
        tracing::debug!(target: "thegn::vpn", %error, "failed to remove staged VPN secrets");
    }
}

fn state_root() -> Result<PathBuf> {
    let root = state_root_path()?;
    std::fs::create_dir_all(&root)
        .with_context(|| format!("vpn: create state root {}", root.display()))?;
    Ok(root)
}

fn state_root_path() -> Result<PathBuf> {
    let xdg_state_home = std::env::var("XDG_STATE_HOME").ok();
    let home = std::env::var("HOME").ok();
    let root = state_root_path_from(xdg_state_home.clone(), home.clone())?;
    match legacy_state_root_path_from(xdg_state_home.as_deref(), home.as_deref(), &root) {
        Some(legacy) => Ok(migrate_legacy_vpn_state(&legacy, &root)),
        None => Ok(root),
    }
}

/// The previous resolver kept a non-empty relative `XDG_STATE_HOME` (or a
/// relative `HOME`) verbatim, so VPN state could sit under the process cwd.
/// That legacy root is promoted once into the XDG-correct root instead of
/// being orphaned, so a running sidecar's record, pending ingress teardown
/// and staged secrets stay reachable across the upgrade.
fn legacy_state_root_path_from(
    xdg_state_home: Option<&str>,
    home: Option<&str>,
    root: &Path,
) -> Option<PathBuf> {
    let base = xdg_state_home
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            home.filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".local/state"))
        })?;
    let legacy = base.join("thegn");
    (legacy != root).then_some(legacy)
}

/// Move both VPN state directories from a legacy relative root into `new_root`.
/// If either promotion falls back to the legacy path, roll back the other and
/// keep serving the legacy root so records and staged secrets stay together.
fn migrate_legacy_vpn_state(legacy_root: &Path, new_root: &Path) -> PathBuf {
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (name, what) in [
        ("vpn-runtime", "VPN sidecar runtime records"),
        ("vpn", "VPN staged secrets"),
    ] {
        let legacy_entry = legacy_root.join(name);
        if std::fs::symlink_metadata(&legacy_entry).is_err() {
            continue;
        }
        let new_entry = new_root.join(name);
        let new_existed = std::fs::symlink_metadata(&new_entry).is_ok();
        let chosen = crate::state_promote::promote(&legacy_entry, &new_entry, what);
        if chosen != new_entry {
            for (from, to) in moved.into_iter().rev() {
                if let Err(error) = std::fs::rename(&to, &from) {
                    tracing::warn!(
                        target: "thegn::vpn",
                        %error,
                        legacy = %from.display(),
                        new = %to.display(),
                        "could not roll back VPN state migration; legacy root keeps serving"
                    );
                }
            }
            return legacy_root.to_path_buf();
        }
        if !new_existed && std::fs::symlink_metadata(&legacy_entry).is_err() {
            moved.push((legacy_entry, new_entry));
        }
    }
    new_root.to_path_buf()
}

/// XDG: an empty or relative `XDG_STATE_HOME` is invalid and is ignored. A
/// relative root would put sidecar records under whatever directory thegn
/// runs in, and its staged secret files would become relative bind-mount
/// sources that the container runtime reads as volume names.
fn state_root_path_from(xdg_state_home: Option<String>, home: Option<String>) -> Result<PathBuf> {
    let base = xdg_state_home
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            home.map(PathBuf::from)
                .filter(|home| home.is_absolute())
                .map(|home| home.join(".local/state"))
        })
        .ok_or_else(|| anyhow!("vpn: XDG_STATE_HOME and HOME are unset or not absolute paths"))?;
    Ok(base.join("thegn"))
}

#[derive(Debug, PartialEq, Eq)]
enum ExistingSidecar {
    NotRunning,
    Running { plan: Option<String> },
}

fn classify_existing(stdout: &str) -> ExistingSidecar {
    let Some((running, plan)) = stdout.trim().split_once('|') else {
        return if stdout.trim() == "true" {
            ExistingSidecar::Running { plan: None }
        } else {
            ExistingSidecar::NotRunning
        };
    };
    if running != "true" {
        return ExistingSidecar::NotRunning;
    }
    let plan = match plan.trim() {
        "" | "<no value>" => None,
        label => Some(label.to_string()),
    };
    ExistingSidecar::Running { plan }
}

/// Read both liveness and the plan label in one bounded runtime inspection.
fn existing_sidecar(rt: &OciRuntime, container: &str) -> ExistingSidecar {
    let argv = rt.argv(&[
        "inspect",
        "-f",
        "{{.State.Running}}|{{index .Config.Labels \"thegn.vpn.plan\"}}",
        container,
    ]);
    match run_bounded(&argv, INSPECT_TIMEOUT, 128, 0) {
        Ok(out) if out.success => classify_existing(&out.stdout),
        Ok(_) => ExistingSidecar::NotRunning,
        Err(error) => {
            tracing::debug!(target: "thegn::vpn", %error, "sidecar inspect failed");
            ExistingSidecar::NotRunning
        }
    }
}

/// Hard per-attempt cap on a `podman/docker exec` probe. A wedged runtime
/// (hung conmon, stale OCI lock) must not let `output()` block `poll_ready`
/// past its readiness deadline forever — each attempt is killed at this bound
/// and retried, so the outer `timeout` is actually honored.
const EXEC_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);
/// Sidecar image pulls can take longer than probes, but must remain bounded.
const SIDECAR_RUN_TIMEOUT: Duration = Duration::from_secs(120);
const INSPECT_TIMEOUT: Duration = Duration::from_secs(10);
const STDERR_CAPTURE_CAP: usize = 64 * 1024;
const READER_REAP_BUDGET: Duration = Duration::from_millis(250);

/// `exec` a command inside the sidecar; returns `(success, stdout)`. Public so
/// the share layer can drive `tailscale serve` inside an existing VPN sidecar.
///
/// Bounded by `EXEC_ATTEMPT_TIMEOUT`: a hung `exec` is killed rather than
/// blocking the caller indefinitely (a timeout surfaces as an `Err`).
pub fn exec_in(rt: &OciRuntime, container: &str, cmd: &[String]) -> Result<(bool, String)> {
    exec_in_with_timeout(rt, container, cmd, EXEC_ATTEMPT_TIMEOUT)
}

fn exec_in_with_timeout(
    rt: &OciRuntime,
    container: &str,
    cmd: &[String],
    timeout: Duration,
) -> Result<(bool, String)> {
    let mut args = vec!["exec".to_string(), container.to_string()];
    args.extend(cmd.iter().cloned());
    let argv = rt.argv(&args.iter().map(|s| s.as_str()).collect::<Vec<_>>());
    run_output_timed(&argv, timeout).with_context(|| format!("vpn: exec in {container}"))
}

/// Run `argv` to completion or `timeout`, killing the child on expiry.
/// Returns `(success, stdout)`; a timeout is an `Err`.
fn run_output_timed(argv: &[String], timeout: Duration) -> Result<(bool, String)> {
    let output = run_bounded(argv, timeout, EXEC_STDOUT_CAPTURE_CAP, STDERR_CAPTURE_CAP)?;
    if output.truncated && !output.stdout_truncated {
        tracing::debug!(target: "thegn::vpn", "subprocess stderr exceeded capture limit");
    }
    if output.stdout_truncated {
        bail!("vpn: subprocess output exceeded capture limit");
    }
    Ok((output.success, output.stdout))
}

const EXEC_STDOUT_CAPTURE_CAP: usize = 256 * 1024;

struct BoundedOutput {
    success: bool,
    stdout: String,
    stderr: String,
    stdout_truncated: bool,
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "read by tests; production reads the combined `truncated`"
        )
    )]
    stderr_truncated: bool,
    truncated: bool,
}

/// Run `argv` under `thegn_proc`: own process group, group terminated (SIGKILL)
/// the moment the leader exits or at `timeout`, leader always reaped, and each
/// piped stream drained to EOF keeping the first `*_cap` bytes. A zero cap
/// means the stream is `/dev/null`.
fn run_bounded(
    argv: &[String],
    timeout: Duration,
    stdout_cap: usize,
    stderr_cap: usize,
) -> Result<BoundedOutput> {
    if !crate::plugin::proc::bounded_group_termination_supported() {
        bail!("vpn: bounded process-group termination is unavailable on this platform");
    }
    let program = argv
        .first()
        .ok_or_else(|| anyhow!("vpn: empty subprocess argv"))?;
    let mut command = Command::new(program);
    command.args(&argv[1..]);
    let limits = bounded_limits(timeout, stdout_cap, stderr_cap);
    let run = thegn_proc::run(&mut command, &limits, &AtomicBool::new(false));
    map_run(run, program, &limits)
}

fn bounded_stream(cap: usize) -> Stream {
    if cap > 0 {
        Stream::Head { cap }
    } else {
        Stream::Null
    }
}

fn bounded_limits(timeout: Duration, stdout_cap: usize, stderr_cap: usize) -> Limits {
    Limits {
        // This also covers `run -d`: podman/docker hand the container to their
        // daemon, so whatever is left in this group once the leader exits is a
        // stray pipe holder and is terminated at once.
        quiesce_after_leader: Some(Duration::ZERO),
        term_grace: Duration::ZERO,
        reader_grace: READER_REAP_BUDGET,
        stdout: bounded_stream(stdout_cap),
        stderr: bounded_stream(stderr_cap),
        ..Limits::silent(timeout)
    }
}

/// Map a finished `thegn_proc` run onto the VPN runner's result. Pure: no I/O.
fn map_run(run: Run, program: &str, limits: &Limits) -> Result<BoundedOutput> {
    if run.group == GroupState::Survivors {
        tracing::debug!(target: "thegn::vpn", program, "subprocess group had survivors after termination");
    }
    let status = match run.end {
        End::Spawn(error) => return Err(error).context(format!("vpn: spawn {program}")),
        End::TimedOut => bail!(
            "vpn: subprocess timed out after {}s",
            limits.timeout.as_secs()
        ),
        End::Supervise(error) => return Err(error).context("vpn: wait for subprocess"),
        // Unreachable with a fresh cancel flag and `Head` streams; refuse anyway.
        End::Cancelled | End::OutputLimit(_) => bail!("vpn: wait for subprocess"),
        End::LeaderExited => match run.leader {
            Leader::Reaped(status) => status,
            Leader::ReapFailed(error) => return Err(error).context("vpn: reap subprocess"),
            Leader::Detached | Leader::NotSpawned => bail!("vpn: reap subprocess"),
        },
    };
    let piped = |stream: Stream| stream != Stream::Null;
    if (piped(limits.stdout) && !run.stdout.eof) || (piped(limits.stderr) && !run.stderr.eof) {
        bail!("vpn: subprocess output drain timed out");
    }
    let stdout_truncated = run.stdout.truncated;
    let stderr_truncated = run.stderr.truncated;
    Ok(BoundedOutput {
        success: status.success(),
        stdout: String::from_utf8_lossy(&run.stdout.bytes).into_owned(),
        stderr: String::from_utf8_lossy(&run.stderr.bytes).into_owned(),
        stdout_truncated,
        stderr_truncated,
        truncated: stdout_truncated || stderr_truncated,
    })
}

/// Poll the readiness probe until it succeeds or `timeout` elapses.
fn poll_ready(
    rt: &OciRuntime,
    container: &str,
    probe: &ReadyProbe,
    timeout: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    // Runner errors are expected while the sidecar starts, so they are retried;
    // the last one is kept so a timeout reports why the probe did not run.
    let mut last_error = None;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(not_ready_error(container, timeout, last_error));
        }
        match exec_in_with_timeout(rt, container, &probe.argv, remaining) {
            Ok((ok, stdout)) => {
                last_error = None;
                let ready = match &probe.when {
                    ReadyWhen::ExitZero => ok,
                    ReadyWhen::StdoutContains(s) => stdout.contains(s.as_str()),
                };
                if ready && Instant::now() < deadline {
                    return Ok(());
                }
            }
            Err(error) => last_error = Some(error),
        }
        if Instant::now() >= deadline {
            return Err(not_ready_error(container, timeout, last_error));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn not_ready_error(
    container: &str,
    timeout: Duration,
    last_error: Option<anyhow::Error>,
) -> anyhow::Error {
    let message = format!(
        "vpn: tunnel '{container}' did not become ready within {}s",
        timeout.as_secs()
    );
    match last_error {
        Some(cause) => cause.context(message),
        None => anyhow!(message),
    }
}

#[cfg(test)]
mod tests;
