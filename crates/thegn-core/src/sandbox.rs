//! Per-worktree sandbox / container backends.
//!
//! When a worktree pane is about to exec its agent/shell (see `pick_agent`), we
//! optionally wrap that process in a sandbox so a coding agent can't reach the
//! whole host. The worktree itself stays a normal git worktree on the host
//! filesystem — only the *interactive process* runs inside the sandbox, with the
//! worktree (and its repo's git-common dir) **bind-mounted at the same absolute
//! path**. That path-preservation is what keeps git working inside the sandbox: a
//! worktree's `.git` is a file pointing at `<repo>/.git/worktrees/<id>`, so both
//! trees must be visible at their host paths. Because the files live on the host,
//! the host-side sidebar/panel/PR (`git -C <worktree>`) keep working unchanged.
//!
//! Backends form an auto-detect chain (`backend = "auto"`): image-based OCI
//! runtimes (podman/docker, plus apple/wsl stubs) when an `image` is set, else a
//! lightweight namespace sandbox reusing the host toolchain (bwrap/systemd),
//! finally `none` (the plain host shell, with a warning). An orthogonal transport
//! layer (mosh preferred / ssh) runs the whole thing on a remote machine.

use crate::config::{
    CustomVpnConfig, FileAccess, NetbirdConfig, Network, OpenvpnConfig, RemoteTransport,
    SandboxBackend, SandboxConfig, SandboxProfile, TailscaleConfig, VpnConfig, VpnDnsMode, VpnMode,
    VpnOnError, VpnProviderKind, WireguardConfig, ZerotierConfig,
};
use crate::placement::{Placement, RuntimeProbe, SshPlacement, TransportKind};
use crate::remote::GitLoc;
use crate::sandbox_events::EventsCap;
use crate::sandbox_mounts::{
    auto_cache_mounts, default_writable_carveouts, host_toolchain_mounts_ro_home, keep_cfg_mount,
    parse_mount_checked,
};
use crate::{msg, util};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, SystemTime};

#[path = "sandbox_proc.rs"]
pub(crate) mod proc;

/// Ceiling for fast control-plane probes (`image exists`, `container
/// inspect`, health checks). A wedged runtime (stuck podman machine, broken
/// overlay storage) must FAIL the candidate quickly so the backend chain
/// falls through to bwrap/host instead of freezing the caller — pane spawns
/// run on the event loop's critical path.
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Ceiling for a runtime probe that rides a REMOTE control transport (ssh /
/// kubectl exec / provider exec): the local `PROBE_TIMEOUT` plus a budget for
/// connection setup. Bounded so a hung/black-holed transport fails fast as
/// `Unreachable` (then the retry/chain takes over) instead of blocking the whole
/// sandbox resolution indefinitely — the raw `Command::output()` it replaced had
/// no deadline, which is how one wedged exec turned into a multi-minute stall.
pub(crate) const REMOTE_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Ceiling for container create (`run -d`): image is prefetched by then, so
/// this is namespace/cgroup setup, not network.
pub(crate) const RUN_TIMEOUT: Duration = Duration::from_secs(30);
/// Ceiling for image pulls (network, legitimately slow — but never forever).
pub(crate) const PULL_TIMEOUT: Duration = Duration::from_secs(120);

/// Run `argv` for its exit status with a hard deadline, stdio discarded.
/// A typed process error on spawn, timeout, cancellation, output limit, wait or
/// read failure. Soft probe callers can treat any error as backend unavailability.
pub(crate) fn status_with_timeout(
    argv: &[String],
    timeout: Duration,
) -> Result<bool, thegn_proc::ProcError> {
    output_with_timeout(argv, timeout).map(|(ok, _)| ok)
}

/// Like `status_with_timeout` but also captures stdout. Returns
/// `(success, stdout)` or a typed process error.
pub(crate) fn output_with_timeout(
    argv: &[String],
    timeout: Duration,
) -> Result<(bool, String), thegn_proc::ProcError> {
    proc::run_bounded(
        argv,
        timeout,
        proc::Capture {
            stdout: Some(256 * 1024),
            stderr: None,
        },
    )
    .into_stdout()
}

/// Run `argv` and return its **stderr**, whether or not it succeeded.
///
/// `output_with_timeout` pipes stdout and sends stderr to `/dev/null`, which is
/// right for the control-plane probes it serves (they are parsed for their
/// output, and a failure is just a `false`). Container *create* is the one call
/// where the diagnosis lives entirely in stderr: `podman run` exits 125 with a
/// single line naming the bind it refused, and discarding it is what left users
/// with a bare `could not start podman container '<name>'`.
///
/// Returns a typed error if the process could not be spawned, hit its deadline,
/// exceeded the output cap or failed supervision or capture.
pub(crate) fn stderr_with_timeout(
    argv: &[String],
    timeout: Duration,
) -> Result<(bool, String), thegn_proc::ProcError> {
    proc::run_bounded(
        argv,
        timeout,
        proc::Capture {
            stdout: None,
            stderr: Some(256 * 1024),
        },
    )
    .into_stderr()
}

/// Run an OCI command while retaining bounded stdout and stderr for fail-closed probes.
pub(crate) fn output_and_stderr_with_timeout(
    argv: &[String],
    timeout: Duration,
) -> Result<(bool, String, String), thegn_proc::ProcError> {
    proc::run_bounded(
        argv,
        timeout,
        proc::Capture {
            stdout: Some(256 * 1024),
            stderr: Some(256 * 1024),
        },
    )
    .into_stdout_and_stderr()
}

/// Run a control command while delivering a bounded secret payload on stdin.
/// The feeder owns only the pipe; this function retains ownership of the child
/// and kills and waits for it on write failure or timeout.
fn stderr_with_timeout_stdin(
    argv: &[String],
    timeout: Duration,
    input: Vec<u8>,
) -> Result<(bool, String), thegn_proc::ProcError> {
    let redactions: Vec<String> = String::from_utf8_lossy(&input)
        .lines()
        .filter_map(|line| line.split_once('=').map(|(_, value)| value.to_string()))
        .filter(|value| !value.is_empty())
        .collect();
    let (outcome, delivery) = proc::run_bounded_with_input(
        argv,
        timeout,
        proc::Capture {
            stdout: None,
            stderr: Some(256 * 1024),
        },
        input,
    );
    outcome.into_stderr().map(|(success, stderr)| {
        (
            success && delivery == proc::InputDelivery::Complete,
            redact_payload_stderr(stderr, &redactions),
        )
    })
}

#[cfg(test)]
fn redact_stderr(mut stderr: String, secrets: &[String]) -> String {
    for secret in secrets {
        if secret.len() >= 8 {
            stderr = stderr.replace(secret, "[REDACTED]");
        }
    }
    stderr
}

/// Redact values delivered through the secret stdin payload, including short
/// values that the general diagnostic redactor treats as too common to mask.
///
/// Every occurrence of every value is located in the ORIGINAL text before
/// anything is replaced, and each maximal covered run becomes one marker.
/// Replacing value by value instead lets a short value (`DEBUG=1`) cut a
/// longer one (`ghp_a1b2…`) into pieces that no longer match, leaving the
/// rest of the longer secret in the diagnostic.
///
/// Each value is preprocessed once and matched in a single linear pass, and
/// covered byte ranges are merged before replacing, so repetitive payloads
/// cannot make redaction quadratic.
fn redact_payload_stderr(stderr: String, secrets: &[String]) -> String {
    let haystack = stderr.as_bytes();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
        let needle = secret.as_bytes();
        // KMP prefix function: preprocess each value once so overlapping
        // matches are found in one linear scan rather than restarting `find`.
        let mut prefix = vec![0usize; needle.len()];
        let mut matched = 0usize;
        for index in 1..needle.len() {
            while matched > 0 && needle[index] != needle[matched] {
                matched = prefix[matched - 1];
            }
            if needle[index] == needle[matched] {
                matched += 1;
            }
            prefix[index] = matched;
        }
        matched = 0;
        for (index, &byte) in haystack.iter().enumerate() {
            while matched > 0 && byte != needle[matched] {
                matched = prefix[matched - 1];
            }
            if byte == needle[matched] {
                matched += 1;
            }
            if matched == needle.len() {
                let end = index + 1;
                ranges.push((end - needle.len(), end));
                // Fall back to the longest proper border so overlapping
                // occurrences are recorded too.
                matched = prefix[matched - 1];
            }
        }
    }
    if ranges.is_empty() {
        return stderr;
    }
    ranges.sort_unstable_by_key(|&(start, _)| start);
    let mut redacted = String::with_capacity(stderr.len());
    let mut cursor = 0usize;
    let mut ranges = ranges.into_iter();
    if let Some((mut run_start, mut run_end)) = ranges.next() {
        for (start, end) in ranges {
            if start <= run_end {
                run_end = run_end.max(end);
                continue;
            }
            redacted.push_str(&stderr[cursor..run_start]);
            redacted.push_str("[REDACTED]");
            cursor = run_end;
            run_start = start;
            run_end = end;
        }
        redacted.push_str(&stderr[cursor..run_start]);
        redacted.push_str("[REDACTED]");
        cursor = run_end;
    }
    redacted.push_str(&stderr[cursor..]);
    redacted
}

/// Runtime backend (resolved from the config-facing [`SandboxBackend`]; this set
/// has no `Auto` — auto resolution is what produces a concrete `Backend`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Backend {
    /// Rootless podman (default podman invocation).
    Podman,
    /// Rootful podman via non-interactive sudo (`sudo -n podman`).
    PodmanRootful,
    Docker,
    Smol,
    Bwrap,
    Systemd,
    Apple,
    Wsl,
    WinAppContainer,
    WinJobObject,
    None,
}

impl crate::seam::Probe for Backend {
    /// Cheap availability: is the backend's binary on `PATH`? (`None`/host
    /// needs nothing.) The full three-state runtime probe in
    /// `sandbox_backend::available` stays the selection-time authority —
    /// doctor only needs the offline answer.
    fn probe(&self) -> crate::seam::ProbeReport {
        use crate::seam::{Availability, ProbeReport};
        let bin = self.binary();
        let availability = if bin.is_empty() || util::which_path(bin).is_some() {
            Availability::Ready
        } else {
            Availability::Unavailable(format!("`{bin}` not found on PATH"))
        };
        ProbeReport::new("sandbox", self.label(), availability)
    }
}

impl Backend {
    /// Resolve a config-facing backend name (as used in `backend_chain` entries,
    /// e.g. `"podman-rootless"`, `"bwrap"`, `"host"`) to its concrete runtime
    /// backend. Returns `None` for unknown names.
    pub fn parse(s: &str) -> Option<Backend> {
        // One alias table: the `config_enum!`'s. A reserved kind (`wsl`)
        // parses as `None` here too — there is no runtime behind it.
        SandboxBackend::from_str_validated(s)
            .ok()
            .and_then(Backend::from_config)
    }

    /// Map a config backend to its runtime form. `Auto` has no concrete runtime
    /// backend (it triggers the detection chain) and yields `None`.
    pub fn from_config(b: SandboxBackend) -> Option<Backend> {
        Some(match b {
            SandboxBackend::Auto => return None,
            SandboxBackend::Podman => Backend::Podman,
            SandboxBackend::PodmanRootful => Backend::PodmanRootful,
            SandboxBackend::Docker => Backend::Docker,
            SandboxBackend::Smol => Backend::Smol,
            SandboxBackend::Bwrap => Backend::Bwrap,
            SandboxBackend::Systemd => Backend::Systemd,
            SandboxBackend::Apple => Backend::Apple,
            SandboxBackend::Wsl => Backend::Wsl,
            SandboxBackend::WinAppContainer => Backend::WinAppContainer,
            SandboxBackend::WinJobObject => Backend::WinJobObject,
            SandboxBackend::None => Backend::None,
        })
    }

    /// The config-facing kind (exhaustive inverse of [`Backend::from_config`]).
    pub fn to_config(self) -> SandboxBackend {
        match self {
            Backend::Podman => SandboxBackend::Podman,
            Backend::PodmanRootful => SandboxBackend::PodmanRootful,
            Backend::Docker => SandboxBackend::Docker,
            Backend::Smol => SandboxBackend::Smol,
            Backend::Bwrap => SandboxBackend::Bwrap,
            Backend::Systemd => SandboxBackend::Systemd,
            Backend::Apple => SandboxBackend::Apple,
            Backend::Wsl => SandboxBackend::Wsl,
            Backend::WinAppContainer => SandboxBackend::WinAppContainer,
            Backend::WinJobObject => SandboxBackend::WinJobObject,
            Backend::None => SandboxBackend::None,
        }
    }

    /// Accepted by config but not implemented in this build (`smol`, `wsl`,
    /// `appcontainer`): never a runtime candidate.
    pub fn is_reserved(self) -> bool {
        <SandboxBackend as crate::seam::Kind>::is_reserved(self.to_config())
    }

    /// The executable to probe / invoke for this backend.
    /// The one table every `match backend` used to re-derive: label, binary,
    /// family, and the flags the argv builders branch on. Adding a backend is
    /// one row here plus the family's argv arm.
    pub const fn profile(self) -> &'static BackendProfile {
        match self {
            Backend::Podman => &BackendProfile {
                label: "podman-rootless",
                binary: "podman",
                family: BackendFamily::Oci,
                rootful: false,
                events: EventsCap::Yes,
            },
            Backend::PodmanRootful => &BackendProfile {
                label: "podman-rootful",
                binary: "podman",
                family: BackendFamily::Oci,
                rootful: true,
                events: EventsCap::Yes,
            },
            Backend::Docker => &BackendProfile {
                label: "docker",
                binary: "docker",
                family: BackendFamily::Oci,
                rootful: true,
                events: EventsCap::Reserved(
                    "docker has a daemon event stream but its JSON schema differs — not implemented",
                ),
            },
            // Reserved (never probed or created): the profile names the real
            // smolvm binary so WS07 can rebuild it as a shipped backend.
            Backend::Smol => &BackendProfile {
                label: "smol",
                binary: "smolvm",
                family: BackendFamily::Oci,
                rootful: false,
                events: EventsCap::Reserved("reserved: rebuilt as a shipped smolvm backend (WS07)"),
            },
            Backend::Bwrap => &BackendProfile {
                label: "bwrap",
                binary: "bwrap",
                family: BackendFamily::Bwrap,
                rootful: false,
                events: EventsCap::No,
            },
            Backend::Systemd => &BackendProfile {
                label: "systemd",
                binary: "systemd-run",
                family: BackendFamily::Systemd,
                rootful: false,
                events: EventsCap::No,
            },
            Backend::Apple => &BackendProfile {
                label: "apple",
                binary: "container",
                family: BackendFamily::Oci,
                rootful: false,
                events: EventsCap::Reserved(
                    "the apple `container` runtime has no podman-compatible events CLI",
                ),
            },
            Backend::Wsl => &BackendProfile {
                label: "wsl",
                binary: "wsl.exe",
                family: BackendFamily::Oci,
                rootful: false,
                events: EventsCap::Reserved("reserved kind — no runtime behind it yet"),
            },
            Backend::WinAppContainer => &BackendProfile {
                label: "appcontainer",
                binary: "",
                family: BackendFamily::WinAppContainer,
                rootful: false,
                events: EventsCap::No,
            },
            Backend::WinJobObject => &BackendProfile {
                label: "jobobject",
                binary: "",
                family: BackendFamily::WinJobObject,
                rootful: false,
                events: EventsCap::No,
            },
            Backend::None => &BackendProfile {
                label: "host",
                binary: "",
                family: BackendFamily::Host,
                rootful: false,
                events: EventsCap::No,
            },
        }
    }

    /// Human / config label (`podman-rootless`, `bwrap`, `host`, …).
    pub fn label(self) -> &'static str {
        self.profile().label
    }

    /// The binary probed for availability; empty for OS-native backends.
    pub fn binary(self) -> &'static str {
        self.profile().binary
    }

    /// Every backend that can hold a container ("things the GC must sweep").
    /// Derived from the profile table's family — a new OCI backend joins by
    /// construction, so the sweep can't drift by omission (the bug that let
    /// rootful-podman and `apple` containers leak). Unlike
    /// [`oci_runtimes`](Self::oci_runtimes) (the *selectable* set), this
    /// includes reserved OCI kinds such as WSL.
    pub fn all_oci() -> impl Iterator<Item = Backend> {
        Backend::ALL.into_iter().filter(|b| b.is_oci())
    }

    /// OCI-style backends run the worktree's toolchain inside an image; the
    /// others reuse the host toolchain per pane.
    pub fn is_oci(self) -> bool {
        matches!(self.profile().family, BackendFamily::Oci)
    }

    /// True when this engine's CLI has a `--runtime` flag on container create.
    ///
    /// Apple's `container` rejects unknown flags (`create` exits 64), and the
    /// reserved `smol`/`wsl` kinds have no such flag either, so a configured
    /// `oci_runtime` must not be emitted for them — nor may it raise their
    /// reported isolation class.
    // WS02-P2-01: fold into OciDialect.
    pub fn accepts_runtime_flag(self) -> bool {
        matches!(
            self,
            Backend::Podman | Backend::PodmanRootful | Backend::Docker
        )
    }

    pub fn is_host_toolchain(self) -> bool {
        matches!(
            self.profile().family,
            BackendFamily::Bwrap
                | BackendFamily::Systemd
                | BackendFamily::WinAppContainer
                | BackendFamily::WinJobObject
        )
    }

    /// Have thegn's verbs for this backend been checked against the real runtime?
    ///
    /// `smol` and `wsl` are **not**, and both are reserved kinds
    /// ([`Backend::is_reserved`]): no parser yields them, they are not in
    /// [`Backend::oci_runtimes`], and their probe answers absent. The private
    /// `liveness_argv` returns `None` for both; a bare PATH probe would let
    /// **"the binary exists" stand in for "the runtime works"**, which is
    /// exactly the defect `06ec12ff` fixed for docker and Apple, where a
    /// stopped daemon was selected and then failed every pane.
    ///
    /// Neither is in `config_defaults::default_backend_chain`, so
    /// nothing reaches them by accident — an unverified backend is only ever
    /// something a user asked for by name, and this is what lets thegn say so
    /// instead of implying a guarantee it has not earned.
    ///
    /// The honest fix is to verify the verbs against a real install, not to
    /// invent them: guessing is how the Apple backend ended up emitting
    /// `container pull` and `container image exists`, neither of which exists.
    /// When someone does that, flip this and add a `liveness_argv` arm.
    ///
    /// `winappcontainer` is also unverified: it is reserved, has no token, ACL,
    /// or network implementation, and currently launches a plain host shell.
    pub fn verified(self) -> bool {
        !matches!(
            self,
            Backend::Smol | Backend::Wsl | Backend::WinAppContainer
        )
    }

    /// The OCI runtimes worth probing for a container on this host (reserved
    /// kinds — smol, wsl — have no runtime behind them).
    pub fn oci_runtimes() -> impl Iterator<Item = Backend> {
        Backend::ALL
            .into_iter()
            .filter(|b| b.is_oci() && !b.is_reserved())
    }

    /// Every runtime backend (for tables and coverage tests).
    pub const ALL: [Backend; 11] = [
        Backend::Podman,
        Backend::PodmanRootful,
        Backend::Docker,
        Backend::Smol,
        Backend::Bwrap,
        Backend::Systemd,
        Backend::Apple,
        Backend::Wsl,
        Backend::WinAppContainer,
        Backend::WinJobObject,
        Backend::None,
    ];
}

/// How a backend is driven. The argv builders branch on this, not on the
/// eleven variants, so the OCI backends share one arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendFamily {
    /// `podman` / `docker` / Apple `container` (and the reserved smol / WSL): a
    /// container image with the worktree bind-mounted at its real path.
    Oci,
    /// bubblewrap namespace, host toolchain.
    Bwrap,
    /// `systemd-run` transient scope, host toolchain.
    Systemd,
    /// Windows AppContainer.
    WinAppContainer,
    /// Windows Job Object.
    WinJobObject,
    /// No sandbox.
    Host,
}

/// A backend's static facts (see [`Backend::profile`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackendProfile {
    pub label: &'static str,
    pub binary: &'static str,
    pub family: BackendFamily,
    /// Runs as root on the host (rootful podman, docker).
    pub rootful: bool,
    /// The optional container-events op of the seam (`sandbox_events`): the
    /// per-backend implemented-or-reserved decision, like every other column
    /// here — never re-derived by a `match backend`.
    pub events: EventsCap,
}

// The execution placement (`Local | Ssh | K8s | Provider`) and its exec-wrapping
// logic now live in `crate::placement`. `SandboxSpec` carries a resolved
// `Placement`; `enter_argv`/`control_argv` delegate the outer wrap to it.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub host: String,
    pub dest: String,
    pub ro: bool,
    pub cache: bool,
}

// Host toolchain/cache mounts are reusable across a launch burst, but the
// underlying directories can appear or disappear while the compositor runs.
const STABLE_MOUNT_PLAN_TTL: Duration = Duration::from_secs(30);
type StableMountPlanCache = std::collections::HashMap<String, (std::time::Instant, Vec<Mount>)>;

fn cached_stable_mount_plan(
    cache: &std::sync::Mutex<StableMountPlanCache>,
    key: String,
    build: impl FnOnce() -> Vec<Mount>,
) -> Vec<Mount> {
    let now = std::time::Instant::now();
    if let Ok(entries) = cache.lock()
        && let Some((at, plan)) = entries.get(&key)
        && now.saturating_duration_since(*at) < STABLE_MOUNT_PLAN_TTL
    {
        return plan.clone();
    }
    let plan = build();
    if let Ok(mut entries) = cache.lock() {
        if entries.len() >= 32 {
            entries.clear();
        }
        entries.insert(key, (now, plan.clone()));
    }
    plan
}

static STABLE_MOUNT_PLAN_CACHE: std::sync::OnceLock<std::sync::Mutex<StableMountPlanCache>> =
    std::sync::OnceLock::new();

/// Resolved per-pane / aggregate ceilings for a spec. See
/// [`crate::sandbox_cpucap`] for how each field maps onto the backend argv.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxLimits {
    /// Per-pane CPU ceiling, in cores. OCI `--cpus`; `CPUQuota` elsewhere.
    pub cpu: Option<String>,
    /// Per-pane memory ceiling (`"512m"`, `"4g"`). `--memory` / `MemoryMax`.
    pub memory: Option<String>,
    /// Aggregate CPU ceiling across all panes (cores). `None` = auto.
    pub cpu_total: Option<String>,
    /// Aggregate memory across all panes, on the same shared slice. `MemoryHigh`
    /// (throttle + reclaim), not `MemoryMax` (OOM-kill) — see the config field.
    /// `None` = no aggregate memory cap.
    pub memory_total: Option<String>,
    /// Per-pane `MemoryHigh` (size or `N%` of `memory`). `None` = default 85%.
    pub memory_high: Option<String>,
    /// Per-pane `MemorySwapMax` (size or `off`). `None` = default 4G.
    pub memory_swap: Option<String>,
    /// Aggregate `MemorySwapMax` on the shared slice. `None` = no cap.
    pub memory_swap_total: Option<String>,
}

/// The config `[sandbox.limits]` table as resolved ceilings. A plain field copy
/// — the two structs are deliberately separate (config is serde/schemars, this
/// one is the substrate-free runtime value) — but centralized here so a new
/// ceiling is wired once, and so callers outside `spec_for` (the merge-queue
/// gate, the agent handoff) can reach the same mapping.
impl From<&crate::config::SandboxLimits> for SandboxLimits {
    fn from(c: &crate::config::SandboxLimits) -> Self {
        SandboxLimits {
            cpu: c.cpu.clone(),
            memory: c.memory.clone(),
            cpu_total: c.cpu_total.clone(),
            memory_total: c.memory_total.clone(),
            memory_high: c.memory_high.clone(),
            memory_swap: c.memory_swap.clone(),
            memory_swap_total: c.memory_swap_total.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SandboxSpec {
    pub backend: Backend,
    pub placement: Placement,
    pub image: Option<String>,
    pub worktree: PathBuf,
    pub mounts: Vec<Mount>,
    pub env: Vec<(String, String)>,
    /// Per-agent env overrides: injected into the shell script before the inner
    /// command runs, taking priority over env_passthrough. Used for scoped API
    /// keys (virtual keys from the LLM proxy) without rebuilding the container.
    pub env_overrides: std::collections::HashMap<String, String>,
    /// Env keys to suppress inside the sandbox — unset even if forwarded by
    /// env_passthrough or present in the OCI image. Use alongside env_overrides
    /// to swap a master key for a scoped virtual key.
    pub env_block: Vec<String>,
    pub network: Network,
    /// The config requested allowlist egress, which is currently lowered to `none`.
    pub egress_requested: bool,
    /// Advisory hostname allow-list (not enforced by any local backend; empty
    /// = allow all non-blocked).
    pub network_allow: Vec<String>,
    /// Advisory hostname block-list (not enforced by any local backend;
    /// checked before the allow-list).
    pub network_block: Vec<String>,
    /// Hardening: mount the container root filesystem read-only (writable: the
    /// worktree, cache binds, and a tmpfs `/tmp`). Resolved from the active
    /// `SandboxProfile`.
    pub read_only_root: bool,
    /// Hardening: set `no-new-privileges` so setuid/setgid can't escalate.
    pub no_new_privileges: bool,
    /// Hardening: process cap (fork-bomb containment); `None` = unlimited.
    pub pids_limit: Option<i64>,
    /// Hardening: Linux capabilities to drop (e.g. `["ALL"]` for `sealed`).
    pub drop_capabilities: Vec<String>,
    /// Hardening: capabilities to add back after dropping.
    pub add_capabilities: Vec<String>,
    pub file_access: FileAccess,
    pub ports: Vec<String>,
    pub gpu: Option<String>,
    pub limits: SandboxLimits,
    pub volumes: Vec<(String, String)>,
    pub compose: Option<String>,
    /// Programmatic Dockerfile build (from a devcontainer `build` block). When
    /// set, [`ensure`] builds the image to `image` before create. See
    /// [`crate::sandbox_build`].
    pub build: Option<crate::sandbox_build::SandboxBuild>,
    pub init_script: Option<String>,
    pub devenv: bool,
    /// Absolute path to the `devenv` binary on the host (resolved at spec-build
    /// time when `devenv = true`). Used in `wrap_script` so OCI containers don't
    /// rely on `devenv` being on their PATH.
    pub devenv_path: Option<String>,
    pub name: String,
    /// Resolved VPN/tunnel attachment for this sandbox, or `None` when no tunnel
    /// is requested (or it was refused by the active profile). Pure data — the
    /// behavior (bring-up, readiness, teardown) lives in `thegn-svc::vpn`.
    pub vpn: Option<VpnSpec>,
    /// Remote OCI daemon to drive (`[sandbox] oci_host`): a podman connection
    /// URL/name or docker host. `None` ⇒ the local daemon. Injected before every
    /// container subcommand by `oci_prefix`.
    pub oci_host: Option<String>,
    /// OCI runtime to run the worktree container under (`[sandbox] oci_runtime`):
    /// e.g. `"runsc"` (gVisor userspace kernel) or `"krun"` (libkrun microVM).
    /// `None` ⇒ the daemon default (`runc`/`crun`, shared-kernel). Injected as
    /// `--runtime <value>` at container *create* by `oci_create_opts` for OCI
    /// backends only; drives the honest isolation class in [`crate::capabilities`].
    pub oci_runtime: Option<String>,
    /// This sandbox is owned by the **pane daemon** (a separate, long-lived
    /// process that keeps the shell running across UI detach — "tmux
    /// semantics"). The daemon reaps its sessions explicitly (kill-on-close,
    /// lease expiry, boot sweep), so the bwrap `--die-with-parent` guard is
    /// both redundant and actively harmful here: it tied the sandbox's life to
    /// the transient thread that forked it, killing a *supposed-to-persist*
    /// backgrounded shell. Set on daemon-routed center-tab panes only;
    /// ephemeral in-process chrome panes (pins/drawer) leave it `false` so they
    /// still die with the compositor. Only affects the bwrap backend.
    pub daemon_persistent: bool,
    /// `Some(home)` when the profile demands a **confidential** `$HOME` (sealed
    /// tiers, THE-215), holding the host `$HOME` path to hide: it is replaced by a private tmpfs holding only an explicit
    /// read-only allowlist ([`crate::sandbox_mounts::sealed_home_allowlist`]),
    /// never mounted wholesale. A backend that cannot honor this is refused by
    /// [`crate::sandbox_floor::home_gate`] rather than silently exposing `$HOME`.
    pub seal_home: Option<String>,
    /// Canonical host paths the `standard` profile hides from its read-only
    /// `$HOME` (THE-2695): credential locations, private `~/.ssh` entries and
    /// sibling git repositories (`crate::sandbox_hidden::standard_hidden_paths`).
    /// bwrap and local podman/docker mask each one exposed by a bind; systemd
    /// makes it inaccessible. Empty for every other profile and placement.
    pub hidden_paths: Vec<PathBuf>,
    /// Named volumes bound to a devcontainer owner id; empty for every non-devcontainer launch.
    pub volume_owners: Vec<(String, String)>,
    /// The launch's resolved egress plan. Added by WS00-P1-03 and always `None`
    /// until WS04-P2-08 sets it (and fingerprints it, policy fingerprint v3,
    /// when it first does). `egress_requested` separately records allowlist intent.
    pub egress: Option<crate::egress::plan::EgressPlan>,
    /// A sealed launch's object-store refusal from
    /// `sandbox_floor::git_integrity_gate` (alternates, symlinks in
    /// `objects/`, or an outside `commondir`); surfaced by `home_gate` so the
    /// existing refusal channel stops the launch before any host spawn.
    pub git_integrity_refusal: Option<String>,
}

/// An inert spec for tests and struct-update syntax (WS00-P1-02; the spec's
/// shape is owned by WS02): backend `None`, placement `Local`, network
/// `Network::default()`, file access `FileAccess::default()`, limits
/// `SandboxLimits::default()`, every collection empty, every `Option` `None`,
/// every flag false.
///
/// **Not for production.** A default spec with backend `None` is a plain host
/// process. Production resolution (`resolve_placed_with`, the agent handoff,
/// the build-cache probe, …) keeps constructing every field explicitly so each
/// new security field forces a conscious decision there; the
/// `default_spec_not_used_in_resolution` test enforces that.
impl Default for SandboxSpec {
    fn default() -> Self {
        SandboxSpec {
            backend: Backend::None,
            placement: Placement::Local,
            image: None,
            worktree: PathBuf::new(),
            mounts: Vec::new(),
            env: Vec::new(),
            env_overrides: std::collections::HashMap::new(),
            env_block: Vec::new(),
            network: Network::default(),
            egress_requested: false,
            network_allow: Vec::new(),
            network_block: Vec::new(),
            read_only_root: false,
            no_new_privileges: false,
            pids_limit: None,
            drop_capabilities: Vec::new(),
            add_capabilities: Vec::new(),
            file_access: FileAccess::default(),
            ports: Vec::new(),
            gpu: None,
            limits: SandboxLimits::default(),
            volumes: Vec::new(),
            compose: None,
            build: None,
            init_script: None,
            devenv: false,
            devenv_path: None,
            name: String::new(),
            vpn: None,
            oci_host: None,
            oci_runtime: None,
            daemon_persistent: false,
            seal_home: None,
            hidden_paths: Vec::new(),
            volume_owners: Vec::new(),
            egress: None,
            git_integrity_refusal: None,
        }
    }
}

/// Why a programmatic/configured named volume was refused. The error carries
/// only bounded metadata: it never retains or prints the source string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeNameReason {
    Empty,
    TooShort,
    InvalidFirstByte,
    InvalidByte,
}

impl std::fmt::Display for VolumeNameReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = match self {
            Self::Empty => "empty",
            Self::TooShort => "minimum-two",
            Self::InvalidFirstByte => "first-byte",
            Self::InvalidByte => "character",
        };
        f.write_str(reason)
    }
}

/// A bounded, redacted refusal for one `SandboxSpec.volumes` pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeAdmissionError {
    pub pair_index: usize,
    pub name_len: usize,
    pub reason: VolumeNameReason,
}

impl std::fmt::Display for VolumeAdmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "sandbox volume refused (pair {}; {} bytes; reason {})",
            self.pair_index, self.name_len, self.reason
        )
    }
}

impl std::error::Error for VolumeAdmissionError {}

/// Policy category for a sandbox launch refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalClass {
    ComposePolicy,
    SealedHome,
    UnsafeMountPath,
    SystemdMountPath,
    ComposeTarget,
    ComposeServiceMissing,
    HostnamePolicy,
    /// A local mount source could not be resolved to a stable host path.
    MountUnresolvable,
    /// A named devcontainer volume belongs to another devcontainer identity.
    VolumeOwner,
    /// A tunnel-only profile was requested but thegn cannot enforce that the tunnel is the only route.
    TunnelUnenforced,
    /// A mounted bind source no longer matches the identity admitted before create.
    MountDrift,
    /// This host cannot attest the identity of a local writable bind source.
    MountAttestationUnsupported,
    /// A sandbox bind would expose the daemon's privileged control socket.
    ControlSocketReachable,
    /// A sealed profile requested a control this backend cannot enforce.
    StrictUnsupported,
    /// A container with this lossy name belongs to another worktree or its owner could not be read.
    ContainerOwner,
    /// The backend has no verified way to express the requested network mode
    /// (Apple `container`, which has no `host` or `none` network keyword).
    NetworkUnexpressible,
    /// An environment override or blocked environment name cannot be rendered safely.
    InvalidEnvironment,
    /// A hidden host path contains bytes the backend argv can only represent lossily.
    HiddenPathUnrepresentable,
}

impl RefusalClass {
    /// Stable machine-readable label for this refusal category.
    pub fn label(self) -> &'static str {
        match self {
            Self::ComposePolicy => "compose-policy",
            Self::SealedHome => "sealed-home",
            Self::UnsafeMountPath => "unsafe-mount-path",
            Self::SystemdMountPath => "systemd-mount-path",
            Self::ComposeTarget => "compose-target",
            Self::ComposeServiceMissing => "compose-service-missing",
            Self::HostnamePolicy => "hostname-policy",
            Self::MountUnresolvable => "mount-unresolvable",
            Self::VolumeOwner => "volume-owner",
            Self::TunnelUnenforced => "tunnel-unenforced",
            Self::MountDrift => "mount-drift",
            Self::MountAttestationUnsupported => "mount-attestation-unsupported",
            Self::ControlSocketReachable => "control-socket-reachable",
            Self::StrictUnsupported => "strict-unsupported",
            Self::ContainerOwner => "container-owner",
            Self::NetworkUnexpressible => "network-unexpressible",
            Self::InvalidEnvironment => "invalid-environment",
            Self::HiddenPathUnrepresentable => "hidden-path-unrepresentable",
        }
    }

    /// One-line user action that can resolve this refusal.
    pub fn remediation(self) -> &'static str {
        match self {
            Self::ComposePolicy => {
                "remove the protected host path from the Compose file's binds, or choose a less restrictive [sandbox] profile"
            }
            Self::SealedHome => {
                "sealed profiles hide $HOME: move the mount or worktree out of $HOME, or use profile 'standard' (`thegn sandbox profile set standard`)"
            }
            Self::UnsafeMountPath => {
                "rename the mount path so it has no whitespace, quote, backslash or ':', or use the bwrap backend"
            }
            Self::SystemdMountPath => {
                "rename the mount path so systemd-run can express it, or use the bwrap backend"
            }
            Self::ComposeTarget => {
                "Compose needs the docker or podman backend: set [sandbox] backend to one of them"
            }
            Self::ComposeServiceMissing => {
                "name the service to enter (`service` in the devcontainer or [sandbox] Compose config)"
            }
            Self::HostnamePolicy => {
                "remove the hostname override, or choose a profile that allows it"
            }
            Self::MountUnresolvable => {
                "create the mount source or remove the mount from the config, then relaunch"
            }
            Self::VolumeOwner => {
                "a named volume belongs to another devcontainer: rename the volume in devcontainer.json, \
                 or remove the other volume after checking its contents"
            }
            Self::TunnelUnenforced => {
                "use profile 'standard' with [sandbox.vpn], or 'sealed' for no network"
            }
            Self::MountDrift => {
                "a mount source changed during launch (check for a symlink swap), then relaunch"
            }
            Self::MountAttestationUnsupported => {
                "use a Unix host with filesystem identity metadata support, or make the bind read-only"
            }
            Self::ControlSocketReachable => {
                "move [daemon] socket and $XDG_RUNTIME_DIR out of $HOME, the worktree and every sandbox mount (the default /run/user/<uid> is never mounted)"
            }
            Self::StrictUnsupported => {
                "use a backend that enforces every sealed control (bwrap or an OCI runtime), or choose a non-sealed profile with `thegn sandbox profile set standard`"
            }
            Self::ContainerOwner => {
                "another worktree's sandbox container has this container's name (worktree paths that differ only in punctuation or case share one): close that worktree's sandbox first, or rename one worktree directory"
            }
            Self::NetworkUnexpressible => {
                "apple `container` has no host network and cannot honour `network = \"none\"` (its internal network still reaches Mac services): use podman or docker for offline or sealed worktrees, or set `network = \"nat\"`"
            }
            Self::InvalidEnvironment => {
                "use environment variable names matching [A-Za-z_][A-Za-z0-9_]* and values without NUL bytes"
            }
            Self::HiddenPathUnrepresentable => {
                "rename the hidden path so its name is valid UTF-8, then relaunch"
            }
        }
    }
}

/// Structured, safe context for a refused sandbox launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub class: RefusalClass,
    pub backend: String,
    pub path: Option<String>,
    pub message: String,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Refusal {}

/// Why [`enter_argv`] refused to build a launch command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnterError {
    /// A named volume failed admission.
    Volume(VolumeAdmissionError),
    /// A policy or backend-specific launch refusal.
    Refused(Refusal),
}

impl std::fmt::Display for EnterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EnterError::Volume(e) => e.fmt(f),
            EnterError::Refused(refusal) => refusal.fmt(f),
        }
    }
}

impl EnterError {
    /// Render a stable refusal category, safe path context, and next action.
    pub fn remediation_hint(&self) -> String {
        match self {
            Self::Refused(refusal) => format!(
                "sandbox entry refused [{}]{}: {}",
                refusal.class.label(),
                match refusal.path.as_deref() {
                    // escape_debug keeps U+FFFD; spell it out so a lossy path is visible.
                    Some(path) => format!(
                        " at `{}`",
                        path.escape_debug().to_string().replace('\u{fffd}', "\\u{fffd}")
                    ),
                    None => String::new(),
                },
                refusal.class.remediation()
            ),
            Self::Volume(_) => "sandbox entry refused [volume-name]: rename the named volume to a plain name (letters, digits, '.', '_', '-')".into(),
        }
    }
}

impl std::error::Error for EnterError {}

/// Render an error chain for a user-visible surface, leading with the typed sandbox refusal's class and
/// remediation when the chain carries an [`EnterError`] (THE-306). Other errors render as `{error:#}`.
pub fn refusal_context(error: &anyhow::Error) -> String {
    match error
        .chain()
        .find_map(|cause| cause.downcast_ref::<EnterError>())
    {
        Some(refused) => format!("{}: {error:#}", refused.remediation_hint()),
        None => format!("{error:#}"),
    }
}

impl From<VolumeAdmissionError> for EnterError {
    fn from(e: VolumeAdmissionError) -> Self {
        EnterError::Volume(e)
    }
}

pub(crate) fn refusal(
    spec: &SandboxSpec,
    class: RefusalClass,
    path: Option<String>,
    message: String,
) -> EnterError {
    EnterError::Refused(Refusal {
        class,
        backend: spec.backend.label().to_string(),
        path,
        message,
    })
}

fn resolve_mount_source(host: &std::path::Path) -> std::io::Result<PathBuf> {
    if !host.is_absolute() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "local mount source must be absolute",
        ));
    }
    match host.canonicalize() {
        Ok(source) => Ok(source),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::symlink_metadata(host) {
                Err(metadata_error) if metadata_error.kind() == std::io::ErrorKind::NotFound => {}
                Err(metadata_error) => return Err(metadata_error),
                Ok(_) => return Err(error),
            }

            let mut ancestor = host.to_path_buf();
            let mut missing = Vec::new();
            loop {
                match std::fs::symlink_metadata(&ancestor) {
                    Ok(_) => {
                        let mut resolved = ancestor.canonicalize()?;
                        for component in missing.iter().rev() {
                            resolved.push(component);
                        }
                        return Ok(resolved);
                    }
                    Err(metadata_error)
                        if metadata_error.kind() == std::io::ErrorKind::NotFound =>
                    {
                        let Some(name) = ancestor.file_name() else {
                            return Err(error);
                        };
                        missing.push(name.to_os_string());
                        let Some(parent) = ancestor.parent() else {
                            return Err(error);
                        };
                        ancestor = parent.to_path_buf();
                    }
                    Err(metadata_error) => return Err(metadata_error),
                }
            }
        }
        Err(error) => Err(error),
    }
}

/// What [`bwrap_bind_dest`] decided for one bind destination.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DestFix {
    /// The destination resolves to itself, cannot be resolved, or lies under
    /// no visible root: unchanged.
    Keep,
    /// The destination (or an ancestor) is a symlink under a visible root:
    /// omit the bind. It is never re-pointed at the link's target.
    Drop,
}

/// Whether a local bind may land at its requested `dest`. `resolve`
/// canonicalizes a path (absent leaves resolved through their existing
/// ancestors). A destination that resolves to itself is kept, and so is one
/// under no visible root: bwrap creates an absent mount point as real
/// directories in the new root, so the host's symlink is never met there and
/// the path-visible alias (`--chdir`, `$PWD`, `$HOME`) keeps working. One under
/// the tightest visible root that resolves elsewhere than the root's own
/// resolution joined with the remainder is dropped (fail closed): symlinked
/// bind paths are skipped, never followed, so a link can never turn a bind into
/// one over an arbitrary host tree.
fn bwrap_bind_dest(
    dest: &std::path::Path,
    roots: &[PathBuf],
    resolve: &dyn Fn(&std::path::Path) -> Option<PathBuf>,
) -> DestFix {
    let Some(resolved) = resolve(dest) else {
        return DestFix::Keep;
    };
    if resolved == dest {
        return DestFix::Keep;
    }
    // bwrap creates an absent mount point as real directories in the new root,
    // so only a destination under an already-visible root can meet the host's
    // symlink there. Anything else keeps its path-visible alias (`--chdir`,
    // `$PWD` and `$HOME` name the alias).
    let Some(root) = roots
        .iter()
        .filter(|root| root.as_path() != dest && dest.starts_with(root.as_path()))
        .max_by_key(|root| root.components().count())
    else {
        return DestFix::Keep;
    };
    // Only a symlink BELOW the covering root drops the bind: a root that is
    // itself reached through a link (`/home -> /var/home`) is judged as its
    // own mount, and a dest under it keeps its path when it resolves to the
    // same place under the root's canonical form.
    let below_root_link_free = dest.strip_prefix(root).is_ok_and(|rel| {
        resolve(root).is_some_and(|root_resolved| resolved == root_resolved.join(rel))
    });
    if below_root_link_free {
        return DestFix::Keep;
    }
    DestFix::Drop
}

/// Apply [`bwrap_bind_dest`] to every bind of a local bwrap/systemd view,
/// dropping (never rewriting) a bind whose destination is symlinked under a
/// visible root. The visible roots for one mount are every OTHER mount's
/// destination that strictly contains it (a duplicate destination is not a
/// root for itself), plus the bwrap substrate (bwrap) or the host root
/// (systemd, which sees the host fs).
fn fix_bind_dests(view: &mut SandboxSpec, resolve: &dyn Fn(&std::path::Path) -> Option<PathBuf>) {
    let base: Vec<PathBuf> = match view.backend.profile().family {
        BackendFamily::Systemd => vec![PathBuf::from("/")],
        _ => BWRAP_SUBSTRATE.iter().map(PathBuf::from).collect(),
    };
    let dests: Vec<PathBuf> = view.mounts.iter().map(|m| PathBuf::from(&m.dest)).collect();
    let mut keep = vec![true; view.mounts.len()];
    for (index, mount) in view.mounts.iter().enumerate() {
        let roots: Vec<PathBuf> = base
            .iter()
            .cloned()
            .chain(
                dests
                    .iter()
                    .enumerate()
                    .filter(|(other, _)| *other != index)
                    .map(|(_, d)| d.clone()),
            )
            .collect();
        match bwrap_bind_dest(std::path::Path::new(&mount.dest), &roots, resolve) {
            DestFix::Keep => {}
            DestFix::Drop => {
                warn_dropped_mount_once(
                    &mount.dest,
                    &mount.dest,
                    "symlinked path; not bound in the sandbox",
                );
                keep[index] = false;
            }
        }
    }
    let mut index = 0;
    view.mounts.retain(|_| {
        let k = keep[index];
        index += 1;
        k
    });
}

/// The spec as it will actually be launched. For a sealed spec this drops every
/// mount whose host path or destination lies inside the credential deny list
/// (or whose allowlist target was retargeted since resolution) — whoever added
/// it and whenever: bundle identities, agent provider homes, cache injectors all
/// run AFTER the resolver, so this is the single chokepoint every launcher goes
/// through. The managed per-account dirs are the only named exception.
pub fn sealed_view(spec: &SandboxSpec) -> std::borrow::Cow<'_, SandboxSpec> {
    let Some(home) = spec.seal_home.as_deref().filter(|h| !h.is_empty()) else {
        return std::borrow::Cow::Borrowed(spec);
    };
    let home = std::path::Path::new(home);
    let allow_issue_handoff = spec.backend == Backend::Bwrap && spec.placement.is_local();
    sealed_view_with(spec, |m| {
        crate::sandbox_mounts::sealed_mount_still_ok_for_worktree(
            m,
            home,
            &spec.worktree,
            allow_issue_handoff,
        )
    })
}

/// [`sealed_view`] with the per-mount verdict injected. The verdict canonicalizes
/// paths (filesystem I/O), so it is evaluated exactly once per mount: the
/// verdicts decide both whether the spec is borrowed and which mounts survive.
fn sealed_view_with(
    spec: &SandboxSpec,
    mut still_ok: impl FnMut(&Mount) -> bool,
) -> std::borrow::Cow<'_, SandboxSpec> {
    let keep: Vec<bool> = spec.mounts.iter().map(&mut still_ok).collect();
    if keep.iter().all(|keep| *keep) {
        return std::borrow::Cow::Borrowed(spec);
    }
    // Warn once per path per process, and never for the built-in agent-config
    // carve (`~/.claude`/`~/.codex`), which a sealed launch always drops.
    for (m, _) in spec.mounts.iter().zip(&keep).filter(|(_, keep)| !**keep) {
        if !crate::sandbox_mounts::is_builtin_agent_carve(&m.host) {
            warn_dropped_mount_once(
                &m.host,
                &m.host,
                "sealed profile mount reaches a protected $HOME path",
            );
        }
    }
    let mut v = spec.clone();
    let mut verdicts = keep.into_iter();
    v.mounts.retain(|_| verdicts.next().unwrap_or(true));
    std::borrow::Cow::Owned(v)
}

/// The refusal message when the backend cannot express the spec's network mode.
///
/// Apple `container` has neither a `host` nor a `none` network keyword: `none`
/// is read as a network *name*, and there is no host-network mode at all. Apple
/// `none` also stays refused while its internal network still reaches services
/// bound on the Mac; only V-AC-02 evidence proving no internet **and** no host
/// route lifts that (WS05-P0-02, owner decision O21).
pub(crate) fn network_unexpressible_refusal(spec: &SandboxSpec) -> Option<String> {
    if spec.backend != Backend::Apple {
        return None;
    }
    let message = match spec.network {
        Network::None | Network::Allowlist => format!(
            "the `{}` backend cannot express `network = \"none\"`: Apple's internal network still reaches your Mac's services, so thegn cannot honour `network = \"none\"` on apple; use podman or docker, whose `--network none` has no interface",
            spec.backend.label()
        ),
        Network::Host => format!(
            "the `{}` backend cannot express `network = \"host\"`: apple `container` has no host network; use `nat`",
            spec.backend.label()
        ),
        Network::Nat => return None,
    };
    Some(message)
}

/// Every launch gate in one place: volume admission, the sealed deny filter and
/// `$HOME` gate, and the OCI `-v` path syntax check.
fn launchable(spec: &SandboxSpec) -> Result<std::borrow::Cow<'_, SandboxSpec>, EnterError> {
    launchable_guarded(
        spec,
        &crate::sandbox_control_guard::control_dirs(),
        &crate::sandbox_control_guard::protected_dirs(),
    )
}

/// Validate the policy and mount plan that sandbox entry will enforce, without
/// starting a runtime or creating a container.
pub fn admit_launch_plan(spec: &SandboxSpec) -> Result<(), EnterError> {
    launchable(spec).map(|_| ())
}

fn launchable_guarded<'a>(
    spec: &'a SandboxSpec,
    control_dirs: &[std::path::PathBuf],
    protected_dirs: &[std::path::PathBuf],
) -> Result<std::borrow::Cow<'a, SandboxSpec>, EnterError> {
    validate_hidden_paths(spec)?;
    admit_volumes(spec)?;
    if let Some(message) = compose_policy_refusal(spec) {
        return Err(refusal(spec, RefusalClass::ComposePolicy, None, message));
    }
    if let Some(message) = hostname_policy_refusal_with(HOSTNAME_RULES, spec) {
        return Err(refusal(spec, RefusalClass::HostnamePolicy, None, message));
    }
    // Apple `container run` takes `--network <name>` only: `--network none`
    // names a network rather than removing it, and there is no host-network
    // mode at all. Refuse both before any argv (and before the sealed strict
    // gate, so a sealed Apple launch names the real reason) instead of
    // launching with an unknown network or inventing a `host` one.
    if let Some(message) = network_unexpressible_refusal(spec) {
        return Err(refusal(
            spec,
            RefusalClass::NetworkUnexpressible,
            None,
            message,
        ));
    }
    if let Some(message) = crate::sandbox_floor::strict_gate(spec) {
        return Err(refusal(
            spec,
            RefusalClass::StrictUnsupported,
            None,
            message,
        ));
    }
    tunnel_admission(spec)?;
    oci_control_socket_refusal(spec, control_dirs, protected_dirs)?;
    let mut view = if !spec.backend.is_oci() && spec.compose.is_some() {
        let mut owned = spec.clone();
        owned.compose = None;
        std::borrow::Cow::Owned(sealed_view(&owned).into_owned())
    } else {
        sealed_view(spec)
    };
    let mut canonical_view = view.into_owned();
    let mut keep_mount = vec![true; canonical_view.mounts.len()];
    if spec.placement.is_local() {
        for (index, mount) in canonical_view.mounts.iter_mut().enumerate() {
            match resolve_mount_source(std::path::Path::new(&mount.host)) {
                Ok(source) => {
                    // Validate and emit the same host identity while preserving the
                    // path-visible destination used by bwrap, OCI, and systemd.
                    mount.host = source.to_string_lossy().into_owned();
                }
                Err(error) if mount.cache => {
                    keep_mount[index] = false;
                    tracing::warn!(
                        target: "thegn::sandbox",
                        source = %mount.host,
                        dest = %mount.dest,
                        %error,
                        "omitting unresolvable cache mount"
                    );
                }
                Err(error) => {
                    return Err(refusal(
                        spec,
                        RefusalClass::MountUnresolvable,
                        Some(mount.dest.clone()),
                        format!(
                            "sandbox mount source `{}` (destination `{}`) cannot be resolved: {error}; refusing to launch with an unverified mount",
                            mount.host, mount.dest
                        ),
                    ));
                }
            }
        }
    }
    let mut index = 0;
    canonical_view.mounts.retain(|_| {
        let keep = keep_mount[index];
        index += 1;
        keep
    });
    // bwrap refuses a symlink destination ("Can't mount on symlink
    // destination"), so a local bwrap/systemd bind whose destination (or an
    // ancestor) is a symlink under a visible root is skipped with a warning
    // instead of aborting the launch. It is never followed to its target (that
    // could widen the sandbox). OCI destinations are container paths and are
    // left alone.
    if spec.placement.is_local()
        && matches!(
            canonical_view.backend.profile().family,
            BackendFamily::Bwrap | BackendFamily::Systemd
        )
    {
        fix_bind_dests(&mut canonical_view, &|p| resolve_mount_source(p).ok());
    }
    view = std::borrow::Cow::Owned(canonical_view);
    if let Some(m) = crate::sandbox_floor::home_gate(&view) {
        return Err(refusal(
            spec,
            RefusalClass::SealedHome,
            sealed_home_offending_path(&view),
            m,
        ));
    }
    if view.backend.profile().family == BackendFamily::Oci
        && let Some(m) = view.mounts.iter().find(|m| {
            crate::sandbox_mounts::mount_path_unsafe(&m.host)
                || crate::sandbox_mounts::mount_path_unsafe(&m.dest)
        })
    {
        return Err(refusal(
            spec,
            RefusalClass::UnsafeMountPath,
            Some(m.dest.clone()),
            format!(
                "OCI mount `{}` contains whitespace, a quote, a backslash or ':' which a `-v` \
                 spec cannot express safely",
                m.dest
            ),
        ));
    }
    // `[sandbox] volumes` are emitted as `-v <name>:<dest>` too; a destination
    // like `/data:ro,exec` would smuggle extra `-v` options past the gate above.
    // The name is admitted by `admit_volumes`; the destination is checked here.
    if view.backend.profile().family == BackendFamily::Oci
        && let Some((_, dest)) = view
            .volumes
            .iter()
            .find(|(_, dest)| crate::sandbox_mounts::mount_path_unsafe(dest))
    {
        return Err(refusal(
            spec,
            RefusalClass::UnsafeMountPath,
            Some(dest.clone()),
            format!(
                "OCI volume destination `{dest}` contains whitespace, a quote, a backslash or ':' \
                 which a `-v` spec cannot express safely"
            ),
        ));
    }
    if view.backend.profile().family == BackendFamily::Systemd {
        systemd_mount_props(&view).map_err(|message| {
            refusal(
                spec,
                RefusalClass::SystemdMountPath,
                systemd_unsafe_mount_path(&view),
                message,
            )
        })?;
    }
    Ok(view)
}

/// Refuse a sandbox whose hidden host paths cannot be represented losslessly
/// in backend arguments. Host preparation calls this before reusing a cached
/// runtime failure, because this is a policy decision rather than a probe miss.
pub fn validate_hidden_paths(spec: &SandboxSpec) -> Result<(), EnterError> {
    if let Some(path) = spec
        .hidden_paths
        .iter()
        .find(|path| path.to_str().is_none())
    {
        let display = path.to_string_lossy().into_owned();
        return Err(refusal(
            spec,
            RefusalClass::HiddenPathUnrepresentable,
            Some(display),
            "a hidden host path cannot be expressed losslessly by sandbox backend arguments"
                .to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
fn launchable_with<'a>(
    spec: &'a SandboxSpec,
    control_dirs: &[std::path::PathBuf],
) -> Result<std::borrow::Cow<'a, SandboxSpec>, EnterError> {
    launchable_guarded(spec, control_dirs, &[])
}

fn oci_control_socket_refusal(
    spec: &SandboxSpec,
    control_dirs: &[std::path::PathBuf],
    protected_dirs: &[std::path::PathBuf],
) -> Result<(), EnterError> {
    if spec.placement.is_local()
        && spec.backend.is_oci()
        && !matches!(spec.file_access, FileAccess::All | FileAccess::Host)
    {
        let host_mounts: Vec<(std::path::PathBuf, std::path::PathBuf)> = spec
            .mounts
            .iter()
            .map(|mount| {
                (
                    std::path::PathBuf::from(&mount.host),
                    std::path::PathBuf::from(&mount.dest),
                )
            })
            .collect();
        let mount_refs: Vec<(&std::path::Path, &std::path::Path)> = host_mounts
            .iter()
            .map(|(host, dest)| (host.as_path(), dest.as_path()))
            .collect();
        let (mapped_control_dirs, unresolved_exposure) =
            crate::sandbox_control_guard::in_sandbox_paths(control_dirs, &mount_refs);
        let visible_roots: Vec<&std::path::Path> =
            host_mounts.iter().map(|(_, dest)| dest.as_path()).collect();
        if let Some(exposure) = unresolved_exposure
            .or_else(|| {
                crate::sandbox_control_guard::mount_inside_control_dir(control_dirs, &mount_refs)
            })
            .or_else(|| {
                crate::sandbox_control_guard::exposure(&mapped_control_dirs, &visible_roots)
            })
        {
            return Err(refusal(
                spec,
                RefusalClass::ControlSocketReachable,
                Some(exposure.control_dir.display().to_string()),
                format!(
                    "daemon control directory {} is visible through sandbox mount {}; OCI mounts are fixed when the container is created",
                    exposure.control_dir.display(),
                    exposure.visible_through.display()
                ),
            ));
        }

        let writable_mounts: Vec<(std::path::PathBuf, std::path::PathBuf)> = spec
            .mounts
            .iter()
            .filter(|mount| !mount.ro)
            .map(|mount| {
                (
                    std::path::PathBuf::from(&mount.host),
                    std::path::PathBuf::from(&mount.dest),
                )
            })
            .collect();
        let writable_refs: Vec<(&std::path::Path, &std::path::Path)> = writable_mounts
            .iter()
            .map(|(host, dest)| (host.as_path(), dest.as_path()))
            .collect();
        let (mapped_protected, unresolved_protected) =
            crate::sandbox_control_guard::in_sandbox_paths(protected_dirs, &writable_refs);
        let writable_roots: Vec<&std::path::Path> = writable_mounts
            .iter()
            .map(|(_, dest)| dest.as_path())
            .collect();
        if let Some(exposure) = unresolved_protected
            .or_else(|| {
                crate::sandbox_control_guard::mount_inside_control_dir(
                    protected_dirs,
                    &writable_refs,
                )
            })
            .or_else(|| crate::sandbox_control_guard::exposure(&mapped_protected, &writable_roots))
        {
            return Err(refusal(
                spec,
                RefusalClass::ControlSocketReachable,
                Some(exposure.control_dir.display().to_string()),
                format!(
                    "thegn state directory {} (the control locator) is writable through sandbox mount {}; OCI mounts are fixed when the container is created",
                    exposure.control_dir.display(),
                    exposure.visible_through.display()
                ),
            ));
        }
    }
    Ok(())
}

/// Refusal for a Compose-backed OCI launch whose requested restrictions Compose
/// cannot apply. Reused by the candidate walk so a miss cannot fall through to
/// a host shell.
pub fn compose_policy_refusal(spec: &SandboxSpec) -> Option<String> {
    // Backends that cannot run Compose at all get the more specific
    // `ComposeTarget` refusal from `ComposeTarget::for_spec`, not a policy one.
    (matches!(
        spec.backend,
        Backend::Docker | Backend::Podman | Backend::PodmanRootful
    ) && spec.compose_spec().is_some()
        && compose_cannot_enforce(spec))
    .then(|| {
        "Compose cannot enforce the requested sandbox restrictions on OCI backends: \
         read_only_root, no_new_privileges, pids_limit, dropped capabilities, sealed home, \
         host or disabled networking, network filters, egress policy, oci_runtime, \
         per-pane CPU/memory/high-water/swap limits, capability additions, \
         port mappings, GPU access, sandbox volumes, and VPN. \
         Remove the conflicting restriction or Compose config."
            .to_string()
    })
}

// Aggregate ceilings (`cpu_total`, `memory_total`, `memory_swap_total`) are
// not listed: they live on thegn's shared host slice, which no OCI container
// joins, Compose or not, and the automatic CPU ceiling is on by default.
fn compose_cannot_enforce(spec: &SandboxSpec) -> bool {
    spec.read_only_root
        || spec.no_new_privileges
        || spec.pids_limit.is_some()
        || !spec.drop_capabilities.is_empty()
        || !spec.add_capabilities.is_empty()
        || spec.seal_home.is_some()
        || matches!(
            spec.network,
            Network::Host | Network::None | Network::Allowlist
        )
        || !spec.network_allow.is_empty()
        || !spec.network_block.is_empty()
        || spec.egress.is_some()
        || spec.oci_runtime.is_some()
        || spec.limits.cpu.is_some()
        || spec.limits.memory.is_some()
        || crate::sandbox_cpucap::resolve_memory_high(&spec.limits).is_some()
        || crate::sandbox_cpucap::resolve_memory_swap(&spec.limits).is_some()
        || !spec.ports.is_empty()
        || spec.gpu.is_some()
        || !spec.volumes.is_empty()
        || spec.vpn.is_some()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostnameRulesPolicy {
    /// Launch, and warn that the lists are not enforced.
    WarnUnenforced,
    Refuse,
}

/// SD-3 (THE-799, owner decision O14): hostname lists warn as unenforced and
/// the launch proceeds, until the WS04 egress allowlist exists. Flip to
/// `Refuse` for the fail-closed design; one line.
pub const HOSTNAME_RULES: HostnameRulesPolicy = HostnameRulesPolicy::WarnUnenforced;

/// Whether a placement lowers `network_allow`/`network_block` to a provider
/// egress policy API (Sprites, Vercel). Every other placement leaves the lists
/// unenforced.
fn placement_lowers_hostname_rules(placement: &Placement) -> bool {
    match placement {
        Placement::Provider(p) => crate::config::EnvProviderKind::of(&p.provider).egress_api(),
        Placement::Local | Placement::Ssh(_) | Placement::K8s(_) | Placement::AgentOnly { .. } => {
            false
        }
    }
}

/// The warning for a provider environment whose kind has no egress policy
/// API, so its `network_allow`/`network_block` lists are not enforced.
pub fn provider_rules_unenforced_note(provider: &str) -> String {
    format!(
        "env provider '{provider}': network_allow/network_block are NOT enforced: this provider \
         has no egress policy API; set `network = \"none\"` in the env sandbox or remove the lists"
    )
}

pub fn lower_universal_deny(network: Network, block: &[String]) -> Network {
    if block.iter().any(|rule| rule.trim() == "*") {
        Network::None
    } else {
        network.resolved()
    }
}

pub fn hostname_rules_active(network: Network, allow: &[String], block: &[String]) -> bool {
    network.resolved() != Network::None && (!allow.is_empty() || !block.is_empty())
}

pub fn hostname_rules_note_for(
    network: Network,
    allow: &[String],
    block: &[String],
    backend: Backend,
    placement: &Placement,
) -> Option<String> {
    if !hostname_rules_active(network, allow, block) {
        return None;
    }
    // Only a provider with an egress policy API lowers these rules (THE-534);
    // it applies and reads the policy back before handoff.
    if placement_lowers_hostname_rules(placement) {
        return None;
    }
    if let Placement::Provider(p) = placement {
        return Some(provider_rules_unenforced_note(&p.provider));
    }
    Some(format!(
        "sandbox {}: network_allow/network_block are advisory: no backend enforces hostname \
         rules (direct IPs and other resolvers are unaffected); set `network = \"none\"` to deny \
         egress, or remove the lists",
        backend.label()
    ))
}

pub fn hostname_rules_note(spec: &SandboxSpec) -> Option<String> {
    hostname_rules_note_for(
        spec.network,
        &spec.network_allow,
        &spec.network_block,
        spec.backend,
        &spec.placement,
    )
}

fn hostname_policy_refusal_with(policy: HostnameRulesPolicy, spec: &SandboxSpec) -> Option<String> {
    if policy == HostnameRulesPolicy::WarnUnenforced
        || !hostname_rules_active(spec.network, &spec.network_allow, &spec.network_block)
        || placement_lowers_hostname_rules(&spec.placement)
        || matches!(spec.placement, Placement::K8s(_))
    {
        return None;
    }
    if let Placement::Provider(p) = &spec.placement {
        return Some(provider_rules_unenforced_note(&p.provider));
    }
    Some(format!(
        "`network_allow`/`network_block` are advisory hostname rules, which are not enforced by the \
         `{}` backend; set `network = \"none\"` or remove the lists",
        spec.backend.label()
    ))
}

/// The portable Thegn named-volume lexical policy. A source must begin with
/// ASCII alphanumeric, be at least two bytes, and contain only ASCII letters,
/// digits, `_`, `-`, or `.`. This rejects bind/path and option syntax without
/// filesystem access or path normalization.
pub fn validate_volume_name(name: &str) -> Result<(), VolumeAdmissionError> {
    validate_volume_name_at(0, name)
}

fn validate_volume_name_at(pair_index: usize, name: &str) -> Result<(), VolumeAdmissionError> {
    let error = |reason| VolumeAdmissionError {
        pair_index,
        name_len: name.len(),
        reason,
    };
    if name.is_empty() {
        return Err(error(VolumeNameReason::Empty));
    }
    if name.len() < 2 {
        return Err(error(VolumeNameReason::TooShort));
    }
    if !name.as_bytes()[0].is_ascii_alphanumeric() {
        return Err(error(VolumeNameReason::InvalidFirstByte));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(error(VolumeNameReason::InvalidByte));
    }
    Ok(())
}

/// Admit the fully composed spec before any backend argv, secret-file, VPN, or
/// container side effect. `None` remains the separate disabled/host sentinel.
pub fn admit_volumes(spec: &SandboxSpec) -> Result<(), VolumeAdmissionError> {
    admit_volume_sources(spec.volumes.iter().map(|(name, _dest)| name.as_str()))
}

/// Admit configured volume sources before backend resolution. This is kept
/// separate from [`admit_volumes`] because a resolver may return `None`, in
/// which case there is no [`SandboxSpec`] to validate before the caller's host
/// fallback. The caller decides whether the configured sandbox is enabled;
/// an explicit `none`/disabled configuration remains its own host policy.
pub fn admit_volume_sources<'a, I>(sources: I) -> Result<(), VolumeAdmissionError>
where
    I: IntoIterator<Item = &'a str>,
{
    for (pair_index, name) in sources.into_iter().enumerate() {
        validate_volume_name_at(pair_index, name)?;
    }
    Ok(())
}

impl SandboxSpec {
    /// The aggregated [`Capabilities`](crate::capabilities::Capabilities) of this
    /// resolved spec — what it can project/enforce/observe/snapshot — so callers
    /// ask one value instead of re-deriving `is_oci`/profile/placement booleans.
    pub fn capabilities(&self) -> crate::capabilities::Capabilities {
        crate::capabilities::Capabilities::derive(self)
    }

    /// The decoded compose declaration, if this spec is compose-backed.
    pub fn compose_spec(&self) -> Option<crate::sandbox_compose::ComposeSpec> {
        self.compose
            .as_deref()
            .map(crate::sandbox_compose::ComposeSpec::decode)
    }
}

/// A resolved, identity-bearing VPN attachment request for one sandbox. Pure
/// data assembled by [`build_vpn_spec`]; secrets-refs in `params` are left
/// **unresolved** here and dereferenced only at bring-up time in `thegn-svc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VpnSpec {
    pub provider: VpnProviderKind,
    pub mode: VpnMode,
    pub on_error: VpnOnError,
    pub dns_mode: VpnDnsMode,
    pub ready_timeout: Duration,
    /// Request an ephemeral node identity (auto-deregisters on teardown) where
    /// the provider supports it.
    pub ephemeral: bool,
    /// Sidecar image override; `None` = the provider's default image.
    pub sidecar_image: Option<String>,
    /// Node/peer name in the overlay (defaults to the container name).
    pub hostname: String,
    /// The profile asked for the tunnel to be the ONLY route (`sealed-tunnel`); thegn cannot enforce
    /// that yet, so launch admission refuses such a spec.
    pub tunnel_only: bool,
    /// The selected provider's configuration (still carrying secrets-refs).
    pub params: VpnParams,
}

/// Provider-specific VPN parameters, mirroring the `[sandbox.vpn.<provider>]`
/// sub-tables. Headscale reuses [`VpnParams::Tailscale`] (the `provider` field
/// on [`VpnSpec`] distinguishes them; Headscale just requires `login_server`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VpnParams {
    Tailscale(TailscaleConfig),
    Wireguard(WireguardConfig),
    Openvpn(OpenvpnConfig),
    Netbird(NetbirdConfig),
    Zerotier(ZerotierConfig),
    Custom(CustomVpnConfig),
}

/// Resolve a `[sandbox.vpn]` config block into a [`VpnSpec`] for the worktree
/// container named `name`, reconciling with the hardening `profile`.
///
/// Returns `None` when no provider is configured, or when the active profile
/// refuses a tunnel (plain `sealed`: a tunnel would contradict its no-network /
/// no-caps contract). A `sealed-tunnel` request is recorded as tunnel-only and
/// refused at launch admission until thegn can enforce an exclusive tunnel route.
pub fn build_vpn_spec(cfg: &VpnConfig, name: &str, profile: SandboxProfile) -> Option<VpnSpec> {
    if !cfg.is_enabled() {
        return None;
    }
    if !profile.permits_vpn() {
        msg::warn(&format!(
            "sandbox: profile '{profile}' forbids a VPN tunnel (network=none, all \
             capabilities dropped); ignoring [sandbox.vpn]. Use 'sealed-tunnel' for a \
             tunnel-only worktree, or 'standard'.",
        ));
        return None;
    }
    let params = match cfg.provider {
        VpnProviderKind::None => return None,
        VpnProviderKind::Tailscale | VpnProviderKind::Headscale => {
            VpnParams::Tailscale(cfg.tailscale.clone())
        }
        VpnProviderKind::Wireguard => VpnParams::Wireguard(cfg.wireguard.clone()),
        VpnProviderKind::Openvpn => VpnParams::Openvpn(cfg.openvpn.clone()),
        VpnProviderKind::Netbird => VpnParams::Netbird(cfg.netbird.clone()),
        VpnProviderKind::Zerotier => VpnParams::Zerotier(cfg.zerotier.clone()),
        VpnProviderKind::Custom => VpnParams::Custom(cfg.custom.clone()),
    };
    // A per-provider hostname overrides the container-name default.
    let hostname = match &params {
        VpnParams::Tailscale(t) if !t.hostname.trim().is_empty() => t.hostname.clone(),
        VpnParams::Netbird(n) if !n.hostname.trim().is_empty() => n.hostname.clone(),
        _ => name.to_string(),
    };
    let hostname = bounded_vpn_hostname(&hostname);
    Some(VpnSpec {
        provider: cfg.provider,
        mode: cfg.mode,
        on_error: cfg.on_error,
        // Reserved `filter-front` survives the lenient load (so validation can
        // name it) but behaves as `tunnel` at runtime, fingerprint included.
        dns_mode: if crate::seam::Kind::is_reserved(cfg.dns) {
            VpnDnsMode::Tunnel
        } else {
            cfg.dns
        },
        ready_timeout: Duration::from_secs(cfg.ready_timeout_secs),
        ephemeral: cfg.ephemeral,
        sidecar_image: {
            let t = cfg.sidecar_image.trim();
            (!t.is_empty()).then(|| t.to_string())
        },
        hostname,
        tunnel_only: profile == SandboxProfile::SealedTunnel,
        params,
    })
}

fn bounded_vpn_hostname(hostname: &str) -> String {
    if hostname.len() <= 63 {
        return hostname.to_string();
    }
    let prefix = sandbox_name_prefix(hostname, 20);
    let digest = compact_name_digest(b"thegn.vpn-hostname.v1\0", hostname.as_bytes());
    format!("{prefix}-{digest}")
}

/// Refusal message for a tunnel-only VPN request that cannot be enforced.
pub const TUNNEL_ONLY_REFUSAL: &str = "sandbox profile 'sealed-tunnel' promises the VPN tunnel is the only network route, but thegn cannot enforce a tunnel-only datapath yet (direct egress would remain possible beside the sidecar or proxy); refusing to launch. Use profile 'standard' with [sandbox.vpn] for a tunnel that is not exclusive, or 'sealed' for no network.";

/// Refuse a tunnel-only VPN request until the runtime can enforce that no
/// direct egress route exists beside the VPN tunnel.
pub fn tunnel_admission(spec: &SandboxSpec) -> Result<(), EnterError> {
    if spec.vpn.as_ref().is_some_and(|vpn| vpn.tunnel_only) {
        return Err(refusal(
            spec,
            RefusalClass::TunnelUnenforced,
            None,
            TUNNEL_ONLY_REFUSAL.into(),
        ));
    }
    Ok(())
}

/// Build the sandbox spec for a worktree (described by its `GitLoc`), or `None`
/// to run on the host (sandbox disabled, or the chain resolved to `none`). The
/// location drives both remote-ness (transport) and how git metadata is probed.
/// Emits a warning when it falls back per `on_missing`; `Err` = `on_missing =
/// "fail"` and nothing in the whole chain is usable — the caller refuses its own
/// pane or command.
pub fn resolve(
    cfg: &SandboxConfig,
    loc: &GitLoc,
    name: &str,
) -> Result<Option<SandboxSpec>, SandboxMissing> {
    resolve_scoped(cfg, loc, name, cfg.profile)
}

/// Like [`resolve`] but with an explicit hardening [`SandboxProfile`], for
/// callers that need a preset other than the config's `profile`.
pub fn resolve_scoped(
    cfg: &SandboxConfig,
    loc: &GitLoc,
    name: &str,
    profile: SandboxProfile,
) -> Result<Option<SandboxSpec>, SandboxMissing> {
    let placement = placement_from_loc(cfg, loc);
    resolve_placed(cfg, loc, name, profile, placement)
}

/// Like [`resolve_scoped`] but with an explicit [`Placement`]. This is the seam
/// the named-environment layer ([`crate::env`]) drives: it resolves where a
/// worktree runs (local / ssh / k8s / provider) and hands the placement in,
/// instead of letting `[sandbox.remote]` + the `GitLoc` decide. The default
/// callers ([`resolve`]/[`resolve_scoped`]) derive the placement from the loc so
/// existing behavior is unchanged. `Err` as for [`resolve`].
pub fn resolve_placed(
    cfg: &SandboxConfig,
    loc: &GitLoc,
    name: &str,
    profile: SandboxProfile,
    placement: Placement,
) -> Result<Option<SandboxSpec>, SandboxMissing> {
    resolve_placed_with(cfg, loc, name, profile, placement, Fallthrough::Chain)
}

/// [`resolve_placed`] that answers for `cfg.backend` **only** — no degrade into
/// `backend_chain`, no host-fallback message. For the spawn path, which iterates
/// the chain itself; see [`Fallthrough::Exact`] for why composing the two walks
/// was an N² probe storm.
pub fn resolve_placed_exact(
    cfg: &SandboxConfig,
    loc: &GitLoc,
    name: &str,
    profile: SandboxProfile,
    placement: Placement,
) -> Option<SandboxSpec> {
    // Under `Exact` the caller owns the chain and the `on_missing = "fail"`
    // decision. An `Err` can only come from `auto` (which walks the chain in any
    // mode); failing closed to "not usable" is right for it.
    resolve_placed_with(cfg, loc, name, profile, placement, Fallthrough::Exact)
        .ok()
        .flatten()
}

fn passthrough_key_allowed_for_placement(placement: &Placement, key: &str) -> bool {
    placement.is_local()
        || !crate::account::providers()
            .iter()
            .any(|provider| provider.home_env == key)
}

/// Warn once per path when a USER-authored `[sandbox] mounts` entry is dropped.
/// Built-in defaults are listed by `thegn doctor` instead.
fn warn_dropped_mount_once(raw: &str, host: &str, reason: &str) {
    use std::sync::{Mutex, OnceLock};
    if SandboxConfig::default().mounts.iter().any(|d| d == raw) {
        return;
    }
    static SEEN: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    let seen = SEEN.get_or_init(Default::default);
    let first = seen
        .lock()
        .map(|mut s| s.insert(host.to_string()))
        .unwrap_or(false);
    if first {
        tracing::warn!(
            target: "thegn::sandbox",
            path = %host,
            reason = %reason,
            "dropping [sandbox] mounts entry"
        );
    }
}

/// Per-repo merge-target lookup for the `[sandbox.git]` mount plan: given the
/// repo's main checkout, the configured `merge_queue.target_branch` (per-repo
/// overlay applied). Core has no [`crate::config::Config`] here, so the host
/// registers one via [`set_merge_target_lookup`]; until then the target is
/// treated as `auto` (the repository's default branch).
pub type MergeTargetLookup = Box<dyn Fn(&std::path::Path) -> Option<String> + Send + Sync>;

static MERGE_TARGET_LOOKUP: std::sync::OnceLock<MergeTargetLookup> = std::sync::OnceLock::new();

/// Register the per-repo merge-target lookup (first registration wins).
pub fn set_merge_target_lookup(lookup: MergeTargetLookup) {
    if MERGE_TARGET_LOOKUP.set(lookup).is_err() {
        tracing::debug!(
            target: "thegn::sandbox",
            "merge-target lookup already registered; keeping the first"
        );
    }
}

/// What the git mount plan needs to know about a local linked worktree.
#[derive(Debug, Clone, Default)]
pub(crate) struct GitProbe {
    /// The git common dir (`<repo>/.git`).
    pub(crate) common: PathBuf,
    /// The worktree's own git dir (`<common>/worktrees/<name>`), when linked.
    pub(crate) admin: Option<PathBuf>,
    /// The checked-out branch (`None` when detached).
    pub(crate) branch: Option<String>,
    /// The merge target (`auto` resolved to the default branch), when known.
    pub(crate) target: Option<String>,
    /// The repository's default branch, when known (never `HEAD`).
    pub(crate) default: Option<String>,
    /// `core.ignorecase`, or `true` when the probe failed so ref policy is
    /// conservative; case-insensitive comparisons then protect shared refs.
    pub(crate) ignore_case: bool,
    /// `objects/info/alternates` lists at least one non-comment path (read
    /// before the read-only pin creates the file empty).
    pub(crate) alternates_nonempty: bool,
    /// The borrowed object directories named by `objects/info/alternates`.
    pub(crate) alternates: Vec<String>,
    /// An entry directly under `<common>/objects` is a symlink.
    pub(crate) objects_symlinks: bool,
    /// `<admin>/commondir` resolves outside the common dir.
    pub(crate) commondir_outside: bool,
    /// The host's effective commit identity for this repo (validated), handed
    /// to the sandbox as `GIT_AUTHOR_*`/`GIT_COMMITTER_*`: the shared
    /// `.git/config` is read-only under `[sandbox.git]` and the global
    /// gitconfig may be unreachable from the sandbox `$HOME`.
    pub(crate) identity: crate::git_identity::GitIdentity,
}

/// Object-store integrity facts for `probe_git`: the borrowed alternates
/// paths, whether `objects/` is or holds a symlink, and whether `commondir`
/// points outside the common dir. A few `read`/`stat` calls, no git
/// subprocess.
fn probe_object_store(
    common: &std::path::Path,
    admin: Option<&std::path::Path>,
) -> (Vec<String>, bool, bool) {
    let alternates: Vec<String> = std::fs::read_to_string(common.join("objects/info/alternates"))
        .map(|text| {
            text.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let objects = common.join("objects");
    let objects_symlinks = std::fs::symlink_metadata(&objects).is_ok_and(|m| m.is_symlink())
        || std::fs::read_dir(&objects).is_ok_and(|rd| {
            rd.flatten()
                .any(|e| e.file_type().is_ok_and(|t| t.is_symlink()))
        });
    // `common` is what git itself resolved from this very `commondir`, so it
    // cannot tell a redirected file apart. The anchor is where the admin dir
    // lives: a linked worktree's admin dir is `<common>/worktrees/<name>`.
    let commondir_outside = admin.is_some_and(|admin| {
        let Ok(text) = std::fs::read_to_string(admin.join("commondir")) else {
            return false;
        };
        let Ok(target) = admin.join(text.trim()).canonicalize() else {
            return false;
        };
        let own = admin
            .parent()
            .filter(|p| p.file_name().is_some_and(|n| n == "worktrees"))
            .and_then(std::path::Path::parent)
            .and_then(|p| p.canonicalize().ok());
        own.is_none_or(|own| own != target) || common.canonicalize().is_ok_and(|c| c != target)
    });
    (alternates, objects_symlinks, commondir_outside)
}

/// How long a resolved per-repo identity is reused before git is asked again.
const GIT_IDENTITY_TTL: std::time::Duration = std::time::Duration::from_secs(60);

type GitIdentityCache = std::sync::Mutex<
    std::collections::HashMap<PathBuf, (std::time::Instant, crate::git_identity::GitIdentity)>,
>;

static GIT_IDENTITY_CACHE: std::sync::OnceLock<GitIdentityCache> = std::sync::OnceLock::new();

/// The host's commit identity for `repo_root`, cached per repo for
/// [`GIT_IDENTITY_TTL`] so a burst of pane launches costs one git pair.
fn cached_git_identity(
    repo_root: &std::path::Path,
    read: &dyn Fn(&[&str]) -> Option<String>,
) -> crate::git_identity::GitIdentity {
    let cache = GIT_IDENTITY_CACHE.get_or_init(Default::default);
    let now = std::time::Instant::now();
    if let Some(hit) = cache.lock().ok().and_then(|map| {
        map.get(repo_root)
            .filter(|(at, _)| now.saturating_duration_since(*at) < GIT_IDENTITY_TTL)
            .map(|(_, id)| id.clone())
    }) {
        return hit;
    }
    let id = crate::git_identity::resolve(read);
    if let Ok(mut map) = cache.lock() {
        map.insert(repo_root.to_path_buf(), (now, id.clone()));
    }
    id
}

/// Probe a local worktree for [`git_policy_mounts`].
fn probe_git(loc: &GitLoc, worktree: &std::path::Path, common: &std::path::Path) -> GitProbe {
    let admin = loc
        .git_out_path(&["rev-parse", "--path-format=absolute", "--git-dir"])
        .ok()
        .filter(|p| p.as_path() != common);
    let branch = loc
        .git_out(&["symbolic-ref", "--short", "-q", "HEAD"])
        .filter(|b| !b.is_empty());
    let default = crate::worktree::default_branch_checked(worktree)
        .ok()
        .filter(|b| !b.is_empty() && b != "HEAD");
    let repo_root = if common.file_name().is_some_and(|n| n == ".git") {
        common.parent().unwrap_or(common)
    } else {
        common
    };
    let target = MERGE_TARGET_LOOKUP
        .get()
        .and_then(|lookup| lookup(repo_root))
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty() && t != "auto")
        .or_else(|| default.clone());
    let identity = cached_git_identity(repo_root, &|args| loc.git_out(args));
    let ignore_case = git_ignore_case(loc.git_text(&["config", "--bool", "core.ignorecase"]));
    let (alternates, objects_symlinks, commondir_outside) =
        probe_object_store(common, admin.as_deref());
    GitProbe {
        common: common.to_path_buf(),
        admin,
        branch,
        target,
        default,
        ignore_case,
        alternates_nonempty: !alternates.is_empty(),
        alternates,
        objects_symlinks,
        commondir_outside,
        identity,
    }
}

/// Treat a failed `core.ignorecase` probe conservatively: a case-insensitive
/// comparison can only reduce a writable ref carve-out. Exit status 1 is git's
/// successful indication that the setting is unset.
fn git_ignore_case(result: Result<String, crate::git_run::GitTextError>) -> bool {
    match result {
        Ok(value) => match value.as_str() {
            "true" => true,
            "false" => false,
            _ => true,
        },
        Err(crate::git_run::GitTextError::Failed(crate::git_run::GitOutcome::Exit {
            code: Some(1),
            ..
        })) => false,
        Err(_) => true,
    }
}

/// Warn once per (worktree, reason) about a `[sandbox.git]` fallback.
fn warn_git_fallback_once(worktree: &str, reason: &str) {
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    let first = SEEN
        .get_or_init(Default::default)
        .lock()
        .map(|mut s| s.insert(format!("{worktree}\0{reason}")))
        .unwrap_or(false);
    if first {
        tracing::warn!(target: "thegn::sandbox", worktree, reason, "[sandbox.git] fallback");
    }
}

fn path_mount(path: &std::path::Path, ro: bool) -> Mount {
    let p = path.to_string_lossy().into_owned();
    Mount {
        host: p.clone(),
        dest: p,
        ro,
        cache: false,
    }
}

/// Filesystem facts for one git control pin target (never following
/// symlinks); `None` when the path does not exist.
fn pin_target_facts(
    path: &std::path::Path,
    common: &std::path::Path,
) -> Option<crate::config_sandbox::git_policy::PinTargetFacts> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    let inside_common = match (std::fs::canonicalize(path), std::fs::canonicalize(common)) {
        (Ok(p), Ok(c)) => p.starts_with(c),
        _ => false,
    };
    Some(crate::config_sandbox::git_policy::PinTargetFacts {
        directory: meta.file_type().is_dir(),
        regular_file: meta.file_type().is_file(),
        symlink: meta.file_type().is_symlink(),
        inside_common,
    })
}

/// Today's (pre-THE-2009) binds: the worktree and the common dir read-write,
/// with the git control files (`hooks`, `config`, `info`, the gitfile, and the
/// per-worktree `commondir`, `gitdir`, `config.worktree`) pinned read-only on
/// top, so no mode or placement leaves them writable (THE-2147). Sibling
/// worktrees' admin dirs (`<common>/worktrees`) and submodule git dirs
/// (`<common>/modules`) are bound read-only too, with only the current
/// worktree's admin dir re-opened read-write (THE-3653).
///
/// `verify` is true for a local worktree: pin targets are checked without
/// following symlinks and a missing `hooks`/`info`/`worktrees`/`modules`
/// directory or linked-worktree `config.worktree` is created; an unsafe or
/// uncreatable fence fails closed by binding the common dir and current admin
/// dir read-only, and also makes the worktree read-only when the fence source
/// may alias it. For remote placements the caller probes fences with bounded
/// remote execution and drops absent or unverified fence sources.
fn legacy_git_mounts(
    worktree: &std::path::Path,
    common: Option<&std::path::Path>,
    admin: Option<&std::path::Path>,
    verify: bool,
) -> Vec<Mount> {
    let mut mounts = vec![path_mount(worktree, false)];
    let Some(gc) = common else {
        return mounts;
    };
    let common_index = mounts.len();
    mounts.push(path_mount(gc, false));
    let admin = admin.unwrap_or(gc);
    // THE-3653: fence the other worktrees' admin dirs and the submodule git
    // dirs (host git runs their config and hooks), then re-open the current
    // admin dir (HEAD, index, logs) read-write; its own control files are
    // re-pinned below.
    for fence in crate::config_sandbox::git_policy::shared_admin_fences(gc) {
        if verify {
            if std::fs::symlink_metadata(&fence).is_err()
                && let Err(error) = std::fs::create_dir(&fence)
            {
                // A failed create fails closed in the check below.
                tracing::debug!(target: "thegn::sandbox", path = %fence.display(), %error, "could not create git admin dir");
            }
            let real_dir = std::fs::symlink_metadata(&fence).is_ok_and(|m| m.file_type().is_dir());
            if !real_dir {
                tracing::warn!(
                    target: "thegn::sandbox",
                    path = %fence.display(),
                    "git admin dir is not a real directory; shared .git mounted read-only"
                );
                mounts[common_index].ro = true;
                mounts[0].ro = true;
                continue;
            }
        }
        mounts.push(path_mount(&fence, true));
    }
    let mut admin_index = None;
    if admin != gc && admin.parent() == Some(gc.join("worktrees").as_path()) {
        if !verify || std::fs::symlink_metadata(admin).is_ok_and(|m| m.file_type().is_dir()) {
            admin_index = Some(mounts.len());
            mounts.push(path_mount(admin, false));
        } else {
            tracing::warn!(
                target: "thegn::sandbox",
                path = %admin.display(),
                "worktree admin dir is not a real directory; shared .git mounted read-only"
            );
            mounts[common_index].ro = true;
        }
    }
    for pin in crate::config_sandbox::git_policy::control_pins(gc, admin, worktree) {
        if !verify {
            mounts.push(path_mount(&pin, true));
            continue;
        }
        let mut facts = pin_target_facts(&pin, gc);
        let name = pin.file_name().and_then(|n| n.to_str());
        // Under the writable common dir a missing `hooks`/`info` or
        // `config.worktree` could be planted by the sandbox, so create it
        // (`config.worktree` only in a real linked-worktree admin dir, never
        // in the main git dir); if that fails, fail closed below.
        let creatable = match name {
            Some("hooks" | "info") => pin.parent() == Some(gc),
            Some("config.worktree") => {
                pin.parent() == Some(admin)
                    && admin != gc
                    && std::fs::symlink_metadata(admin.join("commondir"))
                        .is_ok_and(|m| m.file_type().is_file())
            }
            _ => false,
        };
        if facts.is_none() && creatable {
            let created = if name == Some("config.worktree") {
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&pin)
                    .map(drop)
            } else {
                std::fs::create_dir(&pin)
            };
            if created.is_ok() {
                facts = pin_target_facts(&pin, gc);
            }
            if facts.is_none() {
                tracing::warn!(
                    target: "thegn::sandbox",
                    path = %pin.display(),
                    "git control path could not be created; shared .git mounted read-only"
                );
                mounts[common_index].ro = true;
                continue;
            }
        }
        let Some(facts) = facts else { continue };
        if crate::config_sandbox::git_policy::pin_target_ok(&pin, gc, facts) {
            mounts.push(path_mount(&pin, true));
        } else {
            tracing::warn!(
                target: "thegn::sandbox",
                path = %pin.display(),
                "git control path is not a real file or directory; shared .git mounted read-only"
            );
            mounts[common_index].ro = true;
        }
    }
    // Failing closed covers the re-opened admin dir too.
    if mounts[common_index].ro
        && let Some(i) = admin_index
    {
        mounts[i].ro = true;
    }
    mounts
}

/// What `remote_ensure_real_dir` found at a remote git admin dir.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemoteDir {
    /// A real directory (possibly just created).
    Real,
    /// Missing and could not be created: protect the common dir instead.
    Absent,
    /// A symlink or a non-directory: binding it would follow or fail.
    Unsafe,
}

/// The remote script behind `remote_ensure_real_dir`: prints `D` for a real
/// directory (creating a missing one), `A` when it is still missing, `U` for
/// a symlink or other file.
fn remote_ensure_dir_script(path: &std::path::Path) -> String {
    let quoted = crate::util::sh_quote(&path.to_string_lossy());
    format!(
        "p={quoted}; if [ -L \"$p\" ]; then printf U; exit 0; fi; \
         [ -e \"$p\" ] || mkdir -- \"$p\" 2>/dev/null; \
         if [ -L \"$p\" ]; then printf U; elif [ -d \"$p\" ]; then printf D; \
         elif [ -e \"$p\" ]; then printf U; else printf A; fi"
    )
}

/// Run the probe explicitly with POSIX `sh`; an SSH account may use a shell
/// such as fish that cannot parse the probe script itself.
fn remote_ensure_dir_ssh_command(script: &str) -> String {
    format!("sh -c {}", crate::util::sh_quote(script))
}

/// Make sure `path` on a remote placement is a real directory, creating it
/// when missing. `None` when the remote could not be asked or the result was
/// malformed; callers drop the unverified bind and close writable mounts.
fn remote_ensure_real_dir(
    loc: &crate::remote::GitLoc,
    path: &std::path::Path,
) -> Option<RemoteDir> {
    let script = remote_ensure_dir_script(path);
    let command = loc.sh_command(&remote_ensure_dir_ssh_command(&script));
    let mut argv = vec![command.get_program().to_str()?.to_owned()];
    argv.extend(
        command
            .get_args()
            .map(|arg| arg.to_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()?,
    );
    let (success, output) = proc::run_bounded(
        &argv,
        REMOTE_PROBE_TIMEOUT,
        proc::Capture {
            stdout: Some(16),
            stderr: None,
        },
    )
    .into_stdout()
    .ok()?;
    if !success {
        return None;
    }
    match output.as_bytes() {
        b"D" => Some(RemoteDir::Real),
        b"A" => Some(RemoteDir::Absent),
        b"U" => Some(RemoteDir::Unsafe),
        _ => None,
    }
}

/// Read-only pins for the worktree files the host later executes (`.claude/`,
/// `.mcp.json`, `.envrc`, `.vscode/tasks.json`), for profile `standard` and
/// above. Entries that exist at launch are pinned, and a missing `.claude/`
/// is created empty first so a sandbox cannot plant Claude hooks there. A
/// symlinked entry whose target is inside the worktree has that target
/// pinned; otherwise it is warned about. On `sealed` any symlinked entry makes
/// the worktree bind itself read-only. The placeholder `.claude/` is never
/// removed, so an empty one stays behind (git ignores empty directories). Emit
/// these AFTER the worktree bind so the sub-path override wins.
fn host_exec_mounts(mounts: &mut Vec<Mount>, worktree: &std::path::Path, profile: SandboxProfile) {
    use crate::host_exec_paths::HostExecPathFacts;
    if profile == SandboxProfile::Open {
        return;
    }
    let fail_closed = matches!(
        profile,
        SandboxProfile::Sealed | SandboxProfile::SealedTunnel
    );
    let facts = |path: &std::path::Path| match std::fs::symlink_metadata(path) {
        Ok(meta) => HostExecPathFacts {
            exists: true,
            directory: meta.file_type().is_dir(),
            regular_file: meta.file_type().is_file(),
            symlink: meta.file_type().is_symlink(),
        },
        Err(_) => HostExecPathFacts::default(),
    };
    let mut worktree_ro = false;
    let claude = worktree.join(".claude");
    let worktree_is_dir = std::fs::symlink_metadata(worktree)
        .map(|m| m.file_type().is_dir())
        .unwrap_or(false);
    let claude_missing = matches!(
        std::fs::symlink_metadata(&claude),
        Err(ref e) if e.kind() == std::io::ErrorKind::NotFound
    );
    if worktree_is_dir && claude_missing {
        match std::fs::create_dir(&claude) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                tracing::warn!(
                    target: "thegn::sandbox",
                    path = %claude.display(),
                    %error,
                    "could not create a read-only .claude placeholder; host-executed config is not pinned"
                );
                worktree_ro = fail_closed;
            }
        }
    }
    let symlinked = crate::host_exec_paths::symlinked_host_exec_entries(worktree, facts);
    let mut target_pins = Vec::new();
    for path in &symlinked {
        // `standard` is an accident guard: pin the in-worktree target so writes
        // through the link land on a read-only path. The link itself stays
        // replaceable, which `sealed` closes by mounting the worktree read-only.
        match symlink_target_pin(worktree, path) {
            Some(target) if !fail_closed => target_pins.push(target),
            _ => tracing::warn!(
                target: "thegn::sandbox",
                path = %path.display(),
                "host-executed entry is a symlink and cannot be pinned"
            ),
        }
    }
    if !symlinked.is_empty() && fail_closed {
        worktree_ro = true;
    }
    if worktree_ro {
        tracing::warn!(
            target: "thegn::sandbox",
            path = %worktree.display(),
            "worktree mounted read-only: a host-executed entry could not be pinned"
        );
        for m in mounts
            .iter_mut()
            .filter(|m| std::path::Path::new(&m.dest) == worktree)
        {
            m.ro = true;
        }
        return;
    }
    mounts.extend(
        crate::host_exec_paths::existing_host_exec_pins(worktree, facts)
            .iter()
            .map(|path| path_mount(path, true)),
    );
    mounts.extend(target_pins.iter().map(|path| path_mount(path, true)));
}

/// The canonical target of a symlinked host-executed `entry` when it resolves
/// strictly inside `worktree` and has the entry's type (directory for
/// `.claude`, regular file otherwise); `None` when it cannot be pinned.
fn symlink_target_pin(
    worktree: &std::path::Path,
    entry: &std::path::Path,
) -> Option<std::path::PathBuf> {
    let root = std::fs::canonicalize(worktree).ok()?;
    let target = std::fs::canonicalize(entry).ok()?;
    if target == root || !target.starts_with(&root) {
        return None;
    }
    let meta = std::fs::metadata(&target).ok()?;
    let wants_dir = entry.file_name().is_some_and(|name| name == ".claude");
    let right_type = if wants_dir {
        meta.is_dir()
    } else {
        meta.is_file()
    };
    right_type.then_some(target)
}

/// Empty directory kept inside each writable `refs/heads/<parent>/` and
/// `logs/refs/heads/<parent>/` carve-out so git never removes the directory a
/// running sandbox has bind-mounted.
pub(crate) const GIT_CARVE_KEEP_DIR: &str = ".thegn-keep";

/// The worktree + git common-dir binds for a LOCAL worktree under `git`
/// (THE-2009/THE-2021), plus the warning to log when the plan fell back.
///
/// Order: the worktree, the common dir read-only, the writable carve-outs,
/// then the `ro_after` re-pins (git control files, alternates; bwrap applies binds in
/// argument order). Missing carve-out dirs are created first (best-effort);
/// a carve-out or re-pin whose source still does not exist is dropped (a
/// dropped carve-out only removes write access). When the branch cannot be
/// confined (main checkout, top-level or detached branch) `full` keeps today's
/// read-write mounts; every other mode, and any other plan refusal (unknown
/// merge target, a carve-out exposing a protected ref), gets a read-only
/// shared `.git` with a writable worktree.
fn git_policy_mounts(
    git: &crate::config::SandboxGitConfig,
    worktree: &std::path::Path,
    probe: &GitProbe,
) -> (Vec<Mount>, Option<String>) {
    use crate::config::SandboxGitMode;
    use crate::config_sandbox::git_policy::plan_git_mounts;
    let common = probe.common.as_path();
    let main_checkout = common.starts_with(worktree);
    let structural = if main_checkout {
        Some(
            "the worktree is the main checkout (its .git is not shared through a lane)".to_string(),
        )
    } else {
        match (&probe.admin, &probe.branch) {
            (None, _) => Some("the worktree's own git dir could not be read".to_string()),
            (_, None) => Some("HEAD is detached (no lane branch to confine)".to_string()),
            (_, Some(b)) if !b.trim_start_matches("refs/heads/").contains('/') => Some(format!(
                "branch {b} is top-level (its ref would share refs/heads/ with every other branch)"
            )),
            _ => None,
        }
    };
    let plan = match (&structural, &probe.admin, &probe.branch) {
        // `read-only` confines nothing per lane, so any worktree qualifies.
        _ if git.mode == SandboxGitMode::ReadOnly => {
            plan_git_mounts(git, common, common, worktree, "", None, None, false)
        }
        (None, Some(admin), Some(branch)) => plan_git_mounts(
            git,
            common,
            admin,
            worktree,
            branch,
            probe.target.as_deref(),
            probe.default.as_deref(),
            probe.ignore_case,
        ),
        (Some(reason), ..) => Err(reason.clone()),
        _ => Err("the lane branch could not be read".to_string()),
    };
    let (plan, warning) = match plan {
        Ok(plan) => (plan, None),
        Err(reason) if structural.is_some() && git.mode == SandboxGitMode::Full => {
            return (
                legacy_git_mounts(worktree, Some(common), probe.admin.as_deref(), true),
                Some(format!(
                    "{reason}; mode = \"full\" keeps the shared .git read-write"
                )),
            );
        }
        Err(reason) => {
            let mut ro_git = git.clone();
            ro_git.mode = SandboxGitMode::ReadOnly;
            let mut plan =
                plan_git_mounts(&ro_git, common, common, worktree, "", None, None, false)
                    .unwrap_or_default();
            // Read-only git for the SHARED .git only: the worktree stays
            // writable unless the configured mode is itself `read-only`.
            plan.worktree_ro = git.mode == SandboxGitMode::ReadOnly;
            let fix = if structural.is_some() {
                "; work on a namespaced lane branch (e.g. tg/<name>) in a linked worktree to commit"
            } else {
                ""
            };
            (
                plan,
                Some(format!(
                    "{reason}; the shared .git is read-only for this sandbox (mode = \"{}\"){fix}",
                    git.mode
                )),
            )
        }
    };
    for dir in &plan.mkdirs {
        // The keep directory pins the carve-out: `git pack-refs --prune` (and
        // gc) rmdir a ref directory once its last loose ref is packed or
        // deleted, which would leave every running sandbox bound to a dead
        // inode ("cannot lock ref: unable to create directory"). git skips
        // dot entries when it scans refs, and an empty directory there is
        // clean under `git fsck` (a dot FILE is reported as a bad ref name).
        if let Err(error) = std::fs::create_dir_all(dir.join(GIT_CARVE_KEEP_DIR)) {
            tracing::warn!(
                target: "thegn::sandbox",
                path = %dir.display(),
                %error,
                "could not create a [sandbox.git] carve-out directory"
            );
        }
    }
    let mut mounts = vec![path_mount(worktree, plan.worktree_ro)];
    mounts.extend(plan.ro.iter().map(|p| path_mount(p, true)));
    mounts.extend(
        plan.rw
            .iter()
            .filter(|p| p.exists())
            .map(|p| path_mount(p, false)),
    );
    let mut unsafe_admin = false;
    for path in &plan.ro_after {
        // Pins directly in the common dir (`hooks`, `config`, `info`) sit
        // under its read-only bind, so a missing one cannot be planted from
        // the sandbox; never create them (a `hooks`/`info` FILE would break
        // host git). Other pins are created so their pin applies; the
        // alternates parent too: a repo without `objects/info/` would
        // otherwise leave the sandbox free to create the file under the
        // writable `objects/` (THE-2148).
        if !path.exists()
            && path.parent() != Some(common)
            && let Err(error) = path
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(path)
                        .map(drop)
                })
        {
            tracing::warn!(
                target: "thegn::sandbox",
                path = %path.display(),
                %error,
                "could not create a [sandbox.git] read-only pin target"
            );
        }
        // A main checkout's `<worktree>/.git` IS the common dir, already
        // bound read-only above.
        if path.as_path() == common {
            continue;
        }
        if let Some(facts) = pin_target_facts(path, common) {
            let control = matches!(
                path.file_name().and_then(|n| n.to_str()),
                Some(
                    "hooks"
                        | "info"
                        | "config"
                        | "config.worktree"
                        | "commondir"
                        | "gitdir"
                        | ".git"
                )
            );
            if control && !crate::config_sandbox::git_policy::pin_target_ok(path, common, facts) {
                // Fail closed: a symlinked control file could redirect the pin
                // elsewhere. Everything under the read-only common dir is safe;
                // the writable admin dir is not, so drop its carve-out.
                tracing::warn!(
                    target: "thegn::sandbox",
                    path = %path.display(),
                    "git control path is not a real file or directory; git dir read-only for this launch"
                );
                unsafe_admin = true;
                continue;
            }
            mounts.push(path_mount(path, true));
        }
    }
    if unsafe_admin && let Some(admin) = &probe.admin {
        let admin = admin.to_string_lossy();
        mounts.retain(|m| m.ro || m.dest != admin);
    }
    (mounts, warning)
}

/// THE-2021: what `credential = "deploy-key"` hands a sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DeployKeyPlan {
    /// The policy does not ask for a deploy key.
    Off,
    /// Bind `mount` (read-only, when the backend needs one) and set
    /// `GIT_SSH_COMMAND` to `ssh_command`.
    Grant {
        mount: Option<Mount>,
        ssh_command: String,
    },
    /// Asked for but withheld (fail closed); the reason is warned once.
    Withheld(String),
}

/// Inputs to [`plan_deploy_key`] beyond the git policy itself.
struct DeployKeyContext<'a> {
    placement: &'a Placement,
    backend: Backend,
    file_access: FileAccess,
    seal_home: Option<&'a str>,
    mounts: &'a [Mount],
    env: &'a [(String, String)],
}

/// Plan the deploy-key credential for a sandbox. Local placements only; the
/// key must be a regular, user-owned, owner-only file (`probe` reports it
/// without following a symlink). Every failure withholds the credential.
fn plan_deploy_key(
    git: &crate::config::SandboxGitConfig,
    cx: &DeployKeyContext<'_>,
    probe: &dyn Fn(&std::path::Path) -> Option<crate::config_sandbox::git_policy::DeployKeyFacts>,
) -> DeployKeyPlan {
    use crate::config::{GitCredential, SandboxGitMode};
    use crate::config_sandbox::git_policy::{
        DEPLOY_KEY_DEST, check_deploy_key, deploy_key_ssh_command,
    };
    if git.mode != SandboxGitMode::Full || git.credential != GitCredential::DeployKey {
        return DeployKeyPlan::Off;
    }
    let withheld = |reason: String| {
        DeployKeyPlan::Withheld(format!(
            "deploy-key: {reason}; the sandbox gets no git credential"
        ))
    };
    let Some(key) = git.deploy_key_path() else {
        return withheld("sandbox.git.deploy_key is empty".to_string());
    };
    if !cx.placement.is_local() {
        return withheld(
            "deploy-key is local-only (remote placements are not supported)".to_string(),
        );
    }
    if cx.env.iter().any(|(k, _)| k == "GIT_SSH_COMMAND") {
        return DeployKeyPlan::Withheld(
            "deploy-key: GIT_SSH_COMMAND from [sandbox] env_passthrough wins; the deploy key is not bound"
                .to_string(),
        );
    }
    let key_str = key.to_string_lossy().into_owned();
    if let Some(reason) = crate::sandbox_mounts::systemd_path_refusal(&key_str) {
        return withheld(format!("the key path {reason}"));
    }
    if let Err(reason) = check_deploy_key(probe(&key)) {
        return withheld(reason);
    }
    // A key inside a writable mount could be rewritten (or swapped for a
    // symlink to a directory) from inside a sandbox before the next launch.
    // Real paths too: a symlinked parent can lead into a writable bind.
    let real =
        |path: &std::path::Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let real_key = real(&key);
    if cx.mounts.iter().filter(|m| !m.ro).any(|m| {
        let host = std::path::Path::new(&m.host);
        key.starts_with(host) || real_key.starts_with(real(host))
    }) {
        return withheld("the key lies inside a writable sandbox mount".to_string());
    }
    let key_mount = |dest: &str| Mount {
        host: key_str.clone(),
        dest: dest.to_string(),
        ro: true,
        cache: false,
    };
    if let Some(home) = cx.seal_home
        && crate::sandbox_mounts::sealed_denies_mount(
            &key_mount(DEPLOY_KEY_DEST),
            std::path::Path::new(home),
        )
    {
        return withheld("the key lies in the sealed tier's credential deny list".to_string());
    }
    // A fixed in-sandbox path, bound read-only after every other mount.
    let fixed_dest = || {
        let covered = cx
            .mounts
            .iter()
            .any(|m| std::path::Path::new(DEPLOY_KEY_DEST).starts_with(&m.dest));
        if covered {
            withheld(format!("a [sandbox] mount covers {DEPLOY_KEY_DEST}"))
        } else {
            DeployKeyPlan::Grant {
                mount: Some(key_mount(DEPLOY_KEY_DEST)),
                ssh_command: deploy_key_ssh_command(DEPLOY_KEY_DEST),
            }
        }
    };
    match cx.backend.profile().family {
        // `--dev-bind / /` already shows the host file at its own path.
        BackendFamily::Bwrap if matches!(cx.file_access, FileAccess::All | FileAccess::Host) => {
            DeployKeyPlan::Grant {
                mount: None,
                ssh_command: deploy_key_ssh_command(&key_str),
            }
        }
        BackendFamily::Bwrap => fixed_dest(),
        BackendFamily::Oci
            if matches!(
                cx.backend,
                Backend::Podman | Backend::PodmanRootful | Backend::Docker
            ) =>
        {
            fixed_dest()
        }
        // systemd shares the host mount tree: a path-preserving read-only
        // mount keeps the key visible under a sealed `$HOME` tmpfs.
        BackendFamily::Systemd => DeployKeyPlan::Grant {
            mount: Some(key_mount(&key_str)),
            ssh_command: deploy_key_ssh_command(&key_str),
        },
        _ => withheld(format!(
            "not supported on the {} backend",
            cx.backend.label()
        )),
    }
}

/// Host facts for a deploy key path, from `symlink_metadata` (no follow).
fn deploy_key_facts(
    path: &std::path::Path,
) -> Option<crate::config_sandbox::git_policy::DeployKeyFacts> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some(crate::config_sandbox::git_policy::DeployKeyFacts {
        regular: meta.file_type().is_file(),
        symlink: meta.file_type().is_symlink(),
        owned_by_user: crate::fsperm::owned_by_current_user(&meta),
        mode: crate::fsperm::mode_bits_from_metadata(&meta),
    })
}

fn resolve_placed_with(
    cfg: &SandboxConfig,
    loc: &GitLoc,
    name: &str,
    profile: SandboxProfile,
    placement: Placement,
    mode: Fallthrough,
) -> Result<Option<SandboxSpec>, SandboxMissing> {
    if !cfg.enabled {
        return Ok(None);
    }
    let Some(backend) = pick_backend_with(cfg, &placement, mode)? else {
        return Ok(None);
    };
    Ok(build_spec(cfg, loc, name, profile, placement, backend))
}

/// Lower the config into a spec for an already-picked `backend`.
fn build_spec(
    cfg: &SandboxConfig,
    loc: &GitLoc,
    name: &str,
    profile: SandboxProfile,
    placement: Placement,
    backend: Backend,
) -> Option<SandboxSpec> {
    // `none` on a *local* worktree means "run on the host" (caller's plain-shell
    // fallback). For a *remote* placement we still need it to carry a bare shell
    // to the target, so keep building the spec.
    if backend == Backend::None && placement.is_local() {
        return None;
    }
    let universal_deny = lower_universal_deny(Network::Nat, &cfg.network_block) == Network::None;

    let image = {
        let t = cfg.image.trim();
        if t.is_empty() {
            None
        } else {
            Some(t.to_string())
        }
    };
    let worktree = PathBuf::from(loc.path());
    // Path-preserving git mounts: the worktree and the repo's git-common dir
    // (probed via the location, so it's the *remote* path for remote worktrees).
    let git_common =
        match loc.git_out_path(&["rev-parse", "--path-format=absolute", "--git-common-dir"]) {
            Ok(path) => Some(path),
            Err(util::GitPathError::Empty) => None,
            Err(error) => {
                tracing::warn!(
                    target: "thegn::sandbox",
                    path = %loc.path(),
                    %error,
                    "could not read git common directory; omitting sandbox mount"
                );
                None
            }
        }
        .filter(|p| p.as_path() != worktree && !worktree.starts_with(p));

    let mut mounts = vec![];
    // THE-2009/THE-2021: a LOCAL worktree's shared `.git` follows
    // `[sandbox.git]` (read-only common dir + per-lane carve-outs, see
    // `git_policy_mounts`). Remote placements keep today's binds: the paths
    // are the remote host's and the plan's host-side mkdirs cannot run there.
    // Today's binds pin the SHARED `.git/config` read-only on top of the
    // writable `.git` (emitted AFTER the parent bind so the sub-path override
    // wins: bwrap `--ro-bind`, OCI file-level `:ro`).
    let git_policy_applies = placement.is_local() && !loc.is_remote();
    // The probe's host commit identity, carried to the env assembly below.
    let probed_identity: std::cell::RefCell<Option<crate::git_identity::GitIdentity>> =
        std::cell::RefCell::new(None);
    let probed_git: std::cell::RefCell<Option<GitProbe>> = std::cell::RefCell::new(None);
    let add_worktree_mounts = |mounts: &mut Vec<Mount>| {
        match &git_common {
            Some(gc) if git_policy_applies => {
                let probe = probe_git(loc, &worktree, gc);
                probed_identity.replace(Some(probe.identity.clone()));
                probed_git.replace(Some(probe.clone()));
                let (git_mounts, warning) = git_policy_mounts(&cfg.git, &worktree, &probe);
                if let Some(reason) = warning {
                    warn_git_fallback_once(&loc.path(), &reason);
                }
                mounts.extend(git_mounts);
            }
            gc => {
                let admin = gc.as_deref().and_then(|common| {
                    loc.git_out_path(&["rev-parse", "--path-format=absolute", "--git-dir"])
                        .ok()
                        .filter(|p| p.as_path() != common)
                });
                let mut git_mounts =
                    legacy_git_mounts(&worktree, gc.as_deref(), admin.as_deref(), !loc.is_remote());
                // A bind of a missing source aborts the remote launch, and
                // `info/` and `config.worktree` are often absent: drop a pin
                // the remote reports absent (a read error keeps it, failing
                // closed). `hooks` is not probed: `--git-path hooks` follows
                // `core.hooksPath`, and git's templates create it.
                if loc.is_remote()
                    && let Some(common) = gc.as_deref()
                {
                    let mut absent = Vec::new();
                    if matches!(loc.read_git_path_checked("info"), Ok(None)) {
                        absent.push(common.join("info"));
                    }
                    if let Some(admin) = &admin
                        && matches!(loc.read_git_path_checked("config.worktree"), Ok(None))
                    {
                        absent.push(admin.join("config.worktree"));
                    }
                    // THE-3653: create a missing `worktrees/`/`modules/` on
                    // the remote (as the local path does) so the read-only
                    // fence has a source; absent fences protect the common
                    // dir, while unsafe or unverified sources also protect
                    // the worktree mount and are omitted.
                    for fence in crate::config_sandbox::git_policy::shared_admin_fences(common) {
                        let result = remote_ensure_real_dir(loc, &fence);
                        if protect_remote_fence_failure(
                            &mut git_mounts,
                            common,
                            admin.as_deref(),
                            result,
                        ) {
                            if matches!(result, None | Some(RemoteDir::Unsafe)) {
                                tracing::warn!(
                                    target: "thegn::sandbox",
                                    path = %fence.display(),
                                    "remote git admin dir could not be verified; writable git mounts disabled"
                                );
                            } else {
                                tracing::warn!(
                                    target: "thegn::sandbox",
                                    path = %fence.display(),
                                    "remote git admin dir could not be created; shared .git mounted read-only"
                                );
                            }
                            absent.push(fence);
                        }
                    }
                    git_mounts.retain(|m| {
                        !m.ro || !absent.iter().any(|p| p.as_os_str() == m.dest.as_str())
                    });
                }
                mounts.extend(git_mounts);
            }
        }
        // THE-2147: files the host later executes from the worktree, pinned
        // after the worktree bind (local worktrees, profile standard and up).
        if !loc.is_remote() {
            host_exec_mounts(mounts, &worktree, profile);
        }
    };
    // Inject host toolchain paths (dotfiles, $HOME, /nix/store, etc.) so the
    // user's real shell, starship, and configs work identically in the sandbox.
    //
    // OCI (podman/docker): container image has none of the host paths — we must
    //   mount everything in explicitly.
    // bwrap: hardcodes /nix/store, /usr, /etc in backend_enter_argv, but does
    //   NOT include $HOME, so dotfiles (.zshrc, .config/starship.toml) are
    //   absent and zsh runs zsh-newuser-install instead of the real config.
    //   host_toolchain_mounts() fills in $HOME and other user-specific paths;
    //   bwrap picks them up via spec.mounts → --ro-bind flags.
    // systemd/host: full host filesystem, no extra mounts needed.
    //
    // **Only when the host and the guest share an ABI.** An OCI container is
    // always a *Linux* guest; `host_toolchain_mounts` hands it the *host's*
    // `/usr`, `/bin`, `/lib` and `/nix/store`. On a Linux host those are Linux
    // binaries and the whole scheme works — that is what it was built for. On a
    // Mac they are Mach-O, and mounting them over the guest's own directories
    // does not merely fail to help, it breaks the container outright:
    //
    //   -v /usr:/usr:ro  → "failed to find target executable sleep"
    //   -v /bin:/bin:ro  → "Exec format error"   (the guest's /bin/sh is now Mach-O)
    //
    // (Both verified against Apple's `container` on macOS 26; the same applies to
    // podman/docker there, whose Linux guests live in a VM.) bwrap is unaffected
    // — it is a Linux-host namespace tool, so host and guest are the same system
    // by construction.
    let same_abi_as_guest = guest_shares_host_abi(backend, crate::sandbox_backend::host_os());
    let inject_host_toolchain =
        (backend.is_oci() || backend == Backend::Bwrap) && cfg.auto_caches && same_abi_as_guest;
    // Read-only-outside-the-worktree by default: mount $HOME read-only unless the
    // profile explicitly opts out. OCI always mounts home ro (root in a foreign
    // image, must not write). bwrap/systemd honor the hardening profile: the
    // default `hardened`/`sealed` (read_only_root) → ro $HOME so a sandboxed
    // agent can't `cd` out of the worktree and modify/delete host files;
    // `profile = "open"` → rw $HOME as the escape hatch. Writes tools genuinely
    // need (zsh history, zoxide, atuin) are carved back narrowly below.
    let home_ro = backend.is_oci() || profile.read_only_root();
    // THE-215: sealed tiers never see the ambient $HOME. They get a private
    // tmpfs $HOME (bwrap `--tmpfs`, systemd `ProtectHome=tmpfs`; OCI simply
    // never mounts it) plus a reviewed read-only allowlist — read-only is
    // integrity isolation, not confidentiality, so it is not enough here.
    //
    // An unset/empty/unresolvable `$HOME` does NOT disable sealing: the spec
    // still carries `seal_home = Some(..)` so `sandbox_floor::home_gate` REFUSES
    // the launch instead of quietly running with an unhidden home.
    let seal_home: Option<String> = profile
        .hides_home()
        .then(|| std::env::var("HOME").unwrap_or_default());
    let stable_mount_key = format!(
        "toolchain|{}|{:?}|{:?}|{}|{}|{}",
        std::env::var("HOME").unwrap_or_default(),
        backend,
        profile,
        home_ro,
        seal_home.is_some(),
        inject_host_toolchain
    );
    let host_toolchain_mounts = cached_stable_mount_plan(
        STABLE_MOUNT_PLAN_CACHE.get_or_init(Default::default),
        stable_mount_key,
        || {
            if inject_host_toolchain {
                if seal_home.is_some() {
                    crate::sandbox_mounts::host_toolchain_mounts_sealed_home()
                } else {
                    host_toolchain_mounts_ro_home(home_ro)
                }
            } else {
                Vec::new()
            }
        },
    );
    let host_toolchain = || host_toolchain_mounts.clone();

    // Emit the host-toolchain substrate (ro $HOME) BEFORE the worktree/caches so
    // the read-write worktree, git dir, and caches — which live *under* $HOME —
    // overmount the read-only $HOME parent (bwrap applies binds in order; a later
    // child bind wins). Same mechanism as the `.git`(rw) → `.git/config`(ro) pin.
    match cfg.file_access {
        FileAccess::All | FileAccess::Host => {
            mounts.push(Mount {
                host: "/".into(),
                dest: "/".into(),
                ro: false,
                cache: false,
            });
        }
        FileAccess::Worktree => {
            if inject_host_toolchain {
                mounts.extend(host_toolchain());
            }
            add_worktree_mounts(&mut mounts);
        }
        FileAccess::WorktreePlusCaches => {
            if inject_host_toolchain {
                mounts.extend(host_toolchain());
            }
            add_worktree_mounts(&mut mounts);
            if cfg.auto_caches {
                let cache_key = format!("auto-cache|{}", std::env::var("HOME").unwrap_or_default());
                mounts.extend(cached_stable_mount_plan(
                    STABLE_MOUNT_PLAN_CACHE.get_or_init(Default::default),
                    cache_key,
                    auto_cache_mounts,
                ));
            }
        }
        FileAccess::Custom => add_worktree_mounts(&mut mounts),
        FileAccess::None => {}
    }

    // Under a read-only $HOME, carve narrow read-write paths back so shell/tool
    // state (history, zoxide, atuin) and a personal scratch dir keep working.
    // Only when $HOME was actually injected read-only: `all`/`host` are already
    // fully writable, and `custom`/`none` withhold $HOME entirely.
    // Sealed: `$HOME` is a private tmpfs, so there is no host state to carve
    // back (and `.local/{state,share}` hold the credentials we are hiding).
    if inject_host_toolchain && home_ro && seal_home.is_none() {
        for cv in default_writable_carveouts(profile) {
            if keep_cfg_mount(&mounts, &cv) {
                mounts.push(cv);
            }
        }
    }

    // systemd does not consume the toolchain substrate (it sees the host fs), so
    // its sealed `$HOME` allowlist is added here; `ProtectHome=tmpfs` hides the
    // rest and the argv builder binds these back in.
    if let Some(home) = &seal_home
        && !home.is_empty()
        && backend.profile().family == BackendFamily::Systemd
        && matches!(
            cfg.file_access,
            FileAccess::Worktree | FileAccess::WorktreePlusCaches
        )
    {
        mounts.extend(crate::sandbox_mounts::sealed_home_allowlist(
            std::path::Path::new(home),
        ));
    }

    let private_atuin_home = if let Some(home) = seal_home.as_deref()
        && placement.is_local()
        && matches!(
            cfg.file_access,
            FileAccess::Worktree | FileAccess::WorktreePlusCaches
        ) {
        crate::sandbox_mounts::sealed_atuin_store(std::path::Path::new(home), &worktree).map(
            |mount| {
                mounts.push(mount);
                format!("{home}/.atuin")
            },
        )
    } else {
        None
    };

    for m in &cfg.mounts {
        let parsed = match parse_mount_checked(m) {
            Ok(parsed) => parsed,
            Err(error) => {
                warn_dropped_mount_once(m, m, &format!("malformed mount: {error}"));
                continue;
            }
        };
        // THE-215: a sealed launch never honors a mount (host path or dest,
        // canonicalized) that reaches the credential deny list — this covers the
        // configured mount as much as a user entry. Drop and name the path.
        if let Some(home) = &seal_home
            && !home.is_empty()
            && crate::sandbox_mounts::sealed_denies_mount(&parsed, std::path::Path::new(home))
        {
            warn_dropped_mount_once(
                m,
                &parsed.host,
                "sealed profile mount reaches a protected $HOME path",
            );
            continue;
        }
        // Skip mounts whose source doesn't exist — silently, since config
        // defaults like ~/.gitconfig may not be present on every machine.
        if !std::path::Path::new(&parsed.host).exists() {
            continue;
        }
        // A read-write *directory* under a read-only parent (e.g. `~/.gnupg` under
        // the read-only $HOME) is kept — it overmounts the parent read-write. A
        // read-only entry already covered, an exact duplicate, or a *file*
        // mount-point inside a bound dir (bwrap "Can't create file", e.g.
        // `~/.gitconfig`) is skipped. See `keep_cfg_mount`.
        if keep_cfg_mount(&mounts, &parsed) {
            mounts.push(parsed);
        }
    }

    // SSH identity keys: secret managers (agenix, sops-nix) keep private keys
    // on a tmpfs outside $HOME — `~/.ssh/id_*` are symlinks into trees we
    // deliberately do NOT bind wholesale. Bind just the referenced key files
    // read-only at their symlink-target paths so the $HOME-mounted symlinks
    // resolve in-sandbox. Local placements only (paths are probed on this
    // host); gated exactly like the toolchain mounts that expose $HOME.
    // THE-2695: `standard` hides `~/.ssh` private keys, so it does not bind
    // their link targets either; git over ssh goes through the ssh agent.
    let hides_credentials = profile == SandboxProfile::Hardened;
    if inject_host_toolchain && placement.is_local() && seal_home.is_none() && !hides_credentials {
        let mut covered: Vec<String> = mounts.iter().map(|m| m.dest.clone()).collect();
        if backend == Backend::Bwrap {
            covered.extend(BWRAP_SUBSTRATE.iter().map(|s| s.to_string()));
        }
        mounts.extend(crate::ssh_creds::identity_mounts(&covered));
    }

    // THE-66: sealed / sealed-tunnel tiers get a default-deny secret posture —
    // the SSH agent socket is dropped from the passthrough even if the config
    // still names it (a sealed pane with the user's agent contradicts the tier).
    // Explicit `env_passthrough` on those tiers still re-adds it subject to the
    // profile credential firewall; doctor flags it. Hardened/open keep whatever
    // the passthrough names admitted by that firewall.
    let seal_agent = profile.seals_agent_socket();
    let firewall = crate::profile::CredentialFirewall::active();
    let mut env: Vec<(String, String)> = cfg
        .env_passthrough
        .iter()
        .filter(|k| firewall.admits(k))
        // A provider home belongs to this host's filesystem. Remote SSH/K8s
        // containers must use their own home or a separately generated account
        // export, never this host path.
        .filter(|k| passthrough_key_allowed_for_placement(&placement, k))
        // No GitHub token unless `[sandbox.git]` grants one (owner default:
        // credentials stay with thegn).
        .filter(|k| cfg.git.admits_env(k))
        .filter(|k| !(seal_agent && k.as_str() == "SSH_AUTH_SOCK"))
        .filter_map(|k| crate::secret_env::var(k).map(|v| (k.clone(), v)))
        // A dead agent socket is worse than none: every in-sandbox ssh would
        // waste a connect on it (and `AddKeysToAgent` errors per connection).
        .filter(|(k, v)| k != "SSH_AUTH_SOCK" || crate::ssh_creds::unix_socket_alive(v))
        .collect();

    // The host's commit identity for a local git worktree (remote placements
    // keep the provider path, which writes the sandbox gitconfig). An explicit
    // host `GIT_AUTHOR_*`/`GIT_COMMITTER_*`, or one the passthrough already
    // carries, wins. Not a credential: the firewall above does not apply.
    if let Some(id) = probed_identity.borrow().as_ref() {
        let extra = crate::git_identity::identity_env(id, &env, &|k| std::env::var(k).ok());
        env.extend(extra);
    }

    // Marker so a pane's shell rc / tooling can tell it's running inside a
    // thegn sandbox (e.g. to skip a redundant in-sandbox `direnv` hook).
    // Emitted via the backend's env mechanism (`--setenv`/`-e`); host-fallback
    // panes carry no spec and so stay unmarked — correct, they aren't sandboxed.
    env.push(("THEGN_SANDBOX".to_string(), "1".to_string()));

    // prek's `pre-commit` hook lives in the shared `.git/hooks` and so fires in
    // every sandbox, but its `.pre-commit-config.yaml` is a gitignored,
    // devenv-generated nix-store symlink that only exists in the checkout where
    // `devenv shell` ran. When a sandbox shell has it (direnv/devenv active) the
    // hooks run normally; when it doesn't, this makes prek skip rather than abort
    // the commit — no dependency on store-mount timing or `post-checkout`
    // symlink-chaining lining up. The real gate is pre-push (clippy/test/smoke).
    env.push(("PREK_ALLOW_NO_CONFIG".to_string(), "1".to_string()));

    // Tier B: expose the host Nix daemon inside the sandbox so full
    // `nix develop`/`build`/`fmt` work there (Tier A only gives read-only tools
    // on PATH). Path-preserving bind of the daemon-socket dir + `NIX_REMOTE`;
    // the daemon mediates store writes, so the read-only `/nix/store` mount is
    // fine. Explicit `nix_daemon = true` remains the general opt-in; the host's
    // standalone terminal path may add it after its narrower local-auto checks.
    // Host direnv warming and other automatic daemon mounting are removed;
    // an in-sandbox environment must either use target-side policy or remain a
    // normal user-approved shell. The socket is a local unix socket, so this
    // is compatible with `network = none`.
    //
    // Withheld across an ABI boundary (see [`guest_shares_host_abi`]): a Mac's
    // nix-daemon serves *darwin* store paths, which a Linux guest cannot execute
    // — and the bind fails the create outright, because podman machine does not
    // share `/nix`. This is the same gate the host-toolchain mounts already use;
    // it reaches here because the socket is injected separately from them.
    let abi_ok = guest_shares_host_abi(backend, crate::sandbox_backend::host_os());
    let nix_daemon = cfg.nix_daemon.unwrap_or(false);
    if !abi_ok && nix_daemon {
        // Explicitly requested and dropped: say so, per the same rule
        // `unsupported_hardening` follows — never ship a quietly different
        // sandbox than the config asked for.
        msg::warn(&format!(
            "sandbox: [sandbox] nix_daemon is on, but a {} container is a Linux guest on this \
             host — the host Nix daemon serves host-native store paths it cannot run, and \
             binding /nix fails the container. Leaving it off.",
            backend.label()
        ));
    }
    // THE-2021: `credential = "deploy-key"` binds the configured key
    // read-only and points git's ssh at it. Host token families stay withheld.
    match plan_deploy_key(
        &cfg.git,
        &DeployKeyContext {
            placement: &placement,
            backend,
            file_access: cfg.file_access,
            seal_home: seal_home.as_deref(),
            mounts: &mounts,
            env: &env,
        },
        &deploy_key_facts,
    ) {
        DeployKeyPlan::Off => {}
        DeployKeyPlan::Grant { mount, ssh_command } => {
            mounts.extend(mount);
            env.push(("GIT_SSH_COMMAND".to_string(), ssh_command));
        }
        DeployKeyPlan::Withheld(reason) => warn_git_fallback_once(&loc.path(), &reason),
    }

    // THE-2695: the read-only `$HOME` a local `standard` pane sees (bwrap and
    // OCI bind it, systemd shares the host tree) must not show credentials or
    // the repositories beside this one. Sealed never mounts `$HOME`; `open`
    // and remote placements are out of scope.
    let hidden_paths = if hides_credentials
        && placement.is_local()
        && !loc.is_remote()
        && matches!(
            cfg.file_access,
            FileAccess::Worktree | FileAccess::WorktreePlusCaches
        ) {
        let home = std::env::var_os("HOME").unwrap_or_default();
        crate::sandbox_hidden::standard_hidden_paths_with_env(
            std::path::Path::new(&home),
            crate::sandbox_backend::host_os(),
            &worktree,
            git_common.as_deref(),
            std::env::var("THEGN_PROFILE").ok().as_deref(),
            std::env::var_os("CLAUDE_CONFIG_DIR")
                .as_deref()
                .map(std::path::Path::new),
            &|key| std::env::var_os(key),
        )
    } else {
        Vec::new()
    };
    let mut env_overrides = std::collections::HashMap::new();
    let mut env_block: Vec<String> = crate::util::GIT_ENV_VARS
        .iter()
        .map(|s| s.to_string())
        .collect();
    if let Some(atuin_home) = private_atuin_home {
        env_overrides.insert("ATUIN_HOME".into(), atuin_home.clone());
        env_overrides.insert("ATUIN_CONFIG_DIR".into(), atuin_home);
        env_overrides.insert("ATUIN_AUTO_SYNC".into(), "false".into());
        env_block.extend([
            "ATUIN_DATA_DIR".into(),
            "ATUIN_DB_PATH".into(),
            "ATUIN_RECORD_STORE_PATH".into(),
            "ATUIN_KEY_PATH".into(),
            "ATUIN_META__DB_PATH".into(),
            "ATUIN_DAEMON__ADDRESS".into(),
        ]);
    }

    let mut spec = SandboxSpec {
        backend,
        placement,
        image,
        worktree,
        mounts,
        env,
        env_overrides,
        // Strip the repo-targeting git env inside the sandbox: bwrap/systemd
        // inherit the host env, so an `unset GIT_DIR …` at the top of the wrapped
        // script ensures a sandboxed shell/agent can't be misdirected at the
        // shared `.git` (defense in depth atop the read-only `.git/config` mount).
        env_block,
        // A profile with a no-network floor (sealed) overrides the configured
        // network mode; otherwise the worktree's `[sandbox] network` stands.
        network: lower_universal_deny(
            if profile.forces_no_network() {
                Network::None
            } else {
                cfg.network
            },
            &cfg.network_block,
        ),
        egress_requested: cfg.network == Network::Allowlist,
        network_allow: cfg.network_allow.clone(),
        network_block: cfg.network_block.clone(),
        read_only_root: profile.read_only_root(),
        no_new_privileges: profile.no_new_privileges(),
        pids_limit: profile.pids_limit(),
        drop_capabilities: profile.drop_capabilities(),
        add_capabilities: profile.add_capabilities(),
        file_access: cfg.file_access,
        ports: cfg.ports.clone(),
        gpu: cfg.gpu.clone(),
        limits: SandboxLimits::from(&cfg.limits),
        volumes: cfg
            .volumes
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        volume_owners: cfg
            .volume_owners
            .iter()
            .map(|(name, owner)| (name.clone(), owner.clone()))
            .collect(),
        compose: cfg.compose.clone(),
        build: cfg.build.clone(),
        init_script: (!cfg.init_script.trim().is_empty()).then(|| cfg.init_script.clone()),
        // Explicit opt-in, or an OCI-backed local repo with devenv.nix when
        // `devenv` is on PATH.  Auto-detection is OCI-only: for bwrap/systemd
        // the host toolchain is already mounted and the user's login shell
        // already activates the devenv env — running `devenv shell` inside
        // bwrap would fail because the Nix daemon socket is not mounted there.
        devenv: cfg.devenv
            || (backend.is_oci()
                && !loc.is_remote()
                && PathBuf::from(loc.path()).join("devenv.nix").is_file()
                && util::have("devenv")),
        // Resolve the absolute devenv path at spec-build time so OCI containers
        // (which don't inherit the host PATH) can still exec it directly.
        devenv_path: util::which_path("devenv"),
        name: name.to_string(),
        vpn: {
            if cfg.vpn.is_enabled()
                && cfg.network.resolved() == Network::Host
                && !profile.forces_no_network()
                && !universal_deny
            {
                msg::warn(
                    "sandbox: [sandbox] network=host conflicts with a VPN tunnel \
                     (host networking is what the tunnel isolates from); the worktree \
                     will join the tunnel instead of sharing the host network.",
                );
            }
            if universal_deny {
                None
            } else {
                build_vpn_spec(&cfg.vpn, name, profile)
            }
        },
        oci_host: (!cfg.oci_host.trim().is_empty()).then(|| cfg.oci_host.trim().to_string()),
        oci_runtime: (!cfg.oci_runtime.trim().is_empty())
            .then(|| cfg.oci_runtime.trim().to_string()),
        // Default off: the resolver has no idea whether this pane is a
        // daemon-routed center tab or an ephemeral chrome pane. The pane owner
        // (the host's launch-spec builder) flips it on for daemon-backed panes.
        daemon_persistent: false,
        seal_home,
        hidden_paths,
        // WS00-P1-03 stub: no egress plan until WS04-P2-08 resolves one.
        egress: None,
        git_integrity_refusal: None,
    };
    if let Some(probe) = probed_git.take()
        && let Some(miss) = crate::sandbox_floor::git_integrity_gate(&spec, &probe)
    {
        if spec.seal_home.is_some() {
            spec.git_integrity_refusal = Some(miss);
        } else {
            warn_git_fallback_once(&loc.path(), &miss);
        }
    }
    if abi_ok && nix_daemon && !add_nix_daemon_access(&mut spec) {
        // Only nag when explicitly requested; the auto backstop stays silent.
        msg::warn(
            "sandbox: [sandbox] nix_daemon is on but no host Nix daemon socket was \
             found (/nix/var/nix/daemon-socket/socket); leaving it off. Tier A \
             (inject_devshell) still provides the devShell tools read-only.",
        );
    }
    Some(spec)
}

/// Close every writable mount that could expose an unverified shared-admin
/// fence source. An unsafe source can alias the worktree, so protect that mount
/// too; common/admin read-only alone would leave the alias writable.
fn fail_closed_git_mounts(
    mounts: &mut [Mount],
    common: &std::path::Path,
    admin: Option<&std::path::Path>,
    protect_worktree: bool,
) {
    let worktree_dest = mounts.first().map(|m| m.dest.clone());
    for mount in mounts {
        if mount.dest.as_str() == common.as_os_str()
            || admin.is_some_and(|path| mount.dest.as_str() == path.as_os_str())
            || (protect_worktree
                && worktree_dest
                    .as_deref()
                    .is_some_and(|path| mount.dest == path))
        {
            mount.ro = true;
        }
    }
}

/// Apply the fail-closed mount plan for a remote fence result. `true` means
/// the unresolved fence source must be removed from the bind list.
fn protect_remote_fence_failure(
    mounts: &mut [Mount],
    common: &std::path::Path,
    admin: Option<&std::path::Path>,
    result: Option<RemoteDir>,
) -> bool {
    match result {
        Some(RemoteDir::Real) => false,
        Some(RemoteDir::Absent) => {
            fail_closed_git_mounts(mounts, common, admin, false);
            true
        }
        Some(RemoteDir::Unsafe) | None => {
            fail_closed_git_mounts(mounts, common, admin, true);
            true
        }
    }
}

/// Add the path-preserving daemon socket mount and `NIX_REMOTE=daemon` to a
/// resolved sandbox spec. Returns false when this host has no Nix daemon socket.
/// Host callers that use this for automatic access must first establish the
/// narrower policy (interactive, local, non-sealed profile, and local backend).
pub fn add_nix_daemon_access(spec: &mut SandboxSpec) -> bool {
    const SOCK_DIR: &str = "/nix/var/nix/daemon-socket";
    if !std::path::Path::new(SOCK_DIR).join("socket").exists() {
        return false;
    }
    spec.mounts.push(Mount {
        host: SOCK_DIR.to_string(),
        dest: SOCK_DIR.to_string(),
        ro: true,
        cache: false,
    });
    spec.env
        .push(("NIX_REMOTE".to_string(), "daemon".to_string()));
    true
}

/// Name prefix for every container thegn creates (per-worktree sandboxes).
pub const CONTAINER_PREFIX: &str = "thegn-";

/// Return a versioned SHA-256 token for a worktree's exact platform path bytes.
/// The token is stable across process restarts and does not normalize case,
/// separators, punctuation, or Unicode.
fn worktree_name_digest(worktree: &[u8]) -> String {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(b"thegn.sandbox-worktree-name.v2\0");
    hasher.update((worktree.len() as u64).to_be_bytes());
    hasher.update(worktree);
    crate::util::hex_lower(hasher.finalize())
}

fn compact_name_digest(domain: &[u8], identity: &[u8]) -> String {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(domain);
    hasher.update((identity.len() as u64).to_be_bytes());
    hasher.update(identity);
    let digest = crate::util::hex_lower(hasher.finalize());
    digest[..32].to_string()
}

fn sandbox_name_prefix(value: &str, max_chars: usize) -> String {
    let slug = util::slugify(value);
    let prefix: String = slug.chars().take(max_chars).collect();
    if prefix.is_empty() {
        "sandbox".to_string()
    } else {
        prefix
    }
}

/// The deterministic, bounded per-worktree container name. The readable prefix
/// is only a hint; the versioned digest binds the name to the exact path bytes.
pub fn container_name(worktree: &str) -> String {
    container_name_for_identity(worktree.as_bytes(), worktree, None)
}

fn container_name_for_identity(worktree: &[u8], display: &str, profile: Option<&str>) -> String {
    let (prefix, digest) = match profile {
        Some(profile) if !profile.is_empty() && profile != "default" => {
            let mut identity = Vec::with_capacity(16 + profile.len() + worktree.len());
            identity.extend_from_slice(&(profile.len() as u64).to_be_bytes());
            identity.extend_from_slice(profile.as_bytes());
            identity.extend_from_slice(&(worktree.len() as u64).to_be_bytes());
            identity.extend_from_slice(worktree);
            (
                format!(
                    "{}-{}",
                    sandbox_name_prefix(profile, 2)
                        .chars()
                        .take(2)
                        .collect::<String>(),
                    &worktree_name_digest(worktree)[..13]
                ),
                compact_name_digest(b"thegn.sandbox-profile-name.v2\0", &identity)[..28]
                    .to_string(),
            )
        }
        _ => (
            sandbox_name_prefix(display, 8),
            compact_name_digest(b"thegn.sandbox-worktree-name.v2\0", worktree),
        ),
    };
    format!("{CONTAINER_PREFIX}v2-{prefix}-{digest}")
}

/// Per-profile variant when a profile is active. It binds the profile and
/// worktree together in a length-delimited digest. Falls back to `container_name`
/// when `profile` is `None` or `"default"`.
pub fn container_name_with_profile(worktree: &str, profile: Option<&str>) -> String {
    container_name_for_identity(worktree.as_bytes(), worktree, profile)
}

/// Construct a name from a platform path without requiring it to be UTF-8.
/// This is the lossless entry point for callers that already hold a `Path`.
pub fn container_name_for_path(worktree: &std::path::Path) -> String {
    let bytes = worktree.as_os_str().as_encoded_bytes();
    let display = worktree.to_string_lossy();
    container_name_for_identity(bytes, &display, None)
}

/// Construct a bounded name from the exact platform path bytes and profile.
pub fn container_name_for_path_with_profile(
    worktree: &std::path::Path,
    profile: Option<&str>,
) -> String {
    let bytes = worktree.as_os_str().as_encoded_bytes();
    let display = worktree.to_string_lossy();
    container_name_for_identity(bytes, &display, profile)
}

pub(crate) fn worktree_name_token_for_path(worktree: &std::path::Path) -> String {
    let digest = worktree_name_digest(worktree.as_os_str().as_encoded_bytes());
    digest[..13].to_string()
}

/// Container name derived from the config profile used by the create site.
///
/// Config values are trimmed before being passed to
/// [`container_name_with_profile`]; keeping that normalization here lets
/// ownership checks use the same identity as container creation.
pub fn container_name_for_config_profile(worktree: &str, profile: &str) -> String {
    let profile = profile.trim();
    container_name_with_profile(worktree, (!profile.is_empty()).then_some(profile))
}

/// LEGACY suffix that marked the (since-removed) embedded agent's own
/// separately-hardened container. Kept so teardown/reconciliation still cleans
/// up containers created by older builds. Chosen to be collision-resistant
/// against worktree slugs that happen to end in `-agent`.
pub const AGENT_CONTAINER_SUFFIX: &str = "-tgagent";

/// The legacy agent container name, derived from the worktree container name
/// `base` — only used to `rm -f` leftovers from older builds.
pub fn agent_container_name(base: &str) -> String {
    format!("{base}{AGENT_CONTAINER_SUFFIX}")
}

/// Strip [`AGENT_CONTAINER_SUFFIX`] so reverse lookups (orphan reconciliation,
/// event→worktree mapping) treat the agent container as its worktree's.
pub fn strip_agent_suffix(name: &str) -> &str {
    name.strip_suffix(AGENT_CONTAINER_SUFFIX).unwrap_or(name)
}

/// Suffix marking a worktree's VPN sidecar — the companion container that owns
/// the tunnel's network namespace (the worktree container joins it via
/// `--network container:<sidecar>`). Deterministic from the worktree container
/// name so the bring-up (`thegn-svc::vpn`), the `--network` wiring
/// (`oci_create_opts`), and teardown all agree without a registry lookup.
pub const VPN_SIDECAR_SUFFIX: &str = "-tgvpn";

/// The VPN sidecar container name, derived from the worktree container name `base`.
pub fn vpn_sidecar_name(base: &str) -> String {
    format!("{base}{VPN_SIDECAR_SUFFIX}")
}

/// Strip [`VPN_SIDECAR_SUFFIX`] so orphan reconciliation maps a stray sidecar
/// back to its worktree.
pub fn strip_vpn_suffix(name: &str) -> &str {
    name.strip_suffix(VPN_SIDECAR_SUFFIX).unwrap_or(name)
}

/// One running container, as listed by the OCI runtime — feeds the panel's
/// SANDBOXES section. `ours` is a prefix-based candidate until the host stamps
/// it against this profile's known worktrees and observed backends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerInfo {
    pub name: String,
    pub image: String,
    pub status: String,
    pub ours: bool,
    pub backend: String,
    pub cpu: String,
    pub mem: String,
    pub net: String,
    pub containment: String,
    pub mounts: String,
}

fn container_info(name: String, image: String, status: String, backend: &str) -> ContainerInfo {
    let ours = name.starts_with(CONTAINER_PREFIX);
    ContainerInfo {
        name,
        image,
        status,
        ours,
        backend: backend.to_string(),
        cpu: String::new(),
        mem: String::new(),
        net: String::new(),
        containment: "worktree+caches".into(),
        mounts: String::new(),
    }
}

/// Proven container identities for worktrees known to one thegn profile.
///
/// Listing parsers only mark names with the thegn prefix as candidates. The
/// host uses this set to lower that candidate bit unless both the exact
/// profile-aware name and the backend match a known worktree.
#[derive(Debug, Clone, Default)]
pub struct OwnedContainers {
    // Exact container names per proven backend. The host rebuilds this set on
    // the event loop for every hydrate and container refresh, so lookups stay
    // O(1) per listed row instead of scanning every worktree's identities.
    identities: std::collections::HashMap<Backend, std::collections::HashSet<String>>,
}

impl OwnedContainers {
    /// Build identities from worktree paths and their last observed backends.
    /// Backends that cannot list OCI containers do not establish ownership, so
    /// those worktrees are skipped before their names are derived.
    pub fn new<'a>(
        profile: &str,
        worktrees: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
    ) -> Self {
        let mut identities: std::collections::HashMap<Backend, std::collections::HashSet<String>> =
            std::collections::HashMap::new();
        for (path, observed) in worktrees {
            let Some(backend) = observed.and_then(Backend::parse).filter(|backend| {
                matches!(
                    backend,
                    Backend::Podman | Backend::PodmanRootful | Backend::Docker
                )
            }) else {
                continue;
            };
            let base = container_name_for_config_profile(path, profile);
            let names = identities.entry(backend).or_default();
            names.insert(vpn_sidecar_name(&base));
            names.insert(agent_container_name(&base));
            names.insert(base);
        }
        Self { identities }
    }

    /// Whether an exact container name is proven on the same parsed OCI backend.
    pub fn owns(&self, name: &str, backend: &str) -> bool {
        let Some(backend) = Backend::parse(backend) else {
            return false;
        };
        self.identities
            .get(&backend)
            .is_some_and(|names| names.contains(name))
    }

    /// Lower prefix candidates that are not proven, then keep the listing order.
    pub fn stamp(&self, rows: &mut [ContainerInfo]) {
        for row in rows.iter_mut() {
            row.ours = row.ours && self.owns(&row.name, &row.backend);
        }
        rows.sort_by(|a, b| (!a.ours, &a.name).cmp(&(!b.ours, &b.name)));
    }

    /// Number of proven container identities (test-only introspection).
    #[cfg(test)]
    fn identity_count(&self) -> usize {
        self.identities.values().map(|names| names.len()).sum()
    }
}

/// Parse `podman ps --format json` (one JSON array; `Names` is a list).
pub fn parse_podman_ps(json: &str) -> Vec<ContainerInfo> {
    let Ok(rows) = serde_json::from_str::<Vec<serde_json::Value>>(json) else {
        return Vec::new();
    };
    rows.into_iter()
        .filter_map(|r| {
            let name = r.get("Names")?.as_array()?.first()?.as_str()?.to_string();
            let image = r.get("Image").and_then(|v| v.as_str()).unwrap_or("").into();
            let status = r
                .get("Status")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .into();
            Some(container_info(name, image, status, "podman"))
        })
        .collect()
}

/// Parse `docker ps --format '{{json .}}'` (NDJSON; `Names` is a string).
pub fn parse_docker_ps(ndjson: &str) -> Vec<ContainerInfo> {
    ndjson
        .lines()
        .filter_map(|line| {
            let r: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
            let name = r.get("Names")?.as_str()?.to_string();
            let image = r.get("Image").and_then(|v| v.as_str()).unwrap_or("").into();
            let status = r
                .get("Status")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .into();
            Some(container_info(name, image, status, "docker"))
        })
        .collect()
}

/// The running containers, thegn-owned first, **without** per-container stats.
/// Probes rootless podman, rootful podman, then docker; one fast `ps`
/// subprocess per backend on the caller's (background) thread. Empty when no
/// OCI runtime is installed.
///
/// This is the cheap ambient listing (names, image, status/health) the Sandbox
/// panel section and monitor rows need on their visible demand cadence. The expensive
/// `stats --no-stream` enrichment is [`running_containers_with_stats`], run only
/// while a surface that displays per-container CPU/mem is visible (the monitor's
/// Containers tab, or the Sandbox section's expanded stats) — see the host's
/// visibility gate. Running `stats` unconditionally every 5s forever was a
/// standing cost this split removes.
pub fn running_containers() -> Vec<ContainerInfo> {
    running_containers_impl(false)
}

/// [`running_containers`] plus per-container CPU/mem/net from `stats
/// --no-stream` (one extra subprocess per backend — on docker it can take over a
/// second). Call only behind the visibility gate.
pub fn running_containers_with_stats() -> Vec<ContainerInfo> {
    running_containers_impl(true)
}

fn running_containers_impl(with_stats: bool) -> Vec<ContainerInfo> {
    running_containers_with(
        with_stats,
        crate::sandbox_backend::available_for_listing,
        |backend, args| run_local_output(&backend_prefix(backend), args),
        oci_stats,
        docker_resolves_to_podman,
    )
}

fn docker_resolves_to_podman() -> bool {
    let mut argv = backend_prefix(Backend::Docker);
    argv.push("--version".into());
    output_with_timeout(&argv, PROBE_TIMEOUT)
        .is_ok_and(|(ok, stdout)| ok && stdout.to_ascii_lowercase().contains("podman"))
}

fn running_containers_with(
    with_stats: bool,
    mut available: impl FnMut(Backend) -> RuntimeProbe,
    mut run: impl FnMut(Backend, &[&str]) -> Option<String>,
    mut stats: impl FnMut(Backend) -> std::collections::HashMap<String, ContainerStat>,
    mut docker_resolves_to_podman: impl FnMut() -> bool,
) -> Vec<ContainerInfo> {
    let mut out = Vec::new();
    if available(Backend::Podman) == RuntimeProbe::Present
        && let Some(stdout) = run(Backend::Podman, &["ps", "--format", "json"])
    {
        let mut rows = parse_podman_ps(&stdout);
        if with_stats {
            apply_stats(&mut rows, &stats(Backend::Podman));
        }
        out.extend(rows);
    }
    if available(Backend::PodmanRootful) == RuntimeProbe::Present
        && let Some(stdout) = run(Backend::PodmanRootful, &["ps", "--format", "json"])
    {
        let mut rows = parse_podman_ps(&stdout);
        for r in &mut rows {
            r.backend = "podman-rootful".into();
        }
        if with_stats {
            apply_stats(&mut rows, &stats(Backend::PodmanRootful));
        }
        out.extend(rows);
    }
    // Docker is listed even when podman returned rows: a host can run both
    // engines. Only suppress same-name rows when the docker command resolves to
    // the podman-docker shim; real engines can own same-named containers.
    if available(Backend::Docker) == RuntimeProbe::Present
        && let Some(stdout) = run(Backend::Docker, &["ps", "--format", "{{json .}}"])
    {
        let mut rows = parse_docker_ps(&stdout);
        if !out.is_empty() && docker_resolves_to_podman() {
            let seen: std::collections::HashSet<String> =
                out.iter().map(|c: &ContainerInfo| c.name.clone()).collect();
            rows.retain(|c| !seen.contains(&c.name));
        }
        if with_stats {
            apply_stats(&mut rows, &stats(Backend::Docker));
        }
        out.extend(rows);
    }
    out.sort_by_key(|c| (!c.ours, c.name.clone()));
    out
}

/// Aggregate disk footprint of thegn's container estate (the Containers-tab
/// header). Runs `system df` + owned image/volume listings + `ps -a` across the
/// detected docker/podman backends — one subprocess set per backend, bounded by
/// `PROBE_TIMEOUT`. Impure (subprocesses live here, beside `running_containers`);
/// the argv builders and parsers it composes are the pure `sandbox_manage` half.
///
/// Call only behind the visibility gate and on a slow cadence — `docker system
/// df` walks the layer stores. Backends whose daemon is down are skipped (the
/// probe cache makes that cheap); an `apple` engine present marks the total
/// partial (it has no `df` op).
pub fn container_footprint() -> crate::sandbox_manage::ContainerFootprint {
    use crate::sandbox_manage as m;
    let mut fp = m::ContainerFootprint::default();
    let run = |prefix: &[String], argv: &[String]| -> Option<String> {
        let a: Vec<&str> = argv.iter().map(String::as_str).collect();
        run_local_output(prefix, &a)
    };
    for backend in [Backend::Podman, Backend::PodmanRootful, Backend::Docker] {
        if available(&Placement::Local, backend) != RuntimeProbe::Present {
            continue;
        }
        let prefix = backend_prefix(backend);
        if let Some(argv) = m::mgmt_list_argv(backend)
            && let Some(out) = run(&prefix, &argv)
        {
            let rows = if backend == Backend::Docker {
                parse_docker_ps(&out)
            } else {
                parse_podman_ps(&out)
            };
            fp.containers += rows.iter().filter(|c| c.ours).count() as u64;
        }
        if let Some(argv) = m::mgmt_image_list_argv(backend)
            && let Some(out) = run(&prefix, &argv)
        {
            fp.images += m::owned_image_count(&m::parse_owned_images(&out));
        }
        if let Some(argv) = m::mgmt_volume_list_argv(backend)
            && let Some(out) = run(&prefix, &argv)
        {
            fp.volumes += m::parse_owned_volumes(&out).len() as u64;
        }
        match m::mgmt_df_argv(backend).and_then(|argv| run(&prefix, &argv)) {
            Some(out) => {
                let du = m::parse_system_df(&out);
                fp.add_disk_usage(du);
            }
            None => fp.partial = true,
        }
    }
    // An apple engine owns containers but has no `df` op — the total is a floor.
    if available(&Placement::Local, Backend::Apple) == RuntimeProbe::Present {
        fp.partial = true;
    }
    fp
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ContainerStat {
    pub cpu: String,
    pub mem: String,
    pub net: String,
}

fn apply_stats(
    rows: &mut [ContainerInfo],
    stats: &std::collections::HashMap<String, ContainerStat>,
) {
    for r in rows {
        if let Some(st) = stats.get(&r.name) {
            r.cpu = st.cpu.clone();
            r.mem = st.mem.clone();
            r.net = st.net.clone();
        }
    }
}

fn oci_stats(backend: Backend) -> std::collections::HashMap<String, ContainerStat> {
    let mut map = std::collections::HashMap::new();
    let Some(stdout) = run_local_output(
        &backend_prefix(backend),
        &["stats", "--no-stream", "--format", "json"],
    ) else {
        return map;
    };
    for (name, st) in parse_stats_rows(&stdout) {
        map.insert(name, st);
    }
    map
}

fn first_str<'a>(value: &'a serde_json::Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(serde_json::Value::as_str))
}

pub fn parse_stats_rows(output: &str) -> Vec<(String, ContainerStat)> {
    let parse_one = |v: serde_json::Value| -> Option<(String, ContainerStat)> {
        let name = first_str(&v, &["Name", "Names", "name"])?.to_string();
        let cpu = first_str(&v, &["CPUPerc", "CPU", "cpu_percent"])
            .unwrap_or("")
            .to_string();
        let mem = first_str(&v, &["MemUsage", "Mem", "mem_usage"])
            .unwrap_or("")
            .split('/')
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        let net = first_str(&v, &["NetIO", "net_io"])
            .unwrap_or("")
            .to_string();
        Some((name, ContainerStat { cpu, mem, net }))
    };
    if let Ok(rows) = serde_json::from_str::<Vec<serde_json::Value>>(output) {
        return rows.into_iter().filter_map(parse_one).collect();
    }
    output
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line.trim()).ok())
        .filter_map(parse_one)
        .collect()
}

/// Derive the default [`Placement`] from `[sandbox.remote]` + the worktree's
/// `GitLoc` — `Local`, or an `Ssh` target (a remote worktree's own ssh target
/// wins over the configured `[sandbox.remote] host`). The named-environment
/// layer bypasses this with [`resolve_placed`] when an env selects k8s/provider.
pub fn placement_from_loc(cfg: &SandboxConfig, loc: &GitLoc) -> Placement {
    let kind = match cfg.remote.transport {
        RemoteTransport::Ssh => TransportKind::Ssh,
        RemoteTransport::Mosh => TransportKind::Mosh,
    };
    if let Some(ssh) = loc.ssh() {
        // Carry the target's ssh knobs into the placement rather than rebuilding
        // from the bare triple: `SshPlacement::plain` leaves them `None`, so a
        // target reachable only with `-i`/`-F` (any local VM) would produce a
        // placement that cannot connect — while the *control-plane* reads for the
        // same worktree, which go through `SshTarget::ssh_base`, still could.
        // Two commands for one host that disagree on how to reach it is the
        // hardest kind of this bug to see.
        let mut p = SshPlacement::plain(ssh.host.clone(), ssh.port, ssh.forward_agent, kind);
        p.ssh_config = ssh.ssh_config.clone();
        p.jump_host = ssh.jump_host.clone();
        p.identity = ssh.identity.clone();
        p.extra_args = ssh.extra_args.clone();
        Placement::Ssh(p)
    } else if cfg.remote.is_remote() {
        Placement::Ssh(SshPlacement::plain(
            cfg.remote.host.clone(),
            cfg.remote.port,
            cfg.remote.forward_agent,
            kind,
        ))
    } else {
        Placement::Local
    }
}

use crate::sandbox_backend::{Fallthrough, HostOs, SandboxMissing, available, pick_backend_with};
pub use crate::sandbox_backend::{ProbePass, placement_reachable, probe_pass_guard};

/// The default containment image, pinned by **digest** rather than the
/// `stable` tag it was resolved from.
///
/// A tag is a mutable pointer the registry owner can retarget at any time, so
/// `debian:stable` meant the default sandbox ran whatever that name resolved to
/// on the day it was pulled — with no record of what that was. A digest is
/// content-addressed: the registry cannot substitute different bytes under it,
/// and `thegn doctor` can state exactly what the containment boundary is made
/// of.
///
/// This is the multi-arch OCI **index** digest (linux/amd64, arm64/v8, arm/v5,
/// arm/v7, 386, ppc64le, riscv64, s390x), not a single platform's manifest, so
/// every supported host still resolves its own architecture.
///
/// Updating it is deliberate: re-resolve the tag and record what moved.
///
/// ```sh
/// # Resolves docker.io/library/debian:stable to its current index digest.
/// skopeo inspect --raw docker://docker.io/library/debian:stable |
///     sha256sum
/// ```
///
/// The tag is kept alongside the digest (`name:tag@sha256:…`, which both
/// Docker and Podman accept) so the reference still says what it IS. The
/// runtime resolves the digest; the tag is documentation.
///
/// Pinned 2026-09-21 from `debian:stable`.
pub const DEFAULT_OCI_IMAGE: &str = "docker.io/library/debian:stable@sha256:2bf225230f05881b6a36d20f484088f408c9a1309edc730c0bf01f15e635d411";

pub(crate) fn effective_image(spec: &SandboxSpec) -> String {
    spec.image
        .clone()
        .unwrap_or_else(|| DEFAULT_OCI_IMAGE.to_string())
}

/// Whether an image reference is content-addressed (`…@sha256:…`) rather than
/// a mutable tag.
///
/// A configured tag stays the user's choice, but it is a choice the rest of
/// the system should be able to see and report, not a silent default.
pub fn image_is_digest_pinned(image: &str) -> bool {
    // Reuse the real reference parser rather than re-deriving digest syntax:
    // one grammar, one place it can be wrong.
    crate::image::ImageRef::parse(image).is_ok_and(|r| r.manifest_list_digest.is_some())
}

/// `--entrypoint` argv that neutralizes whatever ENTRYPOINT an image declares.
///
/// Without this the runtime PREPENDS the image's own ENTRYPOINT to the command
/// we asked for, so `run … <image> sleep infinity` actually executes
/// `<image-entrypoint> sleep infinity`. An image whose entrypoint is hostile —
/// or merely a wrapper that execs something else — therefore chooses what runs
/// inside the containment boundary, with every mount and grant the sandbox was
/// given.
///
/// Naming `sleep` as the entrypoint outright is stronger than clearing it with
/// an empty string: it is unambiguous across Docker and Podman, and the
/// container's PID 1 is then exactly what we named regardless of image
/// metadata.
pub(crate) fn entrypoint_override() -> [String; 2] {
    ["--entrypoint".into(), "sleep".into()]
}

pub fn health_check(spec: &SandboxSpec) -> bool {
    if !spec.backend.is_oci() {
        return true;
    }
    // Judge the same resolved view that ensure used to create the container.
    launchable(spec)
        .map(|view| {
            let (running, reusable) = container_status(&view);
            running && reusable
        })
        .unwrap_or(false)
}

/// Check whether the named container is running AND has all the bind-mounts
/// the spec requires. Returns `(running, mounts_ok)`.
///
/// Uses a single `inspect --format` call (one subprocess, `PROBE_TIMEOUT`
/// bound) for both questions. The format emits an `OK` sentinel first line so
/// we can distinguish "container missing / inspect failed" (no sentinel) from
/// "running but mounts differ".
/// Whether an OCI create (`oci_create_opts`) actually emits a `-v` bind for this
/// mount. The DNS/hosts files are deliberately skipped for OCI backends (the
/// runtime synthesizes its own — see `oci_create_opts`), so `container_status`
/// must use the *same* predicate when it verifies the running container's binds,
/// or it demands mounts that were never created and force-recreates forever.
fn oci_emits_mount(m: &Mount) -> bool {
    !matches!(m.dest.as_str(), "/etc/resolv.conf" | "/etc/hosts")
}

/// Whether `oci_create_opts` adds the devenv `/nix:/nix:ro` bind for this spec.
/// Shared with the sealed-reuse check so the `/nix` tolerance there is exactly
/// the bind the CURRENT spec would itself create, never a leftover.
fn emits_nix_bind(spec: &SandboxSpec) -> bool {
    spec.devenv
        && spec
            .devenv_path
            .as_deref()
            .is_some_and(|p| p.starts_with("/nix"))
        && std::path::Path::new("/nix").exists()
        && guest_shares_host_abi(spec.backend, crate::sandbox_backend::host_os())
}

/// Label stamped at create recording whether the container was built for a
/// sealed (`$HOME`-hiding) spec. The container name is per worktree, NOT per
/// profile, so reuse must compare it or a `hardened` container (ro `$HOME`,
/// `~/.gnupg` rw) would be reused by a later `sealed` launch.
const SEAL_LABEL: &str = "thegn.seal_home";
pub(crate) const POLICY_LABEL: &str = "thegn.policy";

pub(crate) fn expected_policy(spec: &SandboxSpec) -> String {
    let sealed = sealed_view(spec);
    crate::sandbox_policy_fp::policy_fingerprint(&sealed, vpn_sidecar_join(&sealed).is_some())
}

/// Whether a running container's bind sources satisfy the spec. Non-sealed: the
/// required set must be a subset (historic behaviour). Sealed: the live set must
/// EQUAL the required one — an extra bind could be `~/.ssh` — apart from the
/// `/nix` bind `oci_create_opts` adds itself for devenv, and only when the
/// current spec would still add it (`nix_expected`): a container created with
/// devenv on is recreated once devenv is off; and `/dev/null`, the source of the
/// runtime-dir socket masks (it exposes nothing).
fn mounts_match(
    required: &std::collections::HashSet<&str>,
    active: &std::collections::HashSet<&str>,
    sealed: bool,
    nix_expected: bool,
) -> bool {
    if !required.iter().all(|r| active.contains(r)) {
        return false;
    }
    !sealed
        || active
            .iter()
            .all(|a| required.contains(a) || (nix_expected && *a == "/nix") || *a == "/dev/null")
}

/// Judge `inspect` output in thegn's probe format: line 1 `RUNNING` (or empty),
/// line 2 the [`SEAL_LABEL`] value, line 3 the [`POLICY_LABEL`] value (empty
/// when absent), then one bind source per line. Returns `(running, reusable)`.
/// Reuse requires the seal and policy labels to match and the mounts to pass;
/// an absent policy label identifies a legacy container and forces recreation.
fn judge_inspect(
    stdout: &str,
    required: &std::collections::HashSet<&str>,
    sealed: bool,
    nix_expected: bool,
    expected_fp: &str,
) -> (bool, bool) {
    let mut lines = stdout.lines();
    if lines.next() != Some("RUNNING") {
        return (false, false);
    }
    let label = lines.next().unwrap_or("").trim();
    let label_ok = if sealed { label == "1" } else { label != "1" };
    let policy = lines.next().unwrap_or("").trim();
    let active: std::collections::HashSet<&str> = lines.filter(|l| !l.is_empty()).collect();
    (
        true,
        label_ok && policy == expected_fp && mounts_match(required, &active, sealed, nix_expected),
    )
}

/// `(running, mounts_ok)` parsed from Apple `container inspect`'s JSON.
///
/// Apple's CLI diverges from docker/podman on both halves of the probe, and
/// silently: `container container inspect` is not a command ("Plugin
/// 'container-container' not found" — its `inspect` is top-level, with no noun),
/// and it has **no Go templates** at all (`--format` is an unknown option).
/// Running the docker-shaped probe against it therefore always answered "not
/// running", so a container thegn had just successfully created was declared a
/// failure and the backend fell out of the chain — with the container left
/// running. `gc_list_argv` already documents the same "no `ps`, no templates"
/// divergence for the sweep; this is its `inspect` twin.
///
/// Shape (verified against `container` 1.2.2):
/// `[{ "status": { "state": "running" }, "configuration": { "mounts": [ { "source": … } ] } }]`
#[cfg(test)]
pub(crate) fn parse_apple_inspect(stdout: &str, required: &[&str]) -> (bool, bool) {
    parse_apple_inspect_sealed(stdout, required, false, false)
}

/// Apple has no verified `--label`, so a sealed spec is judged on mounts alone
/// (and, because it never receives host mounts, equality is cheap and strict).
/// A sealed spec also refuses reuse when `configuration.mounts` is absent (as
/// distinct from present and empty): with no label to lean on, an unreadable
/// mount list must not pass as "nothing extra bound".
fn parse_apple_inspect_sealed(
    stdout: &str,
    required: &[&str],
    sealed: bool,
    nix_expected: bool,
) -> (bool, bool) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(stdout) else {
        return (false, false);
    };
    let Some(first) = v.as_array().and_then(|a| a.first()) else {
        return (false, false);
    };
    let running = first
        .get("status")
        .and_then(|s| s.get("state"))
        .and_then(|s| s.as_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("running"));
    if !running {
        return (false, false);
    }
    let mounts = first
        .get("configuration")
        .and_then(|c| c.get("mounts"))
        .and_then(|m| m.as_array());
    if sealed && mounts.is_none() {
        return (true, false);
    }
    let active: std::collections::HashSet<&str> = mounts
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("source")?.as_str())
                .collect()
        })
        .unwrap_or_default();
    let req: std::collections::HashSet<&str> = required.iter().copied().collect();
    (true, mounts_match(&req, &active, sealed, nix_expected))
}

fn apple_policy_reusable(_expected: &str, _observed: &str, _mounts_match: bool) -> bool {
    // The runtime does not expose a verifiable policy identity. A label-shaped
    // value supplied by a caller cannot authorize retained reuse.
    false
}

/// Force-remove this spec's container on the SAME daemon `run -d` creates it on.
///
/// Must go through `oci_prefix` (which carries `sudo -n` for rootful, and
/// `--url`/`--connection`/`-H` for `oci_host`): a bare `<rt> rm` hits the local
/// rootless store and silently no-ops on a rootful or remote container, after
/// which the recreate fails "name in use".
///
/// Fires even for a `daemon_persistent` spec. A container whose bind is wrong
/// can never become right — its mount namespace was fixed at create — so
/// persisting it is strictly worse than paying for a recreate.
pub(crate) fn remove_container(spec: &SandboxSpec) -> Option<bool> {
    let mut rm = oci_prefix(spec);
    rm.extend(["rm".into(), "-f".into(), spec.name.clone()]);
    run_control_owned(spec, &rm, PROBE_TIMEOUT)
}

/// Best-effort removal for cleanup callers that do not need to report status.
/// The post-create drift path uses `remove_and_confirm_container` instead.
pub(crate) fn remove_container_best_effort(spec: &SandboxSpec) {
    if remove_container(spec).is_none() {
        tracing::debug!(
            target: "thegn::sandbox",
            container = %spec.name,
            backend = spec.backend.label(),
            "best-effort container removal timed out or could not start"
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemovalConfirmation {
    Removed,
    RemoveFailed,
    StillPresent,
    Unconfirmed,
}

/// Apply and verify bounded cleanup after a newly-created container fails its
/// mount identity check. `inspect` returns `Some(true)` when the container is
/// still present, `Some(false)` when it is absent, and `None` when its state is
/// unknown.
pub(crate) fn remove_and_confirm_with(
    remove: impl FnOnce() -> Option<bool>,
    inspect: impl FnOnce() -> Option<bool>,
) -> RemovalConfirmation {
    match remove() {
        Some(true) => match inspect() {
            Some(true) => RemovalConfirmation::StillPresent,
            Some(false) => RemovalConfirmation::Removed,
            None => RemovalConfirmation::Unconfirmed,
        },
        Some(false) => RemovalConfirmation::RemoveFailed,
        None => RemovalConfirmation::Unconfirmed,
    }
}

fn remove_and_confirm_container(spec: &SandboxSpec) -> RemovalConfirmation {
    let result = remove_and_confirm_with(
        || remove_container(spec),
        || container_inspect_presence(spec),
    );
    if result != RemovalConfirmation::Removed {
        tracing::warn!(
            target: "thegn::sandbox",
            container = %spec.name,
            backend = spec.backend.label(),
            ?result,
            "mount-drift cleanup could not confirm container removal"
        );
    }
    result
}

fn container_inspect_presence(spec: &SandboxSpec) -> Option<bool> {
    let mut inspect = oci_prefix(spec);
    if spec.backend == Backend::Apple {
        inspect.extend(["inspect".into(), spec.name.clone()]);
    } else {
        inspect.extend(["container".into(), "inspect".into(), spec.name.clone()]);
    }
    let full = spec.placement.control_argv(&inspect);
    match output_and_stderr_with_timeout(&full, PROBE_TIMEOUT) {
        Ok((true, _, _)) => Some(true),
        Ok((false, _, stderr)) if inspect_reports_missing_container(spec.backend, &stderr) => {
            Some(false)
        }
        Ok((false, _, _)) | Err(_) => None,
    }
}

fn inspect_reports_missing_container(backend: Backend, stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    if [
        "connection refused",
        "connection timed out",
        "could not resolve hostname",
        "unable to connect",
        "unable to upgrade connection",
        "error dialing backend",
        "ssh: connect to host",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
    {
        return false;
    }
    match backend {
        Backend::Docker => lower.contains("no such object:"),
        Backend::Podman | Backend::PodmanRootful => {
            lower.contains("no such container") || lower.contains("no container with name or id")
        }
        Backend::Apple => lower.contains("no container with name or id"),
        _ => false,
    }
}

pub(crate) fn mount_drift_cleanup_error(
    container: &str,
    why: &str,
    cleanup: RemovalConfirmation,
) -> String {
    let detail = match cleanup {
        RemovalConfirmation::Removed => format!("container '{container}' was removed"),
        RemovalConfirmation::RemoveFailed => {
            format!("removal of container '{container}' failed; manual cleanup may be required")
        }
        RemovalConfirmation::StillPresent => format!(
            "container '{container}' is still present after a successful remove command; manual cleanup may be required"
        ),
        RemovalConfirmation::Unconfirmed => format!(
            "removal of container '{container}' could not be confirmed; manual cleanup may be required"
        ),
    };
    format!("sandbox mount drift after create: {why}; {detail}; the launch was refused")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OwnerVerdict {
    Ours,
    Legacy,
    Foreign(String),
    Unknown,
}

pub(crate) fn owner_label_probe_argv(spec: &SandboxSpec) -> Vec<String> {
    let mut argv = oci_prefix(spec);
    argv.extend([
        "container".into(),
        "inspect".into(),
        "--format".into(),
        format!(
            "{{{{index .Config.Labels \"{}\"}}}}",
            crate::sandbox_manage::WORKTREE_LABEL_KEY
        ),
        spec.name.clone(),
    ]);
    argv
}

pub(crate) fn owner_verdict(probe: Option<(bool, String)>, expected: &str) -> OwnerVerdict {
    let Some((true, stdout)) = probe else {
        return OwnerVerdict::Unknown;
    };
    let value = stdout.trim();
    if value.is_empty() || value == "<no value>" {
        OwnerVerdict::Legacy
    } else if value == expected {
        OwnerVerdict::Ours
    } else {
        OwnerVerdict::Foreign(value.to_owned())
    }
}

fn container_owner(spec: &SandboxSpec) -> OwnerVerdict {
    if spec.backend == Backend::Apple {
        return OwnerVerdict::Legacy;
    }
    let argv = owner_label_probe_argv(spec);
    let probe = if spec.placement.is_local() {
        output_with_timeout(&argv, PROBE_TIMEOUT).ok()
    } else {
        output_control_owned(spec, &argv, PROBE_TIMEOUT)
    };
    owner_verdict(
        probe,
        &crate::sandbox_manage::worktree_label_value(spec.worktree.as_os_str().as_encoded_bytes()),
    )
}

pub(crate) fn foreign_owner_refusal(
    spec: &SandboxSpec,
    verdict: &OwnerVerdict,
) -> Option<EnterError> {
    let message = match verdict {
        OwnerVerdict::Foreign(_) => format!(
            "sandbox container '{}' belongs to another worktree (a different path with the same container name); it was left running and this launch was refused",
            spec.name
        ),
        OwnerVerdict::Unknown => format!(
            "sandbox container '{}' exists but its owning worktree could not be read; it was left running and this launch was refused",
            spec.name
        ),
        OwnerVerdict::Legacy => format!(
            "sandbox container '{}' has no verified worktree owner; it was left running and this launch was refused",
            spec.name
        ),
        OwnerVerdict::Ours => return None,
    };
    Some(refusal(spec, RefusalClass::ContainerOwner, None, message))
}

/// Return `(running, reusable)` after checking the policy label, mounts, and
/// the runtime image id against the current local image id. Docker reports
/// both ids as `sha256:<64 hex>`; Podman reports both as bare 64-hex ids.
/// Apple containers are always recreated because its CLI has no verified
/// policy label, complete live-policy probe, or image-id probe.
fn container_status(spec: &SandboxSpec) -> (bool, bool) {
    container_status_for_create(spec, false)
}

fn container_status_for_create(spec: &SandboxSpec, after_create: bool) -> (bool, bool) {
    let sealed = spec.seal_home.is_some();
    let nix_expected = emits_nix_bind(spec);
    let expected_fp = expected_policy(spec);
    let required: std::collections::HashSet<&str> = spec
        .mounts
        .iter()
        .filter(|m| oci_emits_mount(m))
        .map(|m| m.host.as_str())
        .collect();

    // Emit "RUNNING" if actually running (not "created"/"exited"), then one
    // bind-mount source per line. A container in "created" state passes inspect
    // but cannot accept exec sessions — we must not treat it as healthy.
    let fmt = "{{if .State.Running}}RUNNING{{end}}\n{{index .Config.Labels \"thegn.seal_home\"}}\n{{index .Config.Labels \"thegn.policy\"}}\n{{range .Mounts}}{{if eq .Type \"bind\"}}{{.Source}}\n{{end}}{{end}}thegn-image:{{.Image}}\n";
    let mut argv = oci_prefix(spec);
    // For remote worktrees the transport wraps the argv; for local we call
    // podman/docker directly. run_control_t_owned gives us the timeout but
    // discards stdout, so we use output_with_timeout for local transport and
    // fall back to run_control_owned (exit-code only → assume stale) for remote.
    if spec.placement.is_local() {
        // Apple's `container` has no `container` noun and no Go templates — see
        // `parse_apple_inspect`. Ask it in its own dialect and parse the JSON.
        if spec.backend == Backend::Apple {
            argv.extend(["inspect".into(), spec.name.clone()]);
            let (ok, stdout) = match output_with_timeout(&argv, PROBE_TIMEOUT) {
                Ok(result) => result,
                Err(_) => return (false, false),
            };
            if !ok && stdout.is_empty() {
                return (false, false); // container doesn't exist
            }
            let req: Vec<&str> = required.iter().copied().collect();
            // Apple has no verified policy identity. Existing containers are
            // never retained across launches; the post-create probe may still
            // verify mounts for the container just created from this spec.
            let (running, mounts_match) =
                parse_apple_inspect_sealed(&stdout, &req, sealed, nix_expected);
            return (
                running,
                if after_create {
                    mounts_match
                } else {
                    apple_policy_reusable(&expected_fp, "", mounts_match)
                },
            );
        }
        argv.extend([
            "container".into(),
            "inspect".into(),
            "--format".into(),
            fmt.to_string(),
            spec.name.clone(),
        ]);
        let (ok, stdout) = match output_with_timeout(&argv, PROBE_TIMEOUT) {
            Ok(result) => result,
            Err(_) => return (false, false),
        };
        if !ok && stdout.is_empty() {
            return (false, false); // container doesn't exist
        }
        // First line must be "RUNNING" — "CREATED" / "EXITED" / missing → not usable.
        let (inspect_stdout, container_image) = split_image_line(&stdout);
        let verdict = judge_inspect(
            &inspect_stdout,
            &required,
            sealed,
            nix_expected,
            &expected_fp,
        );
        if verdict != (true, true) {
            return verdict;
        }
        let image_argv = image_id_argv(spec);
        match output_with_timeout(&image_argv, PROBE_TIMEOUT) {
            Ok((true, expected_image)) => (
                true,
                image_reusable(container_image.as_deref(), Some(expected_image.as_str())),
            ),
            Ok((false, _)) | Err(_) => (true, false),
        }
    } else {
        // Remote: run the same inspect command over SSH to verify mounts.
        let mut remote_argv = oci_prefix(spec);
        remote_argv.extend([
            "container".into(),
            "inspect".into(),
            "--format".into(),
            fmt.to_string(),
            spec.name.clone(),
        ]);
        let Some((_, stdout)) = output_control_owned(spec, &remote_argv, PROBE_TIMEOUT) else {
            return (false, false);
        };
        let (inspect_stdout, container_image) = split_image_line(&stdout);
        let verdict = judge_inspect(
            &inspect_stdout,
            &required,
            sealed,
            nix_expected,
            &expected_fp,
        );
        if verdict != (true, true) {
            return verdict;
        }
        let image_argv = image_id_argv(spec);
        match output_control_owned(spec, &image_argv, PROBE_TIMEOUT) {
            Some((true, expected_image)) => (
                true,
                image_reusable(container_image.as_deref(), Some(expected_image.as_str())),
            ),
            Some((false, _)) | None => (true, false),
        }
    }
}

/// Build the runtime probe for the local id of the spec's effective image.
fn image_id_argv(spec: &SandboxSpec) -> Vec<String> {
    let mut argv = oci_prefix(spec);
    argv.extend([
        "image".into(),
        "inspect".into(),
        "--format".into(),
        "{{.Id}}".into(),
        effective_image(spec),
    ]);
    argv
}

/// Docker and Podman expose image ids with and without the `sha256:` prefix.
/// Empty, placeholder, abbreviated, and non-hex values are deliberately
/// unparseable so an uncertain runtime identity can never authorize reuse.
fn normalize_image_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let id = trimmed.strip_prefix("sha256:").unwrap_or(trimmed);
    if id.len() != 64 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(id.to_ascii_lowercase())
}

/// Reuse is allowed only when both runtime-reported ids normalize and match.
fn image_reusable(container: Option<&str>, expected: Option<&str>) -> bool {
    match (
        container.and_then(normalize_image_id),
        expected.and_then(normalize_image_id),
    ) {
        (Some(container), Some(expected)) => container == expected,
        _ => false,
    }
}

/// Remove the trailing image-id line before passing inspect output to
/// `judge_inspect`, whose remaining lines retain their established positions.
/// Only the final line is metadata: a bind source named `thegn-image:x` earlier
/// in the output remains an ordinary mount source.
fn split_image_line(stdout: &str) -> (String, Option<String>) {
    // Docker 29 appends its own newline after the template's trailing `\n`
    // (`…thegn-image:sha256:…\n\n`); Podman does not. Drop every trailing
    // line break so both shapes expose the image line as the final line —
    // otherwise the id was lost and every fresh container read as drifted.
    let without_final_newline = stdout.trim_end_matches(['\n', '\r']);
    let Some((rest, final_line)) = without_final_newline.rsplit_once('\n') else {
        return (stdout.to_string(), None);
    };
    let Some(image_id) = final_line.strip_prefix("thegn-image:") else {
        return (stdout.to_string(), None);
    };
    (
        format!("{rest}\n"),
        Some(image_id.trim_end_matches('\r').to_string()),
    )
}

/// Ensure any persistent state exists (OCI: a keep-alive container we `exec`
/// into). No-op for host-toolchain backends and `none`.
pub fn ensure(spec: &SandboxSpec) -> anyhow::Result<()> {
    let report = ensure_attested(spec, &host_compose_guard())?;
    if let Some(reason) = report.compose_unverified {
        msg::warn(&format!(
            "Compose config could not be inspected ({reason}); protected host binds were not checked; isolation reported as host-process"
        ));
    }
    Ok(())
}

fn host_compose_guard() -> crate::sandbox_compose::ComposeGuard {
    crate::sandbox_compose::ComposeGuard::for_host(&crate::sandbox_control_guard::control_dirs())
}

/// Ensure sandbox state and report whether Compose's effective config was checked.
pub fn ensure_attested(
    spec: &SandboxSpec,
    guard: &crate::sandbox_compose::ComposeGuard,
) -> anyhow::Result<crate::sandbox_compose::EnsureReport> {
    ensure_build_transport_before_provisioning(spec, || {
        let launchable = &*launchable(spec).map_err(anyhow::Error::new)?;
        if let Some(compose) = launchable.compose_spec() {
            return crate::sandbox_compose::up_and_verify(launchable, &compose, guard);
        }
        ensure_noncompose(launchable)?;
        Ok(crate::sandbox_compose::EnsureReport::default())
    })
}

fn ensure_build_transport_before_provisioning<T>(
    spec: &SandboxSpec,
    provision: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    if spec.build.is_some()
        && spec.backend.is_oci()
        && let Some(reason) = spec.placement.transport_refusal()
    {
        anyhow::bail!(
            "{} build refused before provisioning: {reason}",
            spec.backend.binary()
        );
    }
    provision()
}

fn ensure_noncompose(spec: &SandboxSpec) -> anyhow::Result<()> {
    if !spec.backend.is_oci() {
        return Ok(());
    }

    fn post_create_check(
        spec: &SandboxSpec,
        admitted: &[(String, crate::sandbox_mountcheck::MountIdentity)],
    ) -> Result<bool, anyhow::Error> {
        use crate::progress::{SandboxPhase, emit};

        let (running, reusable) = container_status_for_create(spec, true);
        match crate::sandbox_mountcheck::post_create_verdict(
            running,
            reusable,
            crate::sandbox_mountcheck::identity_drift(admitted, &|path| {
                crate::sandbox_mountcheck::mount_identity(std::path::Path::new(path))
            }),
        ) {
            crate::sandbox_mountcheck::PostCreate::Ready => {
                emit(SandboxPhase::PhaseDone);
                Ok(true)
            }
            crate::sandbox_mountcheck::PostCreate::NotRunning => Ok(false),
            crate::sandbox_mountcheck::PostCreate::Drift { why, path } => {
                let cleanup = remove_and_confirm_container(spec);
                let err = mount_drift_cleanup_error(&spec.name, &why, cleanup);
                emit(SandboxPhase::PhaseFailed { err: err.clone() });
                Err(anyhow::Error::new(refusal(
                    spec,
                    RefusalClass::MountDrift,
                    path,
                    err,
                )))
            }
        }
    }

    // A local Dockerfile build (devcontainer `build`) produces a tag no registry
    // has — skip the pull-prefetch; it's built below, right before create.
    if spec.build.is_none() {
        crate::sandbox_prefetch::prefetch_image(spec)?;
    }

    let rt = spec.backend.binary();

    // Single inspect call: are we running, and do policy and mounts match?
    let (running, mounts_ok) = container_status(spec);
    if running {
        // A matching mount/policy probe does not establish which worktree owns
        // this name. Require the exact path label before either reusing or
        // replacing a live container; legacy and unreadable containers are
        // retained for explicit migration. Apple's runtime cannot emit or
        // inspect these labels, so its retained containers are recreated.
        if spec.backend != Backend::Apple
            && let Some(error) = foreign_owner_refusal(spec, &container_owner(spec))
        {
            return Err(anyhow::Error::new(error));
        }
        if spec.backend == Backend::Apple {
            return Err(anyhow::Error::new(refusal(
                spec,
                RefusalClass::ContainerOwner,
                None,
                format!(
                    "sandbox container '{}' is running, but Apple container cannot verify its owner or live policy; it was left untouched and this launch was refused",
                    spec.name
                ),
            )));
        }
        if mounts_ok {
            return Ok(()); // already running with the correct mounts
        }
        // Stale policy or mounts — force-remove and fall through to recreate.
        msg::warn(&format!(
            "sandbox: container '{}' policy, image or mounts changed (config changed); recreating",
            spec.name
        ));
        remove_container_best_effort(spec);
    }
    // Build the image now (synchronous, correct ordering) when a Dockerfile
    // build was requested — the tag is `spec.image`, so the run below finds it.
    crate::sandbox_build::build_image(spec)?;
    if !spec.volume_owners.is_empty() {
        let mut runner = |argv: &[String]| {
            let full = spec.placement.control_argv(argv);
            let timeout = if spec.placement.is_local() {
                PROBE_TIMEOUT
            } else {
                REMOTE_PROBE_TIMEOUT
            };
            output_and_stderr_with_timeout(&full, timeout).ok()
        };
        crate::sandbox_volume_owner::claim_volumes(spec, &util::xdg_state_home(), &mut runner)
            .map_err(anyhow::Error::new)?;
    }
    let admitted = crate::sandbox_mountcheck::admitted_identities(spec).map_err(|path| {
        anyhow::Error::new(refusal(
            spec,
            RefusalClass::MountAttestationUnsupported,
            Some(path),
            "the host cannot attest a writable local bind source before container creation".into(),
        ))
    })?;
    use crate::progress::{SandboxPhase, emit};
    emit(SandboxPhase::ContainerCreate {
        backend: spec.backend.label(),
    });
    let stdin_secret_env = stdin_oci_secret_env(spec);
    let (argv, stdin) = oci_create_argv_and_stdin(spec, oci_create_opts(spec)?, &stdin_secret_env)?;
    // Keep the create's stderr: it is the only place the runtime says WHY, and
    // for the commonest macOS failure (a bind the VM cannot resolve) it names the
    // exact path. `run_control_owned` would drop it.
    let envfile_dir = util::xdg_state_home().join(SECRET_ENV_DIR_REL);
    let envfile = oci_env_file_arg(&argv);
    let create_result = match stdin {
        Some(input) => stderr_with_timeout_stdin(&argv, RUN_TIMEOUT, input),
        None => stderr_with_timeout(&argv, RUN_TIMEOUT),
    };
    cleanup_oci_env_file(&envfile_dir, envfile.as_deref());
    let create_err = match create_result {
        Ok((_, stderr)) => stderr,
        Err(error) => format!("container create process failed: {error}"),
    };
    // Don't trust the exit code of `podman run -d`: on NixOS with broken
    // --userns keep-id, crun exits 0 but leaves the container in "created"
    // state. Verify it is actually running before declaring success.
    if post_create_check(spec, &admitted)? {
        return Ok(());
    }

    // A refused bind is terminal for this spec: the mount set is what the runtime
    // rejected, and every retry below varies something else (the user namespace),
    // so retrying only rediscovers the next unshared path and still ends in a
    // generic error. Fail now, naming the path and the fix.
    if let Some(missing) = crate::sandbox_mountcheck::parse_unshared_bind(&create_err) {
        let failure = crate::sandbox_mountcheck::mount_failure(
            &crate::sandbox_mountcheck::MountProbe {
                backend: spec.backend,
                os: crate::sandbox_backend::host_os(),
                file_access: spec.file_access,
                worktree: &crate::sandbox_preflight::canonical_worktree(spec),
                missing,
            },
            &|b| crate::util::have(b),
        );
        emit(SandboxPhase::PhaseFailed {
            err: failure.headline.clone(),
        });
        anyhow::bail!(failure.one_line())
    }

    // Some rootless Podman/crun combinations (seen on NixOS) fail every
    // container started with `--userns keep-id` even though ordinary rootless
    // containers work. Retry without keep-id so an explicit rootless Podman
    // selection still produces a real container instead of forcing host use.
    if spec.backend == Backend::Podman {
        remove_container_best_effort(spec);
        let (retry, stdin) = oci_create_argv_and_stdin(
            spec,
            oci_create_opts_with_keep_id(spec, false)?,
            &stdin_secret_env,
        )?;
        let retry_envfile = oci_env_file_arg(&retry);
        match stdin {
            Some(input) => drop(stderr_with_timeout_stdin(&retry, RUN_TIMEOUT, input)),
            None => drop(stderr_with_timeout(&retry, RUN_TIMEOUT)),
        }
        cleanup_oci_env_file(&envfile_dir, retry_envfile.as_deref());
        if post_create_check(spec, &admitted)? {
            msg::warn(
                "podman --userns keep-id failed; continuing with rootless podman default user namespace",
            );
            return Ok(());
        }
    }

    // Name the requested runtime and the placement when its create fails. On an
    // unprobed placement (remote, or a macOS engine in a VM) this is the only
    // honest feedback: thegn could not check that engine's PATH or /dev/kvm, so
    // a silent substitution would be the alternative.
    let err = match spec.oci_runtime.as_deref() {
        Some(runtime) => crate::sandbox_runtime::create_failure_message(
            runtime,
            &spec.placement.label(),
            create_err.trim(),
        ),
        None => format!("could not start {rt} container '{}'", spec.name),
    };
    emit(SandboxPhase::PhaseFailed { err: err.clone() });
    anyhow::bail!(err)
}

/// Tear down the container for a worktree identified only by its local path.
/// Tries all OCI backends; logs best-effort failures at debug level. Intended for background
/// cleanup when a worktree is closed and only its path is known (no cfg/loc).
pub fn teardown_by_path(worktree: &str) {
    let state_home = util::xdg_state_home();
    let placement = Placement::Local;
    teardown_by_path_with(
        &state_home,
        std::path::Path::new(worktree),
        &placement,
        |backend| available(&placement, backend),
        run_control_t_owned,
    );
    let record = state_home.join("thegn/compose-projects").join(format!(
        "{}.adopted",
        crate::sandbox_compose::hashed_project_name(
            &container_name(worktree),
            std::path::Path::new(worktree)
        )
    ));
    if let Err(error) = std::fs::remove_file(record)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::debug!(target: "thegn::sandbox", %error, "unable to remove Compose adoption record");
    }
}

fn teardown_by_path_with(
    state_home: &std::path::Path,
    worktree: &std::path::Path,
    placement: &Placement,
    mut probe: impl FnMut(Backend) -> RuntimeProbe,
    mut run: impl FnMut(&Placement, &[String], Duration) -> Option<bool>,
) {
    let name = container_name(&worktree.to_string_lossy());
    let registered = crate::sandbox_compose::registered_project_records(state_home, worktree);
    let mut projects =
        crate::sandbox_compose::teardown_projects_for(state_home, &name, &[worktree]);
    projects.retain(|project| {
        !registered
            .iter()
            .any(|record| record.project.as_str() == project.as_str())
    });
    for backend in Backend::oci_runtimes() {
        if probe(backend) == RuntimeProbe::Present {
            run_teardown_argvs(
                placement,
                backend,
                teardown_argvs(backend, None, &name, &projects),
                &mut run,
            );
        }
    }

    for record in registered {
        let Some(argv) = crate::sandbox_compose::down_argv_for(
            record.backend,
            record.oci_host.as_deref(),
            &record.project,
        ) else {
            continue;
        };
        match run(
            placement,
            &placement.control_argv(&argv),
            crate::sandbox_compose::COMPOSE_DOWN_TIMEOUT,
        ) {
            Some(true) => crate::sandbox_compose::forget_registered_project_in(state_home, &record),
            Some(false) => tracing::debug!(
                backend = record.backend.label(),
                project = %record.project,
                "sandbox Compose project teardown failed; retaining its registration"
            ),
            None => tracing::debug!(
                backend = record.backend.label(),
                project = %record.project,
                "sandbox Compose project teardown unavailable or timed out; retaining its \
                 registration"
            ),
        }
    }
}

/// Remove a worktree's persistent container (OCI backends). Best-effort. Runs on
/// the worktree's host (local or remote, per its `GitLoc`).
pub fn teardown(cfg: &SandboxConfig, loc: &GitLoc, name: &str) {
    let placement = placement_from_loc(cfg, loc);
    teardown_placed(cfg, &placement, loc, name);
}

/// Remove a worktree's persistent container using its already-resolved placement.
/// The worktree destroy path uses this when a named environment selected SSH.
pub fn teardown_placed(cfg: &SandboxConfig, placement: &Placement, loc: &GitLoc, name: &str) {
    if let Err(error) = teardown_placed_checked(cfg, placement, loc, name) {
        tracing::warn!(target: "thegn::sandbox", %error, container = name, "sandbox teardown incomplete");
    }
}

/// Why a placed teardown could not reach a remote OCI runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlacedTeardownError {
    NoRuntime,
    Unreachable { commands: usize },
}

impl std::fmt::Display for PlacedTeardownError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoRuntime => f.write_str("no OCI runtime answered on the worktree's host"),
            Self::Unreachable { commands } => write!(
                f,
                "{commands} teardown command(s) could not reach the worktree's host or timed out"
            ),
        }
    }
}

impl std::error::Error for PlacedTeardownError {}

/// Remove a placed container, reporting remote runtime absence or unreachable commands.
pub fn teardown_placed_checked(
    cfg: &SandboxConfig,
    placement: &Placement,
    loc: &GitLoc,
    name: &str,
) -> Result<(), PlacedTeardownError> {
    let state_home = util::xdg_state_home();
    teardown_placed_with(
        cfg,
        placement,
        loc,
        name,
        &state_home,
        |backend| available(placement, backend),
        run_control_t_owned,
    )
}

fn teardown_placed_with(
    cfg: &SandboxConfig,
    placement: &Placement,
    loc: &GitLoc,
    name: &str,
    state_home: &std::path::Path,
    mut probe: impl FnMut(Backend) -> RuntimeProbe,
    mut run: impl FnMut(&Placement, &[String], Duration) -> Option<bool>,
) -> Result<(), PlacedTeardownError> {
    if !cfg.enabled {
        return Ok(());
    }
    // Drive the same remote daemon the create used, or `None` for the local
    // daemon; without this an `[sandbox] oci_host` container is never removed
    // (rm hits the local daemon, which never held it) and leaks forever.
    let oci_host = (!cfg.oci_host.trim().is_empty()).then(|| cfg.oci_host.trim());
    let projects = teardown_projects_for_loc(state_home, loc, name, !placement.is_local());
    // Try whichever OCI runtimes are available; the container only exists under one.
    let mut present = false;
    let mut unreachable = 0;
    for b in Backend::oci_runtimes() {
        if probe(b) == RuntimeProbe::Present {
            present = true;
            for argv in teardown_argvs(b, oci_host, name, &projects) {
                let timeout = if argv.iter().any(|arg| arg == "down") {
                    crate::sandbox_compose::COMPOSE_DOWN_TIMEOUT
                } else {
                    PROBE_TIMEOUT
                };
                match run(placement, &argv, timeout) {
                    Some(true) => {}
                    Some(false) => {
                        tracing::debug!(backend = b.label(), "sandbox teardown command failed")
                    }
                    None => {
                        unreachable += 1;
                        tracing::debug!(
                            backend = b.label(),
                            "sandbox teardown command unavailable or timed out"
                        );
                    }
                }
            }
        }
    }
    if !placement.is_local() && !present {
        return Err(PlacedTeardownError::NoRuntime);
    }
    if unreachable > 0 {
        return Err(PlacedTeardownError::Unreachable {
            commands: unreachable,
        });
    }
    Ok(())
}

/// Resolve teardown project paths from a Git location and its remote mount mode.
pub(crate) fn teardown_projects_for_loc(
    state_home: &std::path::Path,
    loc: &GitLoc,
    name: &str,
    remote: bool,
) -> Vec<String> {
    let loc_path = loc.path();
    let mut worktrees = vec![std::path::Path::new(&loc_path)];
    if remote {
        // remote_sync::retarget_if_remote_oci calls host::mount_remote_worktree
        // with remote_sync::REMOTE_WORKTREE_DEST for materialized checkouts.
        worktrees.push(std::path::Path::new("/workspace"));
    }
    crate::sandbox_compose::teardown_projects_for(state_home, name, &worktrees)
}

fn run_teardown_argvs(
    placement: &Placement,
    backend: Backend,
    argvs: Vec<Vec<String>>,
    run: &mut impl FnMut(&Placement, &[String], Duration) -> Option<bool>,
) {
    for argv in argvs {
        let timeout = if argv.iter().any(|arg| arg == "down") {
            crate::sandbox_compose::COMPOSE_DOWN_TIMEOUT
        } else {
            PROBE_TIMEOUT
        };
        match run(placement, &placement.control_argv(&argv), timeout) {
            Some(true) => {}
            Some(false) => {
                tracing::debug!(backend = backend.label(), "sandbox teardown command failed")
            }
            None => tracing::debug!(
                backend = backend.label(),
                "sandbox teardown command unavailable or timed out"
            ),
        }
    }
}

/// Build container and Compose cleanup commands for one runtime. Compose down
/// is intentionally separate from `rm -f`: it removes the project network and
/// any orphan services while using the same OCI daemon connection.
pub(crate) fn teardown_argvs(
    backend: Backend,
    oci_host: Option<&str>,
    name: &str,
    compose_projects: &[String],
) -> Vec<Vec<String>> {
    let agent = agent_container_name(name);
    let vpn = vpn_sidecar_name(name);
    let mut remove = oci_prefix_for(backend, oci_host);
    remove.extend(["rm".into(), "-f".into(), name.into(), agent, vpn]);
    let mut commands = vec![remove];
    for project in compose_projects {
        if let Some(down) = crate::sandbox_compose::down_argv_for(backend, oci_host, project) {
            commands.push(down);
        }
    }
    commands
}

/// Stop or restart a container by name (OCI backends): `action` is `"stop"`
/// or `"restart"`. `backend` is the container's own runtime (from the probe
/// row) so the command goes straight to the right daemon rather than the
/// teardown-style fan-out. Runs on the worktree's host (local or remote, per
/// its `GitLoc`). Best-effort; returns whether the runtime acknowledged.
/// Subprocess seam — exercised by the Sandbox panel's `s`/`r` keys.
pub fn container_control(
    cfg: &SandboxConfig,
    loc: &GitLoc,
    backend: Backend,
    name: &str,
    action: &str,
) -> bool {
    let placement = placement_from_loc(cfg, loc);
    let oci_host = (!cfg.oci_host.trim().is_empty()).then(|| cfg.oci_host.trim());
    let mut argv = oci_prefix_for(backend, oci_host);
    argv.extend([action.to_string(), name.to_string()]);
    // `stop` honors the container's stop-grace (default 10s) before SIGKILL,
    // and `restart` pays it twice — give it comfortably more than that.
    let _timeout = Duration::from_secs(45);
    run_control_t_owned(&placement, &argv, _timeout).unwrap_or(false)
}

/// The argv that tails a container's logs (`<runtime> logs --tail 200 -f`),
/// for the host to run in an interactive pane. Pure.
pub fn container_logs_argv(cfg: &SandboxConfig, backend: Backend, name: &str) -> Vec<String> {
    let oci_host = (!cfg.oci_host.trim().is_empty()).then(|| cfg.oci_host.trim());
    let mut argv = oci_prefix_for(backend, oci_host);
    argv.extend([
        "logs".into(),
        "--tail".into(),
        "200".into(),
        "-f".into(),
        name.to_string(),
    ]);
    argv
}

/// Run the host-side `[sandbox] prepare` hooks for a worktree: each command via
/// `sh -lc` in the worktree dir, sequentially, on a background thread
/// (fire-and-forget — a failing hook is the user's script's concern). These run
/// on the HOST — with the writable Nix store, daemon, and full network — unlike
/// `init_script`, which runs *inside* the sandbox. Returns immediately; no-op
/// for an empty hook list. Subprocess seam (cov_ignore), exercised by smoke.
pub fn run_prepare(worktree: &std::path::Path, cmds: &[String]) {
    let cmds: Vec<String> = cmds
        .iter()
        .filter(|c| !c.trim().is_empty())
        .cloned()
        .collect();
    if cmds.is_empty() {
        return;
    }
    let wt = worktree.to_path_buf();
    crate::thread_name::spawn_named("thegn-sbx-hooks", move || {
        for c in &cmds {
            // `detached`: null stdio + own group so a hook can't steal the tty.
            // best-effort: prepare hook: advisory; a failing hook doesn't block the launch
            let _ = crate::util::detached("sh")
                .arg("-lc")
                .arg(c)
                .current_dir(&wt)
                .status();
        }
    });
}

/// Build the full argv for an interactive pane running `inner` (a shell command
/// string, e.g. `${SHELL:-/bin/sh} -l` or `claude`). Callers must propagate a
/// volume refusal; it must never become host fallback or a shell shim. The
/// backend invocation is wrapped in mosh/ssh when the placement is remote.
pub fn enter_argv(spec: &SandboxSpec, inner: &str) -> Result<Vec<String>, EnterError> {
    enter_argv_guarded(spec, inner).map(EnterArgv::into_spawned)
}

/// Build an interactive pane argv while retaining ownership of any systemd
/// secret env-file until the caller hands the argv to a spawned unit. Callers
/// that may fail or decline to spawn after building should use this function.
pub fn enter_argv_guarded(spec: &SandboxSpec, inner: &str) -> Result<EnterArgv, EnterError> {
    enter_argv_guarded_with_compose_container(spec, None, inner)
}

/// Enter a Compose service by the exact full container ID inspected during
/// preflight. If that container disappeared, engine-level exec fails closed.
pub fn enter_argv_guarded_with_compose_container(
    spec: &SandboxSpec,
    container_id: Option<&str>,
    inner: &str,
) -> Result<EnterArgv, EnterError> {
    enter_argv_guarded_role(spec, container_id, inner, false)
}

/// [`enter_argv_guarded`] for a sandboxed background job (sealed gate, stage
/// executor, queue agent): background resource caps only, none of the
/// pane-only limits (`CPUQuota`, `MemoryHigh`, `MemorySwapMax`, `OOMPolicy`).
pub fn enter_argv_guarded_background(
    spec: &SandboxSpec,
    inner: &str,
) -> Result<EnterArgv, EnterError> {
    enter_argv_guarded_role(spec, None, inner, true)
}

fn enter_argv_guarded_role(
    spec: &SandboxSpec,
    container_id: Option<&str>,
    inner: &str,
    background: bool,
) -> Result<EnterArgv, EnterError> {
    validate_env_exports(spec)?;
    let spec = &*launchable(spec)?;
    let script = wrap_script(spec, inner);
    // A compose-backed spec with a named service attaches through
    // `docker compose exec <service>` — no container-name guessing.
    let mut entered = if let Some(compose) = spec
        .compose_spec()
        .filter(|c| spec.backend.is_oci() && c.has_service())
    {
        let target = crate::sandbox_compose::ComposeTarget::for_spec(spec)
            .map_err(|error| refusal(spec, RefusalClass::ComposeTarget, None, error.to_string()))?;
        let workdir = (spec.file_access != FileAccess::None)
            .then(|| spec.worktree.to_string_lossy().into_owned());
        let argv = match container_id {
            Some(id) => crate::sandbox_compose::exec_container_argv(
                &target,
                id,
                workdir.as_deref(),
                &script,
                true,
            ),
            None => crate::sandbox_compose::exec_argv(
                &target,
                &crate::sandbox_compose::project_for(spec),
                &compose,
                workdir.as_deref(),
                &script,
                true,
            ),
        }
        .ok_or_else(|| {
            refusal(
                spec,
                RefusalClass::ComposeServiceMissing,
                None,
                "Compose service is missing".into(),
            )
        })?;
        EnterArgv {
            argv,
            env_file: None,
            omitted_secrets: Vec::new(),
            sandbox_name: spec.name.clone(),
        }
    } else {
        backend_enter_argv_guarded(spec, &script)?
    };
    if background {
        detach_background_tty(&mut entered.argv);
    }
    // Cap the pane's CPU on host-toolchain backends (no-op unless configured; see
    // [`crate::sandbox_cpucap`]). OCI/Systemd cap inline in their backend argv.
    entered.argv = if background {
        crate::sandbox_cpucap::wrap_background_entry_argv(spec, entered.argv)
    } else {
        crate::sandbox_cpucap::wrap_pane_argv(spec, entered.argv)
    };
    entered.argv = spec.placement.interactive_argv(&entered.argv);
    Ok(entered)
}

/// Compose init-script + safe.directory + devenv into the `sh -lc` body that the
/// backend ultimately runs. The chosen program is `exec`'d so it owns the pane.
fn wrap_script(spec: &SandboxSpec, inner: &str) -> String {
    let mut s = String::new();
    if spec.backend.is_oci() {
        // Bind-mounted worktree is owned by a different uid under userns/root.
        s.push_str("git config --global --add safe.directory '*' >/dev/null 2>&1 || true\n");
    }
    // Unset blocked env keys (e.g. master API key when a scoped key replaces it).
    for key in &spec.env_block {
        writeln!(s, "unset {key}").expect("writing to String cannot fail");
    }
    // Inject per-agent env overrides (e.g. scoped virtual API key from the proxy).
    s.push_str(&render_override_exports(&spec.env_overrides));
    if let Some(init) = &spec.init_script {
        s.push_str(init);
        s.push('\n');
    }
    // The inner command may already carry `exec` (for example shell_inner_override).
    let bare = inner
        .strip_prefix("exec ")
        .map(str::trim_start)
        .unwrap_or(inner);
    let compound = inner.contains("&&")
        || inner.contains("||")
        || inner.contains('|')
        || inner.contains(';')
        || inner.contains('\n');
    let login_snippet = inner.starts_with("# thegn-oci-login-snippet\n");
    if spec.devenv && !login_snippet {
        // Prefer the absolute path resolved at spec-build time so OCI containers
        // (which don't inherit the host PATH) can exec devenv without it being on
        // their default PATH.
        let devenv = spec.devenv_path.as_deref().unwrap_or("devenv");
        if compound {
            // `devenv shell -- <argv>` takes ONE command. Splicing a compound
            // expression after it lets the outer shell parse the operators:
            // `exec devenv shell -- command -v zsh && exec zsh -l; …` execs
            // devenv for `command -v zsh` alone and the rest never runs. Hand
            // the whole expression to a shell inside the devenv environment.
            let quoted = inner.replace('\'', "'\\''");
            write!(
                s,
                "exec {} shell -- /bin/sh -c '{quoted}'",
                util::sh_quote(devenv)
            )
            .expect("writing to String cannot fail");
        } else {
            write!(s, "exec {} shell -- {bare}", util::sh_quote(devenv))
                .expect("writing to String cannot fail");
        }
    } else if compound {
        // Compound expressions (e.g. a shell probe chain like
        // `command -v zsh && exec zsh -l; exec bash -l`, or an `||` fallback
        // like `claude --resume || claude`) must NOT be prefixed with `exec` —
        // `exec` only accepts a single simple command, and a failed `exec`
        // (command not found) exits the shell before any `||`/`;` fallback can
        // run. Running the expression directly lets the individual `exec` calls
        // inside it handle process replacement. (`||` is caught before the bare
        // `|` check, but either substring is enough to skip the prefix.)
        s.push_str(inner);
    } else {
        write!(s, "exec {bare}").expect("writing to String cannot fail");
    }
    s
}

/// Validate names before using them as shell syntax, and reject NUL values
/// before they can be lost or changed at a process boundary.
fn validate_env_exports(spec: &SandboxSpec) -> Result<(), EnterError> {
    let valid_name = |name: &str| {
        let mut bytes = name.bytes();
        matches!(bytes.next(), Some(b'A'..=b'Z' | b'a'..=b'z' | b'_'))
            && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    };
    if spec.env_block.iter().any(|name| !valid_name(name))
        || spec
            .env_overrides
            .iter()
            .any(|(name, value)| !valid_name(name) || value.contains('\0'))
    {
        return Err(refusal(
            spec,
            RefusalClass::InvalidEnvironment,
            None,
            "sandbox environment refused: invalid name or NUL value".into(),
        ));
    }
    Ok(())
}

/// Render sorted, shell-quoted override exports for use by sandbox entry
/// scripts and protected environment carriers.
fn render_override_exports(overrides: &std::collections::HashMap<String, String>) -> String {
    let mut sorted: Vec<(&str, &str)> = overrides
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    sorted.sort_by_key(|(key, _)| *key);
    let mut exports = String::new();
    for (key, value) in sorted {
        let safe = value.replace('\'', "'\\''");
        writeln!(exports, "export {key}='{safe}'").expect("writing to String cannot fail");
    }
    exports
}

/// The extra read-only bind a bwrap sandbox needs so `/etc/resolv.conf`
/// resolves (THE-730), or `None`. `None` for `network = none`, when the target
/// is already reachable, or when a configured mount already covers the
/// directory (e.g. a `/run/systemd/resolve:ro` workaround): no duplicate bind.
fn bwrap_resolver_bind(spec: &SandboxSpec, hardcoded_parents: &[&str]) -> Option<String> {
    let dir = crate::sandbox_mounts::resolver_bind_dir(
        std::path::Path::new("/etc/resolv.conf"),
        std::path::Path::new("/run"),
        BWRAP_SUBSTRATE,
    )?;
    resolver_bind_filter(spec, hardcoded_parents, &dir)
}

/// Pure policy half of [`bwrap_resolver_bind`], with the resolved dir injected.
fn resolver_bind_filter(
    spec: &SandboxSpec,
    hardcoded_parents: &[&str],
    dir: &std::path::Path,
) -> Option<String> {
    if spec.network == Network::None {
        return None;
    }
    let covered = |p: &str| dir.starts_with(p);
    if hardcoded_parents.iter().any(|p| covered(p)) || spec.mounts.iter().any(|m| covered(&m.dest))
    {
        return None;
    }
    Some(dir.to_string_lossy().into_owned())
}

/// Build the complete list of systemd path properties emitted for this spec.
/// Keeping selection and encoding together ensures launch admission checks
/// exactly the paths that systemd-run will receive.
fn systemd_mount_props(spec: &SandboxSpec) -> Result<Vec<String>, String> {
    let sealed = spec
        .drop_capabilities
        .iter()
        .any(|c| c.eq_ignore_ascii_case("ALL"));
    let carveouts = if spec.read_only_root && spec.seal_home.is_none() {
        default_writable_carveouts(if sealed {
            SandboxProfile::Sealed
        } else {
            SandboxProfile::Hardened
        })
    } else {
        Vec::new()
    };
    systemd_mount_props_with_carveouts(spec, &carveouts)
}

/// Validate the mount properties for a resolved systemd sandbox without
/// starting a unit. Launch preparation uses this before projection or provider
/// data effects, so an unrepresentable path cannot be discovered after sync.
pub fn validate_systemd_mount_plan(spec: &SandboxSpec) -> Result<(), String> {
    if spec.backend.profile().family != BackendFamily::Systemd {
        return Ok(());
    }
    systemd_mount_props(spec).map(|_| ())
}

fn systemd_unsafe_mount_path(spec: &SandboxSpec) -> Option<String> {
    spec.mounts.iter().find_map(|mount| {
        [mount.host.as_str(), mount.dest.as_str()]
            .into_iter()
            .find(|path| crate::sandbox_mounts::systemd_path_refusal(path).is_some())
            .map(str::to_owned)
    })
}

/// Destinations backed by bind properties in the validated systemd mount
/// plan. Ordinary read-only remaps have no property and cannot keep a hidden
/// path accessible.
fn systemd_bind_destinations(properties: &[String]) -> Vec<std::path::PathBuf> {
    properties
        .iter()
        .filter_map(|property| {
            let (kind, pair) = property.split_once('=')?;
            if !matches!(kind, "BindPaths" | "BindReadOnlyPaths") {
                return None;
            }
            let (_, dest) = pair.split_once(':')?;
            Some(std::path::PathBuf::from(dest))
        })
        .collect()
}

fn sealed_home_offending_path(spec: &SandboxSpec) -> Option<String> {
    let home = std::path::Path::new(spec.seal_home.as_deref()?);
    spec.mounts
        .iter()
        .find(|mount| {
            crate::sandbox_mounts::sealed_mount_covers_deny_for(mount, home, Some(&spec.worktree))
                || (spec.backend.profile().family == BackendFamily::Systemd
                    && std::path::Path::new(&mount.dest).starts_with(home)
                    && (crate::sandbox_mounts::systemd_path_refusal(&mount.host).is_some()
                        || crate::sandbox_mounts::systemd_path_refusal(&mount.dest).is_some()))
        })
        .map(|mount| mount.dest.clone())
}

fn systemd_mount_props_with_carveouts(
    spec: &SandboxSpec,
    carveouts: &[Mount],
) -> Result<Vec<String>, String> {
    let mut props = Vec::new();
    if spec.read_only_root {
        let under_home = |dest: &str| {
            spec.seal_home
                .as_deref()
                .is_some_and(|h| std::path::Path::new(dest).starts_with(h))
        };
        for m in &spec.mounts {
            if under_home(&m.dest) {
                let flag = if m.ro {
                    "BindReadOnlyPaths"
                } else {
                    "BindPaths"
                };
                props.push(crate::sandbox_mounts::systemd_bind_property(
                    flag, &m.host, &m.dest,
                )?);
            } else if !m.ro {
                props.push(crate::sandbox_mounts::systemd_path_property(
                    "ReadWritePaths",
                    &m.dest,
                )?);
            }
        }
        // $HOME is otherwise read-only; carve the same narrow writable state
        // dirs as bwrap. Sealed profiles omit these because HOME is a tmpfs.
        // A read-only carve member (an executable-config pin) must stay
        // read-only: emitted as `ReadOnlyPaths=`, never reopened writable.
        for cv in carveouts {
            let name = if cv.ro {
                "ReadOnlyPaths"
            } else {
                "ReadWritePaths"
            };
            props.push(crate::sandbox_mounts::systemd_path_property(
                name, &cv.dest,
            )?);
        }
    }
    // systemd does not consume read-only mounts generally. Emit
    // `ReadOnlyPaths=` for every read-only pin nested under a writable carve,
    // every git control pin and host-executed worktree pin, and, for a read-only common dir (e.g. a repo outside `$HOME`, which
    // `ProtectHome=` never covers), `ReadOnlyPaths=<common>` plus
    // `ReadWritePaths=` for exactly the policy's writable carve-outs below it
    // (the more specific path wins). THE-2147.
    let ro_dest = |dest: &str| spec.mounts.iter().any(|m| m.ro && m.dest == dest);
    for m in spec.mounts.iter().filter(|m| m.ro) {
        let is_common =
            ro_dest(&format!("{}/hooks", m.dest)) || ro_dest(&format!("{}/config", m.dest));
        let nested_in_rw = spec
            .mounts
            .iter()
            .any(|rw| !rw.ro && std::path::Path::new(&m.dest).starts_with(&rw.dest));
        if nested_in_rw
            || is_git_control_pin(&m.dest)
            || is_host_exec_pin(&spec.worktree, &m.dest)
            || is_common
        {
            push_unique(
                &mut props,
                crate::sandbox_mounts::systemd_path_property("ReadOnlyPaths", &m.dest)?,
            );
        }
        // A writable re-open below a read-only path (the policy's carve-outs
        // under a read-only common dir; the current admin dir under the
        // legacy `worktrees/` fence, THE-3653) must win over it.
        if is_common || nested_in_rw {
            let prefix = format!("{}/", m.dest);
            for rw in spec
                .mounts
                .iter()
                .filter(|r| !r.ro && r.dest.starts_with(&prefix))
            {
                push_unique(
                    &mut props,
                    crate::sandbox_mounts::systemd_path_property("ReadWritePaths", &rw.dest)?,
                );
            }
        }
    }
    Ok(props)
}

fn push_unique(props: &mut Vec<String>, prop: String) {
    if !props.contains(&prop) {
        props.push(prop);
    }
}

/// A mount destination whose last component is a git control path pinned
/// read-only by the git write policy.
fn is_git_control_pin(dest: &str) -> bool {
    matches!(
        std::path::Path::new(dest)
            .file_name()
            .and_then(|n| n.to_str()),
        Some(
            "hooks"
                | "config"
                | "info"
                | "config.worktree"
                | "commondir"
                | "gitdir"
                | ".git"
                | "alternates"
                | "http-alternates"
        )
    )
}

/// A mount destination that is one of the host-executed worktree files.
fn is_host_exec_pin(worktree: &std::path::Path, dest: &str) -> bool {
    crate::host_exec_paths::HOST_EXECUTED_WORKTREE_PATHS
        .iter()
        .any(|rel| worktree.join(rel.trim_end_matches('/')) == std::path::Path::new(dest))
}

fn bwrap_mount_covered(mount: &Mount, hardcoded_parents: &[&str]) -> bool {
    hardcoded_parents
        .iter()
        .any(|p| std::path::Path::new(&mount.dest).starts_with(p) && mount.dest != *p)
}

/// The backend-specific argv that runs `/bin/sh -lc <script>` in the sandbox.
#[cfg(test)]
fn backend_enter_argv(spec: &SandboxSpec, script: &str) -> Result<Vec<String>, EnterError> {
    backend_enter_argv_with_env(
        spec,
        script,
        SandboxArgvEnv {
            resolver_dir: None,
            runtime_dir: systemd_runtime_dir(std::env::var_os("XDG_RUNTIME_DIR")),
            control_dirs: Vec::new(),
            protected_dirs: Vec::new(),
        },
    )
}

/// A background entry (sealed gate, stage executor, queue agent) has no
/// terminal: `docker exec -it` refuses with "the input device is not a TTY",
/// and `docker compose exec` allocates a TTY unless told `-T`. Demote the
/// first `exec -it` to `-i` (plain OCI) or `-T` (Compose); every other
/// backend's argv is left untouched.
fn detach_background_tty(argv: &mut [String]) {
    let compose = argv.iter().any(|arg| arg == "compose");
    if let Some(index) = argv
        .windows(2)
        .position(|w| w[0] == "exec" && w[1] == "-it")
    {
        argv[index + 1] = if compose { "-T" } else { "-i" }.to_string();
    }
}

fn backend_enter_argv_guarded(spec: &SandboxSpec, script: &str) -> Result<EnterArgv, EnterError> {
    backend_enter_argv_guarded_with_env(
        spec,
        script,
        SandboxArgvEnv {
            resolver_dir: None,
            runtime_dir: systemd_runtime_dir(std::env::var_os("XDG_RUNTIME_DIR")),
            control_dirs: crate::sandbox_control_guard::control_dirs(),
            protected_dirs: crate::sandbox_control_guard::protected_dirs(),
        },
    )
}

fn systemd_runtime_dir(value: Option<std::ffi::OsString>) -> Option<std::path::PathBuf> {
    value
        .map(std::path::PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .or_else(|| Some(std::path::PathBuf::from("/run/user")))
}

/// Build backend argv with an optional injected resolver directory for tests.
/// Production callers leave it unset and use the host resolver probe.
#[cfg(test)]
fn backend_enter_argv_with_resolver_dir(
    spec: &SandboxSpec,
    script: &str,
    resolved_resolver_dir: Option<&std::path::Path>,
) -> Result<Vec<String>, EnterError> {
    backend_enter_argv_with_env(
        spec,
        script,
        SandboxArgvEnv {
            resolver_dir: resolved_resolver_dir.map(std::path::Path::to_path_buf),
            runtime_dir: None,
            control_dirs: Vec::new(),
            protected_dirs: Vec::new(),
        },
    )
}

#[derive(Default)]
struct SandboxArgvEnv {
    resolver_dir: Option<std::path::PathBuf>,
    runtime_dir: Option<std::path::PathBuf>,
    control_dirs: Vec<std::path::PathBuf>,
    protected_dirs: Vec<std::path::PathBuf>,
}

#[cfg(test)]
fn backend_enter_argv_with_env(
    spec: &SandboxSpec,
    script: &str,
    env: SandboxArgvEnv,
) -> Result<Vec<String>, EnterError> {
    backend_enter_argv_guarded_with_env(spec, script, env).map(EnterArgv::into_spawned)
}

fn backend_enter_argv_guarded_with_env(
    spec: &SandboxSpec,
    script: &str,
    env: SandboxArgvEnv,
) -> Result<EnterArgv, EnterError> {
    let wt = spec.worktree.to_string_lossy().into_owned();
    let mut env_file: Option<SecretEnvFile> = None;
    let mut omitted_secrets: Vec<String> = Vec::new();
    // Keyed on the backend *family* (one arm per way of driving a sandbox),
    // so a new OCI runtime is a profile row, not a new arm here.
    let argv = match spec.backend.profile().family {
        BackendFamily::Oci => {
            let mut v = oci_prefix(spec);
            v.extend(["exec".into(), "-it".into()]);
            if spec.file_access != FileAccess::None {
                v.extend(["--workdir".into(), wt]);
            }
            v.extend([
                spec.name.clone(),
                "/bin/sh".into(),
                "-lc".into(),
                script.to_string(),
            ]);
            if spec.backend == Backend::Wsl {
                // Aspirational: shell out into WSL's distro to run podman there.
                v.insert(0, "wsl.exe".into());
                v.insert(1, "--".into());
            }
            v
        }
        BackendFamily::WinAppContainer | BackendFamily::WinJobObject => {
            // These native Windows backends run the standard command, optionally
            // wrapperized by internal logic if requested, but from the process builder
            // perspective they just run the script through the user shell in cwd.
            // When spawn_with_env runs it, we could intercept and wrap in a job object.
            // For argv generation, we just emit the plain shell command since the real
            // isolation happens in the OS process creation syscalls.
            crate::shellinv::run_argv(&util::shell(), script)
        }
        BackendFamily::Bwrap => {
            let mut v = vec!["bwrap".to_string()];
            // Paths hardcoded into the bwrap argv — anything already covered here
            // must be skipped when processing spec.mounts to avoid duplicate /
            // conflicting bind mounts. bwrap cannot create sub-mount-points inside
            // a read-only bind (e.g. /etc/profiles/per-user/blake inside --ro-bind
            // /etc /etc) and returns "Unable to mount source on destination".
            let mut hardcoded_parents: Vec<&str> = Vec::new();
            if matches!(spec.file_access, FileAccess::All | FileAccess::Host) {
                v.extend(["--dev-bind".into(), "/".into(), "/".into()]);
                hardcoded_parents.push("/");
            } else {
                // Do not expose host / wholesale. Bind the runtime substrate read-only,
                // then add the explicit worktree/cache mounts below.
                for path in BWRAP_SUBSTRATE.iter().copied() {
                    if std::path::Path::new(path).exists() {
                        v.extend(["--ro-bind".into(), path.into(), path.into()]);
                        hardcoded_parents.push(path);
                    }
                }
                v.extend([
                    "--dev".into(),
                    "/dev".into(),
                    "--proc".into(),
                    "/proc".into(),
                    "--tmpfs".into(),
                    "/tmp".into(),
                ]);
            }
            // Sealed: a private tmpfs `$HOME` BEFORE any mount, so the allowlist,
            // worktree and caches (all path-preserving, mostly under `$HOME`)
            // land inside it and nothing else of the host `$HOME` exists.
            if let Some(home) = &spec.seal_home
                && !matches!(spec.file_access, FileAccess::All | FileAccess::Host)
            {
                v.extend(["--tmpfs".into(), home.clone()]);
            }
            // THE-730: `/etc` is bound but `/run` is not, so a resolv.conf that
            // symlinks into `/run/systemd/resolve` dangles and the sandbox has no
            // DNS. Bind the resolved target's directory read-only. Never for
            // `network = none` (no resolver reachable by design), nor for a
            // remote placement (the probe would read the wrong host).
            let resolver_dir = if spec.placement.is_local()
                && !matches!(spec.file_access, FileAccess::All | FileAccess::Host)
            {
                match env.resolver_dir.as_deref() {
                    Some(dir) => resolver_bind_filter(spec, &hardcoded_parents, dir),
                    None => bwrap_resolver_bind(spec, &hardcoded_parents),
                }
            } else {
                None
            };
            if let Some(dir) = &resolver_dir {
                v.extend(["--ro-bind".into(), dir.clone(), dir.clone()]);
                // Nested user mounts cannot be created beneath this read-only
                // bind, so let the normal covered-mount skip handle them.
                hardcoded_parents.push(dir);
            }
            let mut emitted_mounts = Vec::new();
            let mut writable_dests = Vec::new();
            let mut unset_control_socket = false;
            for m in &spec.mounts {
                // Skip mounts already covered by a hardcoded parent — bwrap
                // cannot create a mount-point inside a read-only bind.
                let covered = bwrap_mount_covered(m, &hardcoded_parents);
                if covered {
                    if resolver_dir
                        .as_deref()
                        .is_some_and(|dir| std::path::Path::new(&m.dest).starts_with(dir))
                    {
                        warn_dropped_mount_once(
                            &m.host,
                            &m.dest,
                            "bwrap resolver bind covers the mount destination",
                        );
                    }
                    continue;
                }
                // Also skip exact duplicates of already-hardcoded paths.
                let duplicate = hardcoded_parents.iter().any(|p| m.dest == *p);
                if duplicate {
                    continue;
                }
                let flag = if m.ro { "--ro-bind" } else { "--bind" };
                v.extend([flag.into(), m.host.clone(), m.dest.clone()]);
                emitted_mounts.push((m.host.as_str(), m.dest.as_str()));
                if !m.ro {
                    writable_dests.push(m.dest.as_str());
                }
            }
            if spec.placement.is_local()
                && !matches!(spec.file_access, FileAccess::All | FileAccess::Host)
            {
                let visible_roots: Vec<&std::path::Path> =
                    hardcoded_parents.iter().map(std::path::Path::new).collect();
                let mut visible_roots = visible_roots;
                visible_roots.extend(
                    emitted_mounts
                        .iter()
                        .map(|(_, dest)| std::path::Path::new(dest)),
                );
                let mut bind_dests: Vec<&std::path::Path> =
                    hardcoded_parents.iter().map(std::path::Path::new).collect();
                bind_dests.extend(
                    emitted_mounts
                        .iter()
                        .map(|(_, dest)| std::path::Path::new(dest)),
                );
                bind_dests.push(&spec.worktree);
                let mut host_mounts: Vec<(std::path::PathBuf, std::path::PathBuf)> =
                    hardcoded_parents
                        .iter()
                        .map(|path| {
                            (
                                std::path::PathBuf::from(path),
                                std::path::PathBuf::from(path),
                            )
                        })
                        .collect();
                host_mounts.extend(emitted_mounts.iter().map(|(host, dest)| {
                    (
                        std::path::PathBuf::from(host),
                        std::path::PathBuf::from(dest),
                    )
                }));
                let mount_refs: Vec<(&std::path::Path, &std::path::Path)> = host_mounts
                    .iter()
                    .map(|(host, dest)| (host.as_path(), dest.as_path()))
                    .collect();
                let (mapped_control_dirs, unresolved_exposure) =
                    crate::sandbox_control_guard::in_sandbox_paths(&env.control_dirs, &mount_refs);
                if let Some(exposure) = unresolved_exposure {
                    return Err(refusal(
                        spec,
                        RefusalClass::ControlSocketReachable,
                        Some(exposure.control_dir.display().to_string()),
                        format!(
                            "daemon control directory {} may be visible through sandbox bind {}; its host path could not be canonicalized, so move the socket directory or change the bind layout",
                            exposure.control_dir.display(),
                            exposure.visible_through.display()
                        ),
                    ));
                }
                if let Some(exposure) = crate::sandbox_control_guard::mount_inside_control_dir(
                    &env.control_dirs,
                    &mount_refs,
                ) {
                    return Err(refusal(
                        spec,
                        RefusalClass::ControlSocketReachable,
                        Some(exposure.control_dir.display().to_string()),
                        format!(
                            "daemon control directory {} is visible through sandbox bind {} whose source lies inside it; bwrap cannot mask it without hiding the bind, so move the socket directory or change the bind layout",
                            exposure.control_dir.display(),
                            exposure.visible_through.display()
                        ),
                    ));
                }
                match crate::sandbox_control_guard::plan(
                    &mapped_control_dirs,
                    &visible_roots,
                    &bind_dests,
                    &|path| {
                        mount_refs.iter().any(|(host, dest)| {
                            path.strip_prefix(dest).is_ok_and(|relative| {
                                std::fs::metadata(host.join(relative))
                                    .is_ok_and(|metadata| metadata.is_dir())
                            })
                        })
                    },
                ) {
                    crate::sandbox_control_guard::MaskPlan::Clear => {}
                    crate::sandbox_control_guard::MaskPlan::Mask(dirs) => {
                        for dir in dirs {
                            v.extend(["--tmpfs".into(), dir.display().to_string()]);
                        }
                    }
                    crate::sandbox_control_guard::MaskPlan::Refuse(exposure) => {
                        return Err(refusal(
                            spec,
                            RefusalClass::ControlSocketReachable,
                            Some(exposure.control_dir.display().to_string()),
                            format!(
                                "daemon control directory {} is visible through sandbox bind {}; bwrap could not mask it without hiding a bind, so move the socket directory or change the bind layout",
                                exposure.control_dir.display(),
                                exposure.visible_through.display()
                            ),
                        ));
                    }
                }

                let (mapped_protected, unresolved_protected) =
                    crate::sandbox_control_guard::in_sandbox_paths(
                        &env.protected_dirs,
                        &mount_refs,
                    );
                if let Some(exposure) = unresolved_protected {
                    return Err(refusal(
                        spec,
                        RefusalClass::ControlSocketReachable,
                        Some(exposure.control_dir.display().to_string()),
                        format!(
                            "thegn state directory {} (the control locator) may be visible through sandbox bind {}; its host path could not be canonicalized",
                            exposure.control_dir.display(),
                            exposure.visible_through.display()
                        ),
                    ));
                }
                if let Some(exposure) = crate::sandbox_control_guard::mount_inside_control_dir(
                    &env.protected_dirs,
                    &mount_refs,
                ) {
                    return Err(refusal(
                        spec,
                        RefusalClass::ControlSocketReachable,
                        Some(exposure.control_dir.display().to_string()),
                        format!(
                            "thegn state directory {} (the control locator) would be writable through sandbox bind {}",
                            exposure.control_dir.display(),
                            exposure.visible_through.display()
                        ),
                    ));
                }
                let mut writable_roots: Vec<&std::path::Path> =
                    writable_dests.iter().map(std::path::Path::new).collect();
                writable_roots.push(&spec.worktree);
                match crate::sandbox_control_guard::plan_protected(
                    &mapped_protected,
                    &visible_roots,
                    &writable_roots,
                    &bind_dests,
                    &|path| {
                        mount_refs.iter().any(|(host, dest)| {
                            path.strip_prefix(dest).is_ok_and(|relative| {
                                std::fs::metadata(host.join(relative))
                                    .is_ok_and(|metadata| metadata.is_dir())
                            })
                        })
                    },
                ) {
                    crate::sandbox_control_guard::MaskPlan::Clear => {}
                    crate::sandbox_control_guard::MaskPlan::Mask(dirs) => {
                        for dir in dirs {
                            v.extend(["--tmpfs".into(), dir.display().to_string()]);
                        }
                    }
                    crate::sandbox_control_guard::MaskPlan::Refuse(exposure) => {
                        return Err(refusal(
                            spec,
                            RefusalClass::ControlSocketReachable,
                            Some(exposure.control_dir.display().to_string()),
                            format!(
                                "thegn state directory {} (the control locator) could not be masked without hiding bind {}",
                                exposure.control_dir.display(),
                                exposure.visible_through.display()
                            ),
                        ));
                    }
                }

                // THE-2009: a bind exposing $XDG_RUNTIME_DIR also exposes the
                // user bus, podman/docker and the systemd user manager, each a
                // way to run code outside bwrap. Mask them after every bind.
                // Real paths, like the control guard: a symlinked or `..` mount
                // source (`/var/run` -> `/run`) exposes the runtime dir too.
                let mut explicit_dests: Vec<&std::path::Path> = spec
                    .mounts
                    .iter()
                    .map(|mount| std::path::Path::new(&mount.dest))
                    .collect();
                explicit_dests.push(&spec.worktree);
                for mask in crate::sandbox_runtime_escape::host_runtime_escape_masks(
                    env.runtime_dir.as_deref(),
                    &mount_refs,
                    &explicit_dests,
                ) {
                    match mask {
                        crate::sandbox_runtime_escape::EscapeMask::Tmpfs(dest) => {
                            v.extend(["--tmpfs".into(), dest.display().to_string()]);
                        }
                        crate::sandbox_runtime_escape::EscapeMask::NullBind(dest) => {
                            v.extend([
                                "--ro-bind".into(),
                                "/dev/null".into(),
                                dest.display().to_string(),
                            ]);
                        }
                    }
                }

                // THE-2695: `standard` hides credentials and sibling
                // repositories that the read-only `$HOME` bind exposes. A path
                // holding an explicit mount is kept (see `sandbox_hidden`).
                for mask in crate::sandbox_hidden::host_hidden_masks(
                    &spec.hidden_paths,
                    &mount_refs,
                    &explicit_dests,
                ) {
                    match mask {
                        crate::sandbox_runtime_escape::EscapeMask::Tmpfs(dest) => {
                            v.extend(["--tmpfs".into(), dest.display().to_string()]);
                        }
                        crate::sandbox_runtime_escape::EscapeMask::NullBind(dest) => {
                            v.extend([
                                "--ro-bind".into(),
                                "/dev/null".into(),
                                dest.display().to_string(),
                            ]);
                        }
                    }
                }

                // THE-2011: the daemon exports its control socket into every
                // session, but the control dir is masked above, so the variable
                // would dangle. Unset it (in-sandbox control is unsupported).
                // The daemon injects THEGN_CONTROL_SOCKET at spawn, after this argv is
                // built, and its socket always lives in a control dir. Unset it unless an
                // explicit spec.env value points outside every control dir.
                unset_control_socket = !env.control_dirs.is_empty()
                    && spec
                        .env
                        .iter()
                        .filter(|(key, _)| key == "THEGN_CONTROL_SOCKET")
                        .all(|(_, value)| {
                            env.control_dirs.iter().any(|control_dir| {
                                std::path::Path::new(value).starts_with(control_dir)
                            })
                        });
            }
            if spec.file_access != FileAccess::None {
                v.extend(["--chdir".into(), wt]);
            }
            v.push("--unshare-pid".into());
            // `--die-with-parent` kills the sandbox (bwrap is PID 1 of the
            // unshared namespace) the instant its parent goes away — right for
            // an in-process pane owned by the compositor, but fatal for a
            // daemon-owned shell that is *supposed* to survive UI detach: the
            // guard is keyed to the transient thread that forked bwrap, so it
            // reaps a backgrounded session. The pane daemon reaps its own
            // sessions explicitly (kill-on-close + lease expiry + boot sweep),
            // so drop the flag for daemon-persistent panes.
            if !spec.daemon_persistent {
                v.push("--die-with-parent".into());
            }
            if spec.network == Network::None {
                v.push("--unshare-net".into());
            }
            // Hardening (bwrap): the root is already assembled read-only from
            // the --ro-bind substrate above, and unprivileged bwrap sets
            // no_new_privs implicitly — so honor only explicit capability drops
            // here. bwrap has no process cap; `pids_limit` is enforced on the
            // OCI/systemd backends instead.
            for cap in &spec.drop_capabilities {
                v.extend(["--cap-drop".into(), cap.clone()]);
            }
            for cap in &spec.add_capabilities {
                v.extend(["--cap-add".into(), cap.clone()]);
            }
            for (k, val) in &spec.env {
                // Keep host-sourced passthrough values (tokens, API keys) off
                // the argv — `--setenv K V` is world-readable in /proc/*/cmdline.
                // Local bwrap inherits the launcher's process env (the pane
                // spawn path injects spec.env there), so pairs matching the host
                // env can simply be omitted. A remote-wrapped bwrap has no
                // launch environment on the other side and this argv is its only
                // carrier, so those values are omitted with a keys-only warning
                // rather than exposed. Synthetic pairs (THEGN_SANDBOX,
                // NIX_REMOTE) don't match and still ride --setenv.
                if crate::secret_env::var(k).as_deref() == Some(val.as_str()) {
                    if !spec.placement.is_local() {
                        omitted_secrets.push(k.clone());
                    }
                    continue;
                }
                v.extend(["--setenv".into(), k.clone(), val.clone()]);
            }
            if !spec.placement.is_local() && !omitted_secrets.is_empty() {
                omitted_secrets.sort();
                omitted_secrets.dedup();
                tracing::warn!(
                    target: "thegn::sandbox",
                    name = %spec.name,
                    placement = %spec.placement.kind(),
                    keys = %omitted_secrets.join(","),
                    "remote bwrap placement cannot carry host-sourced secrets; omitting them from the pane"
                );
            }
            // The session bus is host command authority. Unset it after every
            // explicit --setenv so a passthrough cannot restore the address;
            // the outer CPU-cap systemd scope runs outside this sandbox.
            if spec.read_only_root {
                v.extend(["--unsetenv".into(), "DBUS_SESSION_BUS_ADDRESS".into()]);
            }
            // THE-2011: same ordering rule for a control socket hidden above.
            if unset_control_socket {
                v.extend(["--unsetenv".into(), "THEGN_CONTROL_SOCKET".into()]);
            }
            v.extend([
                "--".into(),
                "/bin/sh".into(),
                "-lc".into(),
                script.to_string(),
            ]);
            v
        }
        BackendFamily::Systemd => {
            let mut v = vec![
                "systemd-run".to_string(),
                "--user".into(),
                "--pty".into(),
                "--quiet".into(),
                "--collect".into(),
                format!("--working-directory={}", spec.worktree.display()),
                "-p".into(),
                "PrivateTmp=yes".into(),
            ];
            if spec.network == Network::None {
                v.extend(["-p".into(), "PrivateNetwork=yes".into()]);
            }
            // Aggregate slice + per-pane CPU/memory ceiling (inline systemd props).
            v.extend(crate::sandbox_cpucap::systemd_cap_args(&spec.limits));
            // Hardening (systemd unit properties). ProtectSystem=yes keeps /usr
            // & /boot read-only; ProtectHome=read-only closes the $HOME gap so a
            // sandboxed process can't `cd` out of the worktree and modify/delete
            // host files (the reported bwrap escape, same class here). The
            // read-write paths — worktree, git dir, build caches, and the narrow
            // $HOME carve-outs — are carved back from the non-ro `spec.mounts`;
            // PrivateTmp=yes already gives a writable /tmp.
            let mount_props = systemd_mount_props(spec).map_err(|message| {
                refusal(
                    spec,
                    RefusalClass::SystemdMountPath,
                    systemd_unsafe_mount_path(spec),
                    message,
                )
            })?;
            if spec.read_only_root {
                v.extend(["-p".into(), "ProtectSystem=yes".into()]);
                let sealed_home = spec.seal_home.is_some();
                // Sealed: `ProtectHome=tmpfs` leaves an empty `$HOME`; the
                // allowlist, worktree and caches are bound back in below.
                let protect_home = if sealed_home { "tmpfs" } else { "read-only" };
                v.extend(["-p".into(), format!("ProtectHome={protect_home}")]);
                // The session bus grants authority to run commands on the host.
                // These properties apply to the pane unit; the outer CPU-cap
                // systemd-run scope still uses the launcher's bus.
                v.extend([
                    "-p".into(),
                    "UnsetEnvironment=DBUS_SESSION_BUS_ADDRESS".into(),
                ]);
                if let Some(runtime_dir) = env.runtime_dir.as_deref()
                    && runtime_dir != std::path::Path::new("/run/user")
                {
                    v.extend([
                        "-p".into(),
                        format!("InaccessiblePaths=-{}", runtime_dir.join("bus").display()),
                        "-p".into(),
                        format!(
                            "InaccessiblePaths=-{}",
                            runtime_dir.join("systemd/private").display()
                        ),
                    ]);
                    // THE-2009: the container sockets run code on the host too.
                    for entry in ["podman", "docker", "docker.sock"] {
                        v.extend([
                            "-p".into(),
                            format!("InaccessiblePaths=-{}", runtime_dir.join(entry).display()),
                        ]);
                    }
                }
                // THE-2011: a control socket made inaccessible would dangle.
                let mut control_hidden = false;
                if let Some(runtime_dir) = env.runtime_dir.as_deref() {
                    let control_dir = if runtime_dir == std::path::Path::new("/run/user") {
                        runtime_dir.to_path_buf()
                    } else {
                        runtime_dir.join("thegn")
                    };
                    if !control_dir.starts_with(std::path::Path::new("/tmp")) {
                        v.extend([
                            "-p".into(),
                            format!("InaccessiblePaths=-{}", control_dir.display()),
                        ]);
                        control_hidden = true;
                    }
                }
                for control_dir in &env.control_dirs {
                    if control_dir.starts_with(std::path::Path::new("/tmp")) {
                        continue;
                    }
                    let hides_worktree = control_dir.starts_with(&spec.worktree)
                        || spec.worktree.starts_with(control_dir);
                    let hides_mount = spec.mounts.iter().any(|mount| {
                        let dest = std::path::Path::new(&mount.dest);
                        control_dir.starts_with(dest) || dest.starts_with(control_dir)
                    });
                    if hides_worktree || hides_mount {
                        return Err(refusal(
                            spec,
                            RefusalClass::ControlSocketReachable,
                            Some(control_dir.display().to_string()),
                            format!(
                                "daemon control directory {} would hide the worktree or a carved-back sandbox mount",
                                control_dir.display()
                            ),
                        ));
                    }
                    v.extend([
                        "-p".into(),
                        format!("InaccessiblePaths=-{}", control_dir.display()),
                    ]);
                    control_hidden = true;
                }
                if control_hidden {
                    v.extend(["-p".into(), "UnsetEnvironment=THEGN_CONTROL_SOCKET".into()]);
                }
                for protected_dir in &env.protected_dirs {
                    let hides_worktree = protected_dir.starts_with(&spec.worktree)
                        || spec.worktree.starts_with(protected_dir);
                    let hides_mount = spec.mounts.iter().any(|mount| {
                        let dest = std::path::Path::new(&mount.dest);
                        protected_dir.starts_with(dest) || dest.starts_with(protected_dir)
                    });
                    if hides_worktree || hides_mount {
                        return Err(refusal(
                            spec,
                            RefusalClass::ControlSocketReachable,
                            Some(protected_dir.display().to_string()),
                            format!(
                                "thegn state directory {} (the control locator) would hide the worktree or a carved-back sandbox mount",
                                protected_dir.display()
                            ),
                        ));
                    }
                    v.extend([
                        "-p".into(),
                        format!("InaccessiblePaths=-{}", protected_dir.display()),
                    ]);
                }
                // THE-2695: `standard` hides credentials and sibling
                // repositories; only a path backed by a bind in this unit
                // plan can keep a hidden path accessible.
                let mount_dests = systemd_bind_destinations(&mount_props);
                let mount_dests: Vec<&std::path::Path> = mount_dests
                    .iter()
                    .map(std::path::PathBuf::as_path)
                    .collect();
                for property in crate::sandbox_hidden::systemd_hidden_props(
                    &spec.hidden_paths,
                    &spec.worktree,
                    &mount_dests,
                ) {
                    v.extend(["-p".into(), property]);
                }
            }
            for property in mount_props {
                v.extend(["-p".into(), property]);
            }
            if spec.no_new_privileges {
                v.extend(["-p".into(), "NoNewPrivileges=yes".into()]);
            }
            if spec
                .drop_capabilities
                .iter()
                .any(|c| c.eq_ignore_ascii_case("ALL"))
            {
                v.extend(["-p".into(), "CapabilityBoundingSet=".into()]);
            }
            if let Some(p) = spec.pids_limit {
                v.extend(["-p".into(), format!("TasksMax={p}")]);
            }
            // Host-sourced secrets go to a 0600 `EnvironmentFile=` property so
            // they stay off systemd-run's argv, which persists for the pane's
            // whole lifetime in `/proc/*/cmdline`; synthetic/non-secret pairs
            // stay inline as `--setenv K=V`. A remote systemd-run executes on the
            // other side, where this host's env-file does not exist, so those
            // values are omitted with a keys-only warning instead of being
            // inlined into the remote command string.
            let (inline_env, secret_env) = partition_secret_env(spec);
            if spec.placement.is_local() {
                let (secret_env, unsafe_keys) =
                    split_env_file_unsafe_secrets(&spec.name, secret_env);
                if !unsafe_keys.is_empty() {
                    omitted_secrets.extend(unsafe_keys);
                    omitted_secrets.sort();
                    omitted_secrets.dedup();
                }
                let state_home = util::xdg_state_home();
                if let Some(envfile) = write_secret_env_file_as(
                    &state_home,
                    std::path::Path::new(SECRET_ENV_DIR_REL),
                    &spec.name,
                    &secret_env,
                    true,
                    EnvFileSyntax::Systemd,
                ) {
                    let dir = state_home.join(SECRET_ENV_DIR_REL);
                    let guard = SecretEnvFile::adopt(dir, envfile);
                    let envfile_prop = systemd_unit_path(guard.path()).ok_or_else(|| {
                        refusal(
                            spec,
                            RefusalClass::SystemdMountPath,
                            Some(guard.path().display().to_string()),
                            "the systemd secret env file path cannot be expressed in an EnvironmentFile property (it contains $, %, ;, a control character, or is not UTF-8); refusing to launch rather than leave the secret file behind".into(),
                        )
                    })?;
                    match util::which_path("rm")
                        .and_then(|rm| systemd_env_cleanup_prop(&rm, guard.path()))
                    {
                        Some(property) => v.extend([
                            "-p".into(),
                            format!("EnvironmentFile={envfile_prop}"),
                            "-p".into(),
                            property,
                        ]),
                        None => {
                            return Err(refusal(
                                spec,
                                RefusalClass::SystemdMountPath,
                                Some(guard.path().display().to_string()),
                                "the systemd secret env file path cannot be expressed in an ExecStopPost cleanup (it contains $, % , ; or a control character, or rm was not found as a plain absolute path); refusing to launch rather than leave the secret file behind".into(),
                            ));
                        }
                    }
                    env_file = Some(guard);
                } else if !secret_env.is_empty() {
                    // Never put host-sourced secrets back on argv if the protected
                    // file cannot be created. A failed tool is safer than a
                    // credential leak.
                    omitted_secrets.extend(secret_env.iter().map(|(key, _)| key.to_string()));
                    omitted_secrets.sort();
                    omitted_secrets.dedup();
                    tracing::error!(
                        target: "thegn::sandbox",
                        name = %spec.name,
                        keys = %omitted_secrets.join(","),
                        "unable to create protected systemd environment file; omitting host-sourced secrets"
                    );
                }
            } else if !secret_env.is_empty() {
                omitted_secrets.extend(secret_env.iter().map(|(key, _)| key.to_string()));
                omitted_secrets.sort();
                omitted_secrets.dedup();
                tracing::warn!(
                    target: "thegn::sandbox",
                    name = %spec.name,
                    placement = %spec.placement.kind(),
                    keys = %omitted_secrets.join(","),
                    "remote systemd placement cannot carry host-sourced secrets; omitting them from the pane"
                );
            }
            for (k, val) in &inline_env {
                v.extend(["--setenv".into(), format!("{k}={val}")]);
            }
            v.extend(["/bin/sh".into(), "-lc".into(), script.to_string()]);
            v
        }
        BackendFamily::Host => {
            // Bare shell (reached only for a remote worktree — local `none` runs
            // on the host via the caller). `spec.worktree` is only rewritten to a
            // real remote path for OCI backends (`retarget_if_remote_oci`); for a
            // bare remote shell it's still the LOCAL path, which doesn't exist on
            // the remote. Only `cd` when the target is known to be a real path on
            // the exec host: a local placement (host `none`), or a remote whose
            // worktree was retargeted (mounts point at it). Otherwise start in the
            // remote `$HOME` rather than ship a `cd <local-path>` that fails with
            // "cd: can't cd to …".
            let cd_ok = spec.placement.is_local() || spec.mounts.iter().any(|m| m.dest == wt);
            let body = if cd_ok {
                format!("cd {} && {script}", util::sh_quote(&wt))
            } else {
                script.to_string()
            };
            vec!["/bin/sh".into(), "-lc".into(), body]
        }
    };
    omitted_secrets.sort();
    omitted_secrets.dedup();
    Ok(EnterArgv {
        argv,
        env_file,
        omitted_secrets,
        sandbox_name: spec.name.clone(),
    })
}

/// Borrowed `(key, value)` env pairs from a spec's `env` map.
type EnvPairs<'a> = Vec<(&'a String, &'a String)>;

/// Split `spec.env` into inline and secret pairs. A pair whose value matches
/// the launcher's own process env, or a secret handed over outside it
/// (`crate::secret_env`), is a host-sourced passthrough secret
/// (GH_TOKEN, API keys — see `resolve`'s env_passthrough) and MUST NOT ride the
/// world-readable argv (`-e K=V` / `--setenv K=V` are visible in
/// `/proc/*/cmdline`). Local placements deliver it through a 0600 env-file;
/// stdin-capable OCI placements deliver it on the control process stdin; a
/// placement that can carry neither omits it rather than inlining it. Synthetic
/// pairs (THEGN_SANDBOX, NIX_REMOTE — values absent from the host env) are not
/// secrets and stay inline.
fn partition_secret_env(spec: &SandboxSpec) -> (EnvPairs<'_>, EnvPairs<'_>) {
    let mut inline: EnvPairs = Vec::new();
    let mut secret: EnvPairs = Vec::new();
    for (k, val) in &spec.env {
        if crate::secret_env::var(k).as_deref() == Some(val) {
            secret.push((k, val));
        } else {
            inline.push((k, val));
        }
    }
    (inline, secret)
}

/// A sorted, deduplicated, comma-joined key list for a keys-only diagnostic.
fn secret_keys(secret: &[(&String, &String)]) -> String {
    let mut keys: Vec<&str> = secret.iter().map(|(key, _)| key.as_str()).collect();
    keys.sort_unstable();
    keys.dedup();
    keys.join(",")
}

fn stdin_oci_secret_env(spec: &SandboxSpec) -> EnvPairs<'_> {
    if !oci_create_uses_stdin(spec) {
        return Vec::new();
    }
    spec.env
        .iter()
        .filter(|(key, value)| crate::secret_env::var(key).as_deref() == Some(value.as_str()))
        .map(|(key, value)| (key, value))
        .collect()
}

fn oci_create_uses_stdin(spec: &SandboxSpec) -> bool {
    spec.placement.control_forwards_stdin() || (cfg!(unix) && spec.placement.is_local())
}

/// Bound the env-file an OCI runtime reads from inherited stdin. The input is
/// confidential, but it still needs a strict size and record boundary before it
/// is written to a pipe or parsed by the runtime.
const MAX_OCI_SECRET_ENV_BYTES: usize = 64 * 1024;
const MAX_OCI_SECRET_ENV_VARS: usize = 128;

fn oci_secret_env_payload(secret_env: &[(&String, &String)]) -> anyhow::Result<Option<Vec<u8>>> {
    if secret_env.is_empty() {
        return Ok(None);
    }
    if secret_env.len() > MAX_OCI_SECRET_ENV_VARS {
        anyhow::bail!("OCI secret environment exceeds the variable limit");
    }

    let mut payload = Vec::new();
    for (key, value) in secret_env {
        let mut chars = key.bytes();
        let valid_key = chars
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == b'_')
            && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == b'_');
        if !valid_key || value.contains('\n') || value.contains('\r') {
            anyhow::bail!("OCI secret environment contains an invalid record");
        }

        let record_len = key.len().saturating_add(value.len()).saturating_add(2);
        if payload.len().saturating_add(record_len) > MAX_OCI_SECRET_ENV_BYTES {
            anyhow::bail!("OCI secret environment exceeds the byte limit");
        }
        payload.extend_from_slice(key.as_bytes());
        payload.push(b'=');
        payload.extend_from_slice(value.as_bytes());
        payload.push(b'\n');
    }
    Ok(Some(payload))
}

/// Add the final run command and wrap it for its placement. The returned stdin
/// is present only for local or stdin-capable remote OCI host-sourced secrets,
/// and is consumed by the same process that carries the command.
fn oci_create_argv_and_stdin(
    spec: &SandboxSpec,
    opts: Vec<String>,
    secret_env: &[(&String, &String)],
) -> anyhow::Result<(Vec<String>, Option<Vec<u8>>)> {
    let mut argv = oci_prefix(spec);
    argv.extend([
        "run".into(),
        "-d".into(),
        "--name".into(),
        spec.name.clone(),
    ]);
    argv.extend(opts);
    argv.extend(entrypoint_override());
    argv.push(effective_image(spec));
    argv.push("infinity".into());
    let input = oci_secret_env_payload(secret_env)?;
    Ok((spec.placement.control_argv(&argv), input))
}

/// Write host-sourced secret env pairs to a 0600 per-sandbox env-file and return
/// its path. On failure, callers omit secrets instead of leaking them to argv.
fn write_secret_env_file(
    name: &str,
    secret: &[(&String, &String)],
    generation: bool,
) -> Option<PathBuf> {
    if secret.is_empty() {
        return None;
    }
    let anchor = util::xdg_state_home();
    write_secret_env_file_in(
        &anchor,
        std::path::Path::new(SECRET_ENV_DIR_REL),
        name,
        secret,
        generation,
    )
}

fn write_secret_env_file_in(
    anchor: &std::path::Path,
    rel: &std::path::Path,
    name: &str,
    secret: &[(&String, &String)],
    generation: bool,
) -> Option<PathBuf> {
    write_secret_env_file_as(anchor, rel, name, secret, generation, EnvFileSyntax::Oci)
}

/// The record syntax of a secret env-file, which differs per consumer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnvFileSyntax {
    /// `docker`/`podman --env-file`: `K=V` with the value taken verbatim.
    Oci,
    /// systemd `EnvironmentFile=`: an unquoted value is whitespace-trimmed, has
    /// its surrounding quotes stripped and its backslash escapes processed, so
    /// the value is written double-quoted with `\`, `"`, `$` and backtick
    /// escaped (the set systemd's double-quote state unescapes).
    Systemd,
}

/// Whether a secret name can be written as an env-file record key without
/// splitting or forging a record in either syntax.
fn env_file_key_safe(key: &str) -> bool {
    !key.is_empty()
        && !key.starts_with(['#', ';'])
        && !key
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '=')
}

/// One env-file record, or `None` when the name or value cannot be carried:
/// neither syntax can express a control character, a whitespace or `=` in a
/// key, or a `\n` / `\r` in a value (the remainder would become a new record).
fn env_file_record(syntax: EnvFileSyntax, key: &str, value: &str) -> Option<String> {
    if !env_file_key_safe(key) || value.contains(['\n', '\r']) {
        return None;
    }
    Some(match syntax {
        EnvFileSyntax::Oci => format!("{key}={value}\n"),
        EnvFileSyntax::Systemd => {
            let mut quoted = String::with_capacity(value.len() + 2);
            for ch in value.chars() {
                if matches!(ch, '\\' | '"' | '$' | '`') {
                    quoted.push('\\');
                }
                quoted.push(ch);
            }
            format!("{key}=\"{quoted}\"\n")
        }
    })
}

/// Split off host-sourced secrets whose names or values no env-file can carry
/// (a line break or record-breaking name would split or forge a record),
/// warning with keys only. The returned keys are omitted from the pane rather
/// than delivered mangled.
fn split_env_file_unsafe_secrets<'a>(
    name: &str,
    secret: EnvPairs<'a>,
) -> (EnvPairs<'a>, Vec<String>) {
    let (unsafe_pairs, safe): (EnvPairs<'a>, EnvPairs<'a>) = secret
        .into_iter()
        .partition(|(key, value)| !env_file_key_safe(key) || value.contains(['\n', '\r']));
    let keys: Vec<String> = unsafe_pairs.iter().map(|(k, _)| k.to_string()).collect();
    if !keys.is_empty() {
        tracing::warn!(
            target: "thegn::sandbox",
            name = %name,
            keys = %secret_keys(&unsafe_pairs),
            "host-sourced secret names or values that cannot be carried in an env-file are omitted"
        );
    }
    (safe, keys)
}

fn write_secret_env_file_as(
    anchor: &std::path::Path,
    rel: &std::path::Path,
    name: &str,
    secret: &[(&String, &String)],
    generation: bool,
    syntax: EnvFileSyntax,
) -> Option<PathBuf> {
    if secret.is_empty() {
        return None;
    }
    std::fs::create_dir_all(anchor).ok()?;
    tighten_owned_state_dir(&anchor.join("thegn"));
    let dir = crate::fsperm::ensure_private_dir_beneath(anchor, rel).ok()?;
    let file_name = if generation {
        static NEXT_ENV_FILE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = NEXT_ENV_FILE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        format!("{name}-{}-{id}.env", std::process::id())
    } else {
        format!("{name}.env")
    };
    // Callers drop line-broken values first (with a keys-only warning); skipping
    // them here too keeps one from ever splitting into a forged extra record.
    let body: String = secret
        .iter()
        .filter_map(|(k, v)| env_file_record(syntax, k, v))
        .collect();
    match dir.write_owner_only_atomic(&file_name, body.as_bytes()) {
        Ok(path) => Some(path),
        Err(error) => {
            tracing::debug!(target: "thegn::sandbox", %error, file = %file_name, "secret env-file write failed");
            None
        }
    }
}

/// State directories created under a user-private-group umask can be 0775.
/// Tighten thegn's own directory before the secure walk, while leaving the
/// trusted state anchor and any foreign or symlinked directory untouched.
fn tighten_owned_state_dir(_path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        if let Ok(metadata) = std::fs::symlink_metadata(_path)
            && metadata.file_type().is_dir()
            && metadata.uid() == nix::unistd::geteuid().as_raw()
            && metadata.mode() & 0o022 != 0
        {
            use nix::fcntl::{OFlag, open};
            use nix::sys::stat::{Mode, SFlag, fchmod, fstat};

            let tightened = (|| {
                let directory = open(
                    _path,
                    OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                    Mode::empty(),
                )
                .map_err(std::io::Error::other)?;
                let metadata = fstat(&directory).map_err(std::io::Error::other)?;
                if !SFlag::from_bits_truncate(metadata.st_mode).contains(SFlag::S_IFDIR)
                    || metadata.st_uid != nix::unistd::geteuid().as_raw()
                    || metadata.st_mode & 0o022 == 0
                {
                    return Ok(());
                }
                fchmod(
                    &directory,
                    Mode::from_bits_truncate(metadata.st_mode & !0o022),
                )
                .map_err(std::io::Error::other)
            })();
            if let Err(error) = tightened {
                tracing::debug!(path = %_path.display(), %error, "could not tighten sandbox state directory permissions");
            }
        }
    }
}

/// A path encoded for a systemd unit property value (`EnvironmentFile=`,
/// `ExecStopPost=`): unquoted when it is plain, otherwise double-quoted with
/// `\` and `"` escaped. `None` for a relative or non-UTF-8 path, a control
/// character, or systemd expansion/separator syntax (`$`, `%`, `;`).
fn systemd_unit_path(path: &std::path::Path) -> Option<String> {
    if !path.is_absolute() {
        return None;
    }
    let path = path.to_str()?;
    if path
        .chars()
        .any(|ch| ch.is_control() || matches!(ch, '$' | '%' | ';'))
    {
        return None;
    }
    let path_is_plain = path
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '.' | '_' | '+' | '-'));
    Some(if path_is_plain {
        path.to_string()
    } else {
        let escaped = path.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    })
}

fn systemd_env_cleanup_prop(rm: &str, path: &std::path::Path) -> Option<String> {
    if !std::path::Path::new(rm).is_absolute() {
        return None;
    }
    let rm_is_plain = rm
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '.' | '_' | '+' | '-'));
    if !rm_is_plain {
        return None;
    }
    let path = systemd_unit_path(path)?;
    Some(format!("ExecStopPost=-+{rm} -f -- {path}"))
}

/// Remove secret env-file residue older than this bound. A crash can therefore
/// leave plaintext credentials for at most one hour before the next startup GC.
const SECRET_ENV_FILE_MAX_AGE: Duration = Duration::from_secs(60 * 60);
/// Secret env-files for systemd and OCI panes, below the daemon's protected
/// `run/` dir so every backend masks them (THE-4096).
const SECRET_ENV_DIR_REL: &str = "thegn/run/sandbox-env";
/// Where releases before THE-4096 wrote them; swept by `run_gc_detailed` only.
const LEGACY_SECRET_ENV_DIR_REL: &str = "thegn/sandbox-env";

fn sweep_stale_env_files_in(
    anchor: &std::path::Path,
    rel: &std::path::Path,
    now: SystemTime,
    max_age: Duration,
) -> usize {
    let dir = anchor.join(rel);
    match std::fs::symlink_metadata(&dir) {
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) => return 0,
        Err(error) => {
            tracing::debug!(target: "thegn::sandbox", %error, "unable to inspect sandbox env-file directory");
            return 0;
        }
    }
    if rel.starts_with("thegn") {
        tighten_owned_state_dir(&anchor.join("thegn"));
    }
    match crate::fsperm::ensure_private_dir_beneath(anchor, rel) {
        Ok(dir) => dir.remove_stale_files("env", now, max_age),
        Err(error) => {
            tracing::debug!(target: "thegn::sandbox", %error, "unable to pin sandbox env-file directory");
            0
        }
    }
}

fn sweep_orphan_vpn_staging_in(
    anchor: &std::path::Path,
    rel: &std::path::Path,
    listed: Option<&std::collections::HashSet<String>>,
    removed: &[String],
    now: SystemTime,
    max_age: Duration,
) -> usize {
    let root = anchor.join(rel);
    match std::fs::symlink_metadata(&root) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => return 0,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return 0,
        Err(error) => {
            tracing::debug!(target: "thegn::sandbox", %error, "unable to inspect VPN staging directory");
            return 0;
        }
    }
    let _pinned = match crate::fsperm::ensure_private_dir_beneath(anchor, rel) {
        Ok(dir) => dir,
        Err(error) => {
            tracing::debug!(target: "thegn::sandbox", %error, "unable to pin VPN staging directory");
            return 0;
        }
    };
    let entries = match std::fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::debug!(target: "thegn::sandbox", %error, "unable to list VPN staging directory");
            return 0;
        }
    };
    let mut count = 0;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::debug!(target: "thegn::sandbox", %error, "unable to inspect VPN staging entry");
                continue;
            }
        };
        let name = entry.file_name();
        let Some(name_text) = name.to_str() else {
            continue;
        };
        if !name_text.ends_with(VPN_SIDECAR_SUFFIX) {
            continue;
        }
        let path = root.join(&name);
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => {
                tracing::debug!(target: "thegn::sandbox", %error, "unable to inspect VPN staging entry");
                continue;
            }
        };
        if metadata.file_type().is_symlink() {
            if removed.iter().any(|removed_name| removed_name == name_text) {
                match std::fs::remove_file(&path) {
                    Ok(()) => count += 1,
                    Err(error) => {
                        tracing::debug!(target: "thegn::sandbox", %error, "unable to unlink VPN staging symlink")
                    }
                }
            }
            continue;
        }
        if !metadata.is_dir() {
            continue;
        }
        let deleted_by_gc = removed.iter().any(|removed_name| removed_name == name_text);
        let old_unlisted = listed.is_some_and(|listed| {
            !listed.contains(name_text)
                && metadata
                    .modified()
                    .ok()
                    .and_then(|modified| now.duration_since(modified).ok())
                    .is_some_and(|age| age >= max_age)
        });
        if !deleted_by_gc && !old_unlisted {
            continue;
        }
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
            Ok(_) => continue,
            Err(error) => {
                tracing::debug!(target: "thegn::sandbox", %error, "unable to recheck VPN staging directory");
                continue;
            }
        };
        let files = match std::fs::read_dir(&path) {
            Ok(files) => files,
            Err(error) => {
                tracing::debug!(target: "thegn::sandbox", %error, "unable to list VPN staging files");
                continue;
            }
        };
        let mut has_residue = false;
        for file in files {
            let file = match file {
                Ok(file) => file,
                Err(error) => {
                    tracing::debug!(target: "thegn::sandbox", %error, "unable to inspect VPN staging file");
                    has_residue = true;
                    continue;
                }
            };
            let file_path = path.join(file.file_name());
            match std::fs::symlink_metadata(&file_path) {
                Ok(metadata) if metadata.is_file() || metadata.file_type().is_symlink() => {
                    if let Err(error) = std::fs::remove_file(&file_path) {
                        tracing::debug!(target: "thegn::sandbox", %error, "unable to remove VPN staging file");
                        has_residue = true;
                    }
                }
                Ok(_) => {
                    tracing::debug!(target: "thegn::sandbox", path = %file_path.display(), "keeping non-file VPN staging entry");
                    has_residue = true;
                }
                Err(error) => {
                    tracing::debug!(target: "thegn::sandbox", %error, "unable to recheck VPN staging file");
                    has_residue = true;
                }
            }
        }
        if has_residue {
            continue;
        }
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
            Ok(_) => continue,
            Err(error) => {
                tracing::debug!(target: "thegn::sandbox", %error, "unable to recheck VPN staging directory before removal");
                continue;
            }
        }
        match std::fs::remove_dir(&path) {
            Ok(()) => count += 1,
            Err(error) => {
                tracing::debug!(target: "thegn::sandbox", %error, "unable to remove VPN staging directory")
            }
        }
    }
    count
}

fn oci_env_file_arg(argv: &[String]) -> Option<PathBuf> {
    argv.windows(2)
        .find(|pair| pair[0] == "--env-file")
        .map(|pair| PathBuf::from(&pair[1]))
}

fn remove_oci_env_file_in(dir: &std::path::Path, path: &std::path::Path) -> std::io::Result<bool> {
    if path.parent() != Some(dir)
        || path.extension().and_then(std::ffi::OsStr::to_str) != Some("env")
    {
        return Ok(false);
    }
    std::fs::remove_file(path)?;
    Ok(true)
}

fn cleanup_oci_env_file(dir: &std::path::Path, path: Option<&std::path::Path>) {
    if let Some(path) = path
        && let Err(error) = remove_oci_env_file_in(dir, path)
    {
        tracing::debug!(target: "thegn::sandbox", %error, "unable to remove OCI secret env-file");
    }
}

/// Owns a systemd secret env-file until its pane launch owner is released.
#[derive(Clone, Debug)]
pub struct SecretEnvFile {
    owner: std::sync::Arc<SecretEnvFileOwner>,
}

#[derive(Debug)]
struct SecretEnvFileOwner {
    dir: PathBuf,
    path: PathBuf,
    armed: std::sync::atomic::AtomicBool,
}

impl PartialEq for SecretEnvFile {
    fn eq(&self, other: &Self) -> bool {
        self.path() == other.path()
    }
}

impl Eq for SecretEnvFile {}

impl Drop for SecretEnvFileOwner {
    fn drop(&mut self) {
        // Remove the secret before the drop returns: one unlink is cheap, and a
        // deferred removal could be lost when the process exits first.
        if self.armed.load(std::sync::atomic::Ordering::Relaxed)
            && let Err(error) = remove_oci_env_file_in(&self.dir, &self.path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::debug!(
                target: "thegn::sandbox",
                %error,
                path = %self.path.display(),
                "unable to remove unspawned systemd secret env-file"
            );
        }
    }
}

impl SecretEnvFile {
    pub fn path(&self) -> &std::path::Path {
        &self.owner.path
    }

    /// Transfer cleanup ownership to the spawned systemd unit's ExecStopPost.
    pub fn keep(self) -> PathBuf {
        self.owner
            .armed
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.path().to_path_buf()
    }

    /// Relinquish local cleanup after another backend has acknowledged ownership.
    pub fn disarm(self) {
        self.owner
            .armed
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// Adopt a generated private sandbox env-file in the current state scope.
    /// This is used by the local pane daemon after it accepts a systemd argv;
    /// it refuses paths outside the private sandbox-env directory and files
    /// that are not regular, owner-only files owned by this user.
    pub fn adopt_private_path(path: PathBuf) -> Option<Self> {
        let dir = crate::util::xdg_state_home().join(SECRET_ENV_DIR_REL);
        if path.parent() != Some(dir.as_path())
            || path.extension().and_then(std::ffi::OsStr::to_str) != Some("env")
        {
            return None;
        }
        let dir_metadata = std::fs::symlink_metadata(&dir).ok()?;
        if !dir_metadata.file_type().is_dir() {
            return None;
        }
        let metadata = std::fs::symlink_metadata(&path).ok()?;
        if !metadata.file_type().is_file() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let owner = nix::unistd::geteuid().as_raw();
            if dir_metadata.uid() != owner
                || dir_metadata.mode() & 0o022 != 0
                || metadata.uid() != owner
                || metadata.mode() & 0o077 != 0
            {
                return None;
            }
        }
        Some(Self::adopt(dir, path))
    }

    pub(crate) fn adopt(dir: PathBuf, path: PathBuf) -> Self {
        Self {
            owner: std::sync::Arc::new(SecretEnvFileOwner {
                dir,
                path,
                armed: std::sync::atomic::AtomicBool::new(true),
            }),
        }
    }
}

/// Backend argv plus any secret env-file whose lifetime follows that argv.
#[derive(Debug)]
pub struct EnterArgv {
    argv: Vec<String>,
    env_file: Option<SecretEnvFile>,
    omitted_secrets: Vec<String>,
    sandbox_name: String,
}

impl EnterArgv {
    pub fn argv(&self) -> &[String] {
        &self.argv
    }

    /// A warning naming host-sourced secrets left out because they could not be
    /// delivered confidentially (keys only, never values), or `None`.
    pub fn omitted_secrets_warning(&self) -> Option<String> {
        (!self.omitted_secrets.is_empty()).then(|| {
            format!(
                "these host-sourced secrets could not be delivered confidentially to sandbox {}, so they were left out of the pane: {}; the pane runs without them (a remote placement has no carrier for them, and a local pane needs $XDG_STATE_HOME/thegn/run/sandbox-env to be a private directory you own)",
                self.sandbox_name,
                self.omitted_secrets.join(", ")
            )
        })
    }

    /// Mark a launch as handed off; systemd's ExecStopPost removes its file.
    pub fn into_spawned(self) -> Vec<String> {
        if let Some(env_file) = self.env_file {
            env_file.keep();
        }
        self.argv
    }

    pub fn into_parts(self) -> (Vec<String>, Option<SecretEnvFile>) {
        (self.argv, self.env_file)
    }
}

/// OCI `run` options shared by the keep-alive container: mounts, network, env,
/// and uid mapping so bind-mounted files stay host-owned.
fn oci_create_opts(spec: &SandboxSpec) -> Result<Vec<String>, VolumeAdmissionError> {
    let stdin_secret_env = stdin_oci_secret_env(spec);
    oci_create_opts_with_stdin_secrets(spec, &stdin_secret_env)
}

fn oci_create_opts_with_stdin_secrets(
    spec: &SandboxSpec,
    stdin_secret_env: &[(&String, &String)],
) -> Result<Vec<String>, VolumeAdmissionError> {
    let runtime_dir = systemd_runtime_dir(std::env::var_os("XDG_RUNTIME_DIR"));
    oci_create_opts_in(spec, stdin_secret_env, runtime_dir.as_deref())
}

/// [`oci_create_opts_with_stdin_secrets`] with the host runtime dir
/// injected (tests pass a fixture; production reads `$XDG_RUNTIME_DIR`).
fn oci_create_opts_in(
    spec: &SandboxSpec,
    stdin_secret_env: &[(&String, &String)],
    runtime_dir: Option<&std::path::Path>,
) -> Result<Vec<String>, VolumeAdmissionError> {
    admit_volumes(spec)?;
    let spec = &*sealed_view(spec);
    let mut v = Vec::new();
    // Ownership marker: every container thegn creates carries `thegn.managed`,
    // so container-management (the Containers tab, `sandbox prune`) has one label
    // for containers, images and volumes alike. The `thegn-` name prefix already
    // identifies the existing estate; this converges the marker so a future
    // label-based query is exact. (The seed helper container + warm volumes are
    // already labelled at provisioning — `OciRunner::seed_volume`.)
    //
    // Skipped for Apple's `container run`: its arg parser rejects unknown flags
    // with EX_USAGE (the same reason `--security-opt`/`--pids-limit` are dropped
    // for it), and `--label` is unverified there — Apple containers stay owned by
    // their `thegn-` name, which is what management uses for them anyway.
    if spec.backend != Backend::Apple {
        v.extend(["--label".into(), crate::sandbox_manage::OWNED_LABEL.into()]);
        v.extend(["--label".into(), crate::sandbox_manage::owner_label_arg()]);
        v.extend([
            "--label".into(),
            format!(
                "{}={}",
                crate::sandbox_manage::WORKTREE_LABEL_KEY,
                crate::sandbox_manage::worktree_label_value(
                    spec.worktree.as_os_str().as_encoded_bytes()
                )
            ),
        ]);
        v.extend([
            "--label".into(),
            format!(
                "{}={}",
                crate::sandbox_manage::ROLE_LABEL_KEY,
                crate::sandbox_manage::MAIN_ROLE
            ),
        ]);
        v.extend([
            "--label".into(),
            format!("{SEAL_LABEL}={}", u8::from(spec.seal_home.is_some())),
        ]);
        v.extend([
            "--label".into(),
            format!("{POLICY_LABEL}={}", expected_policy(spec)),
        ]);
    }
    // Run under a specific OCI runtime (gVisor's `runsc`, libkrun's `krun`, …)
    // when requested. podman/docker persist the runtime in the container config,
    // so only `create` needs the flag — `exec`/`inspect`/teardown via `oci_prefix`
    // pick it up automatically. Apple's `container` rejects the flag, so it is
    // emitted only for the engines that accept it.
    if spec.backend.accepts_runtime_flag()
        && let Some(rt) = spec
            .oci_runtime
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
    {
        v.extend(["--runtime".into(), rt.to_string()]);
    }
    match spec.backend {
        Backend::Podman => v.extend(["--userns".into(), "keep-id".into()]),
        Backend::PodmanRootful => {
            if spec.placement.is_local()
                && let Some((uid, gid)) = local_uid_gid()
            {
                v.extend(["--user".into(), format!("{uid}:{gid}")]);
            }
        }
        Backend::Docker => {
            if spec.placement.is_local()
                && let Some((uid, gid)) = local_uid_gid()
            {
                v.extend(["--user".into(), format!("{uid}:{gid}")]);
            }
        }
        _ => {}
    }
    // When a VPN sidecar owns the netns (sidecar/proxy mode), the worktree
    // container joins it and its only egress is the tunnel. `--network
    // container:` is mutually exclusive with `--dns`/`-p`/other `--network`
    // flags (podman/docker reject them), so those are suppressed below.
    let vpn_join = vpn_sidecar_join(spec);
    if let Some(sidecar) = &vpn_join {
        v.extend(["--network".into(), format!("container:{sidecar}")]);
    } else {
        match spec.network {
            // Apple's `container` has neither keyword: `--network none` names a
            // network, and there is no host-network mode at all. The launch
            // gate refuses both (`network-unexpressible`) before argv is
            // composed, so emit nothing here rather than attach to a network
            // called `none` or invent a `host` network. A direct caller stays
            // on Apple's default NAT network.
            Network::Host | Network::None | Network::Allowlist
                if spec.backend == Backend::Apple => {}
            Network::Host => v.extend(["--network".into(), "host".into()]),
            Network::None | Network::Allowlist => {
                v.extend(["--network".into(), "none".into()]);
            }
            Network::Nat => {}
        }
    }
    // `in_container` VPN mode runs the tunnel client inside this very container,
    // so it needs the tunnel capabilities here (this is the explicit, less-
    // isolated mode; sidecar mode keeps the worktree's caps untouched).
    if let Some(vpn) = &spec.vpn
        && vpn.mode == VpnMode::InContainer
    {
        v.extend([
            "--cap-add".into(),
            "NET_ADMIN".into(),
            "--device".into(),
            "/dev/net/tun".into(),
        ]);
    }
    for m in &spec.mounts {
        // Never bind-mount the host's DNS/hosts files into an OCI container:
        // it has its own netns, so the runtime synthesizes a correct resolv.conf
        // (for NAT it rewrites loopback resolvers — systemd-resolved's 127.0.0.53,
        // a dnsmasq/Tailscale stub at 127.0.0.1 — to the NAT gateway, keeping
        // routable nameservers + search domains). Force-mounting the host file
        // (loopback-only on any systemd-resolved box) points DNS at the
        // container's own empty loopback → "Could not resolve host". bwrap/systemd
        // share the host netns and keep these mounts (loopback works there).
        if !oci_emits_mount(m) {
            continue;
        }
        let suffix = if m.ro { ":ro" } else { "" };
        v.extend(["-v".into(), format!("{}:{}{suffix}", m.host, m.dest)]);
    }
    // THE-2009: a local bind exposing $XDG_RUNTIME_DIR also exposes the user
    // bus and the podman/docker/systemd sockets. Mask them after the user binds,
    // as bwrap does. Remote placements: the host paths are the remote's (and
    // `config validate` warns). Other OCI runtimes are VMs whose shares cannot
    // carry a host unix socket, and Apple rejects unknown flags.
    v.extend(oci_runtime_escape_args(spec, runtime_dir));
    // THE-2695: the credentials and sibling repositories `standard` hides.
    v.extend(oci_hidden_path_args(spec));
    // When devenv lives in the Nix store, bind-mount /nix read-only so the
    // container can exec the resolved absolute path. Consistent with bwrap
    // which already does `--ro-bind /nix/store /nix/store`.
    //
    // Same ABI gate as the toolchain mounts and the daemon socket: on a Mac the
    // store holds Mach-O, so the "resolved absolute path" the guest would exec is
    // unrunnable there — and `/nix` is outside the VM's shared set, so the bind
    // fails the create before that ever matters.
    if emits_nix_bind(spec) {
        v.extend(["-v".into(), "/nix:/nix:ro".into()]);
    }
    // Host-sourced secrets stay off argv. Local and stdin-capable remote
    // placements feed the env-file body over the control process stdin. A
    // placement that can carry neither (provider, or any other
    // remote kind without stdin forwarding) omits them: a pane without the
    // secret is safer than a credential in a process argument.
    let (inline_env, secret_env) = partition_secret_env(spec);
    let inline_env: EnvPairs<'_> = if stdin_secret_env.is_empty() {
        inline_env
    } else {
        inline_env
            .into_iter()
            .filter(|pair| !stdin_secret_env.contains(pair))
            .collect()
    };
    if oci_create_uses_stdin(spec) && !stdin_secret_env.is_empty() {
        v.extend(["--env-file".into(), "/dev/stdin".into()]);
    } else if spec.placement.is_local() {
        let (secret_env, _omitted) = split_env_file_unsafe_secrets(&spec.name, secret_env);
        if let Some(envfile) = write_secret_env_file(&spec.name, &secret_env, true) {
            v.extend(["--env-file".into(), envfile.to_string_lossy().into_owned()]);
        } else if !secret_env.is_empty() {
            // Never put host-sourced secrets back on argv if the protected file
            // cannot be created. The sandbox runs without the secret in that rare
            // case; a failed tool is safer than a credential leak.
            let keys = secret_keys(&secret_env);
            tracing::error!(
                target: "thegn::sandbox",
                name = %spec.name,
                keys = %keys,
                "unable to create protected OCI environment file; omitting host-sourced secrets"
            );
        }
    } else if !secret_env.is_empty() {
        // The runtime lives behind a transport that cannot carry a confidential
        // env-file. Keys only: a value must never reach a log line either.
        let keys = secret_keys(&secret_env);
        tracing::warn!(
            target: "thegn::sandbox",
            name = %spec.name,
            placement = %spec.placement.kind(),
            keys = %keys,
            "remote OCI placement cannot carry host-sourced secrets; omitting them from the container create"
        );
    }
    for (k, val) in &inline_env {
        v.extend(["-e".into(), format!("{k}={val}")]);
    }
    for (vol_name, dest) in &spec.volumes {
        v.extend(["-v".into(), format!("{}:{}", vol_name, dest)]);
    }

    if let Some(gpu) = &spec.gpu {
        if spec.backend == Backend::Docker {
            v.extend(["--gpus".into(), gpu.clone()]);
        } else if spec.backend == Backend::Podman {
            v.extend(["--device".into(), "nvidia.com/gpu=all".into()]);
        }
    }

    if let Some(c) = &spec.limits.cpu {
        v.extend(["--cpus".into(), cpu_limit_for(spec.backend, c)]);
    }
    if let Some(m) = &spec.limits.memory {
        v.extend(["--memory".into(), m.clone()]);
    }

    // Hardening knobs (resolved from the active SandboxProfile). Read-only root
    // needs writable tmpfs scratch for /tmp and /run so the shell and common
    // tools still work; the worktree + cache binds are already rw.
    if spec.read_only_root {
        v.extend([
            "--read-only".into(),
            "--tmpfs".into(),
            "/tmp".into(),
            "--tmpfs".into(),
            "/run".into(),
        ]);
    }
    for cap in &spec.drop_capabilities {
        v.extend(["--cap-drop".into(), cap.clone()]);
    }
    for cap in &spec.add_capabilities {
        v.extend(["--cap-add".into(), cap.clone()]);
    }
    // `--security-opt`/`--pids-limit` are docker/podman spellings that Apple's
    // `container run` rejects outright (exit 64), so gate them on the backend
    // rather than the profile. What was dropped is reported via
    // `unsupported_hardening`, never swallowed.
    if backend_supports_proc_hardening(spec.backend) {
        if spec.no_new_privileges {
            v.extend(["--security-opt".into(), "no-new-privileges".into()]);
        }
        if let Some(p) = spec.pids_limit {
            v.extend(["--pids-limit".into(), p.to_string()]);
        }
    }

    // Published ports must live on the netns owner. When a VPN sidecar owns the
    // netns, `-p` is illegal on the joining worktree container (it should be set
    // on the sidecar instead); warn and skip rather than fail the create.
    if vpn_join.is_none() {
        for p in &spec.ports {
            v.extend(["-p".into(), p.clone()]);
        }
    } else if !spec.ports.is_empty() {
        msg::warn(
            "sandbox: [sandbox] ports are ignored when a VPN sidecar owns the \
             network namespace; publish them on the sidecar instead.",
        );
    }
    Ok(v)
}

/// The local podman/docker args masking runtime-dir escapes exposed by
/// `spec.mounts` (empty for remote placements and other OCI runtimes).
fn oci_runtime_escape_args(
    spec: &SandboxSpec,
    runtime_dir: Option<&std::path::Path>,
) -> Vec<String> {
    if !spec.placement.is_local()
        || !matches!(
            spec.backend,
            Backend::Podman | Backend::PodmanRootful | Backend::Docker
        )
    {
        return Vec::new();
    }
    let mount_refs: Vec<(&std::path::Path, &std::path::Path)> = spec
        .mounts
        .iter()
        .filter(|m| oci_emits_mount(m))
        .map(|m| (std::path::Path::new(&m.host), std::path::Path::new(&m.dest)))
        .collect();
    let mut explicit_dests: Vec<&std::path::Path> =
        mount_refs.iter().map(|(_, dest)| *dest).collect();
    explicit_dests.push(&spec.worktree);
    crate::sandbox_runtime_escape::oci_mask_args(
        &crate::sandbox_runtime_escape::host_runtime_escape_masks(
            runtime_dir,
            &mount_refs,
            &explicit_dests,
        ),
    )
}

/// The local OCI args masking the paths a `standard` spec hides (THE-2695)
/// wherever a bind exposes them. Local Apple, podman and docker containers
/// support the `--tmpfs` and `-v` forms emitted here.
fn oci_hidden_path_args(spec: &SandboxSpec) -> Vec<String> {
    if spec.hidden_paths.is_empty()
        || !spec.placement.is_local()
        || !matches!(
            spec.backend,
            Backend::Podman | Backend::PodmanRootful | Backend::Docker | Backend::Apple
        )
    {
        return Vec::new();
    }
    let mount_refs: Vec<(&std::path::Path, &std::path::Path)> = spec
        .mounts
        .iter()
        .filter(|m| oci_emits_mount(m))
        .map(|m| (std::path::Path::new(&m.host), std::path::Path::new(&m.dest)))
        .collect();
    let mut explicit_dests: Vec<&std::path::Path> =
        mount_refs.iter().map(|(_, dest)| *dest).collect();
    explicit_dests.push(&spec.worktree);
    crate::sandbox_runtime_escape::oci_mask_args(&crate::sandbox_hidden::host_hidden_masks(
        &spec.hidden_paths,
        &mount_refs,
        &explicit_dests,
    ))
}

/// When a VPN sidecar owns this worktree's network namespace (`sidecar`/`proxy`
/// mode), the worktree OCI container joins it via `--network container:<name>`
/// and MUST NOT also set `--dns`/`-p`/another `--network` (podman/docker reject
/// those on a container-netns join). Returns the sidecar name, or `None` when no
/// sidecar is in play (no VPN, or `in_container`/`netns` mode).
fn vpn_sidecar_join(spec: &SandboxSpec) -> Option<String> {
    let vpn = spec.vpn.as_ref()?;
    matches!(vpn.mode, VpnMode::Sidecar | VpnMode::Proxy).then(|| vpn_sidecar_name(&spec.name))
}

/// Like [`oci_create_opts`] but lets the caller suppress Podman's
/// `--userns keep-id` flag for the rootless-fallback retry path.
fn oci_create_opts_with_keep_id(
    spec: &SandboxSpec,
    keep_id: bool,
) -> Result<Vec<String>, VolumeAdmissionError> {
    let stdin_secret_env = stdin_oci_secret_env(spec);
    oci_create_opts_with_keep_id_and_stdin_secrets(spec, keep_id, &stdin_secret_env)
}

fn oci_create_opts_with_keep_id_and_stdin_secrets(
    spec: &SandboxSpec,
    keep_id: bool,
    stdin_secret_env: &[(&String, &String)],
) -> Result<Vec<String>, VolumeAdmissionError> {
    admit_volumes(spec)?;
    let mut v = Vec::new();
    match spec.backend {
        Backend::Podman if keep_id => {
            v.extend(["--userns".into(), "keep-id".into()]);
        }
        Backend::Podman => {}
        Backend::PodmanRootful => {
            if spec.placement.is_local()
                && let Some((uid, gid)) = local_uid_gid()
            {
                v.extend(["--user".into(), format!("{uid}:{gid}")]);
            }
        }
        Backend::Docker => {
            if spec.placement.is_local()
                && let Some((uid, gid)) = local_uid_gid()
            {
                v.extend(["--user".into(), format!("{uid}:{gid}")]);
            }
        }
        _ => {}
    }
    // All other opts (network, mounts, env, volumes, gpu, limits, ports) are
    // identical to oci_create_opts — delegate by temporarily re-routing:
    // build via oci_create_opts and strip the userns flag if present.
    let mut full = oci_create_opts_with_stdin_secrets(spec, stdin_secret_env)?;
    if spec.backend == Backend::Podman && !keep_id {
        // Drop "--userns" and "keep-id" (two consecutive entries).
        let mut out = Vec::with_capacity(full.len());
        let mut skip = false;
        for item in full.drain(..) {
            if item == "--userns" {
                skip = true;
                continue;
            }
            if skip && item == "keep-id" {
                skip = false;
                continue;
            }
            skip = false;
            out.push(item);
        }
        Ok(out)
    } else {
        Ok(full)
    }
}

/// Does `backend`'s guest run the same OS and ABI as this host?
///
/// Only OCI backends can have a foreign guest: their container is *always* a
/// Linux one, so on a Mac (or Windows) it lives inside a Linux VM while the host
/// binaries are Mach-O (or PE). Every other backend — bwrap, systemd, `none` —
/// executes on this host's own kernel, so host and guest are the same system by
/// construction and the answer is yes regardless of OS.
///
/// This gates the three places thegn injects **host** toolchain paths into a
/// container: [`crate::sandbox_mounts::host_toolchain_mounts`], the Tier-B Nix
/// daemon socket, and the devenv `/nix` bind. All three exist so the user's real
/// shell and toolchain work unchanged inside the sandbox, and all three are
/// nonsense across an ABI boundary — a Mach-O `/nix/store` cannot execute in a
/// Linux guest, and a darwin nix-daemon serves darwin store paths.
///
/// They also **fail the container outright** rather than merely not helping:
/// `-v /bin:/bin:ro` overmounts the guest's own `/bin/sh` with Mach-O ("Exec
/// format error"), and on macOS the VM shares only a fixed set of host
/// directories, so binding an unshared one (`/nix` is not in podman machine's
/// `/Users`, `/private`, `/var/folders`) makes `run` exit 125 with
/// `statfs /nix: no such file or directory` before any container exists.
pub(crate) fn guest_shares_host_abi(backend: Backend, os: HostOs) -> bool {
    !backend.is_oci() || os == HostOs::Linux
}

pub(crate) fn backend_prefix(backend: Backend) -> Vec<String> {
    match backend {
        Backend::PodmanRootful => vec!["sudo".into(), "-n".into(), "podman".into()],
        _ => vec![backend.binary().into()],
    }
}

/// The cheap "is this runtime actually usable?" command for `backend`, appended
/// to [`backend_prefix`]. `None` ⇒ no liveness verb is known, so a PATH-presence
/// probe stands in.
///
/// Presence on PATH is NOT usability for a client/daemon runtime: the `docker`
/// CLI installs happily with `dockerd` stopped or Docker Desktop quit, and
/// `brew install container` leaves Apple's binary on PATH with its service (and
/// its VM kernel) uninstalled. Both then answered "available", got selected, and
/// failed EVERY pane downstream in `sandbox_prefetch::prefetch_image` — a broken
/// editor whose real cause never reached the user. `podman-rootful` already had
/// to do this (rootful can't be seen from PATH at all); this generalises it.
///
/// `None` for `bwrap`/`systemd` is deliberate and permanent: they are process
/// wrappers with no daemon, so being on PATH *is* being usable. `smol`/`wsl` are
/// `None` pending someone verifying their verbs against the real runtimes —
/// guessing here would regress a backend that currently works.
pub(crate) fn liveness_argv(backend: Backend) -> Option<Vec<&'static str>> {
    match backend {
        // `version` talks to the daemon/service, so it fails when one is down.
        Backend::Podman | Backend::PodmanRootful | Backend::Docker => Some(vec!["version"]),
        // Apple's own answer to "are the services up?" — it is also what the CLI
        // tells you to run when they are not.
        Backend::Apple => Some(vec!["system", "status"]),
        Backend::Bwrap | Backend::Systemd => None,
        Backend::Smol | Backend::Wsl => None,
        Backend::WinAppContainer | Backend::WinJobObject | Backend::None => None,
    }
}

/// Whether `backend`'s `run` accepts the docker/podman hardening flags
/// `--security-opt` and `--pids-limit`.
///
/// Apple's `container run` accepts `-v`, `--tmpfs`, `--cap-add`/`--cap-drop`,
/// `--read-only`, `--memory` and `--cpus`, but has **no** `--security-opt` and
/// **no** `--pids-limit`. Emitting either makes the create exit 64 (EX_USAGE),
/// so the default `hardened` profile could never start an `apple` container even
/// once the pull verb was right. The per-container Linux VM already earns
/// [`crate::capabilities::IsolationClass::GuestKernel`], so dropping the two
/// in-guest knobs is a narrowing we can afford — but the caller must SAY so (see
/// [`unsupported_hardening`]) rather than silently ship a weaker profile.
pub(crate) fn backend_supports_proc_hardening(backend: Backend) -> bool {
    backend != Backend::Apple
}

/// The hardening knobs `spec` asked for that `spec.backend` cannot express, as
/// user-facing flag names. Empty when nothing was dropped.
///
/// Surfaced through the sandbox `warnings` vec so `thegn doctor` and the Sandbox
/// panel report the profile that is actually in force, not the one requested —
/// the same rule `display observed containment, not the recorded pick` already
/// applies to the backend itself.
pub fn unsupported_hardening(spec: &SandboxSpec) -> Vec<&'static str> {
    let mut out = Vec::new();
    if backend_supports_proc_hardening(spec.backend) {
        return out;
    }
    if spec.no_new_privileges {
        out.push("no-new-privileges");
    }
    if spec.pids_limit.is_some() {
        out.push("pids-limit");
    }
    out
}

/// Resource-limit warnings for a local host process on macOS. `Backend::None`
/// is the concrete host path in this tree; there is no `Seatbelt` backend yet.
/// This is advisory because the missing caps protect availability, not integrity.
pub fn local_resource_limit_warnings(
    spec: &SandboxSpec,
    os: crate::sandbox_backend::HostOs,
) -> Vec<String> {
    if spec.backend != Backend::None
        || !spec.placement.is_local()
        || os != crate::sandbox_backend::HostOs::MacOs
    {
        return Vec::new();
    }
    let mut warnings = Vec::new();
    if spec.limits.memory.is_some() {
        warnings.push(
            "memory limit not enforceable for local host panes on macOS; use `apple` or `podman` for a hard ceiling"
                .to_string(),
        );
    }
    if spec.pids_limit.is_some() {
        warnings.push(
            "pids limit not enforceable for local host panes on macOS; RLIMIT_NPROC is per-user; use `podman` for a pids ceiling"
                .to_string(),
        );
    }
    warnings
}

/// Warn that `oci_runtime` was configured on an engine whose create command has
/// no `--runtime` flag, so the value is ignored and the reported class is the
/// one the backend provides on its own. Deduplicated within `warnings` so a
/// resolve that calls this more than once reports it once.
pub fn warn_unsupported_oci_runtime(spec: &SandboxSpec, warnings: &mut Vec<String>) {
    let configured = spec
        .oci_runtime
        .as_deref()
        .is_some_and(|rt| !rt.trim().is_empty());
    if configured && spec.backend.is_oci() && !spec.backend.accepts_runtime_flag() {
        let warning = format!(
            "oci_runtime ignored: {} has no --runtime",
            spec.backend.label()
        );
        if !warnings.contains(&warning) {
            warnings.push(warning);
        }
    }
}

/// `--cpus` as `backend` will accept it.
///
/// docker/podman take a fractional core count (`"1.5"`); Apple's `container`
/// parses an **integer** and rejects anything else. Round up so a fractional cap
/// never silently becomes a tighter one than the user asked for, and floor at 1
/// so a sub-core request doesn't become `--cpus 0`.
pub(crate) fn cpu_limit_for(backend: Backend, cpus: &str) -> String {
    if backend != Backend::Apple {
        return cpus.to_string();
    }
    match cpus.trim().parse::<f64>() {
        Ok(n) if n.is_finite() && n > 0.0 => (n.ceil() as u64).max(1).to_string(),
        // Unparseable: hand it through untouched rather than invent a number —
        // the runtime's own error names the real problem.
        _ => cpus.to_string(),
    }
}

/// The OCI runtime prefix for a *resolved spec*, including the remote-daemon
/// connection flag when `[sandbox] oci_host` is set (drives a remote daemon
/// instead of SSH-wrapping the whole argv). podman takes `--url <ssh://…>` (or
/// `--connection <name>` for a configured connection); docker takes `-H <host>`.
/// Falls back to the plain [`backend_prefix`] for the local daemon, a non-OCI
/// backend, or an engine with no podman/docker connection option (Apple,
/// reserved kinds). Used by every container lifecycle/exec call so create,
/// inspect, exec and teardown all target the same daemon.
pub(crate) fn oci_prefix(spec: &SandboxSpec) -> Vec<String> {
    oci_prefix_for(spec.backend, spec.oci_host.as_deref())
}

/// [`oci_prefix`] without a full spec: the backend + optional `oci_host` are all
/// that determine the daemon-connection flag. Lets path-only teardowns
/// (`teardown`/`teardown_by_path`) target the same remote daemon a create used.
pub(crate) fn oci_prefix_for(backend: Backend, oci_host: Option<&str>) -> Vec<String> {
    let mut v = backend_prefix(backend);
    let Some(host) = oci_host.map(str::trim).filter(|h| !h.is_empty()) else {
        return v;
    };
    if !matches!(
        backend,
        Backend::Podman | Backend::PodmanRootful | Backend::Docker
    ) {
        return v;
    }
    // Insert the global connection flag right after the binary (before the
    // subcommand). For rootful podman the binary is at index 2 (`sudo -n podman`).
    let bin_idx = if backend == Backend::PodmanRootful {
        2
    } else {
        0
    };
    let flags: Vec<String> = match backend {
        Backend::Docker => vec!["-H".into(), host.to_string()],
        // podman: a URL (scheme://) is `--url`; a bare token is a named `--connection`.
        _ if host.contains("://") => vec!["--url".into(), host.to_string()],
        _ => vec!["--connection".into(), host.to_string()],
    };
    for (i, f) in flags.into_iter().enumerate() {
        v.insert(bin_idx + 1 + i, f);
    }
    v
}

/// The argv prefix to invoke the container CLI for an OCI `backend`
/// (`["podman"]`, `["sudo", "-n", "podman"]`, `["docker"]`, …), or `None` for a
/// non-OCI backend. Lets the host drive a VPN sidecar via the *same* runtime as
/// the worktree container (so `--network container:` shares a user namespace).
pub fn oci_runtime_prefix(backend: Backend) -> Option<Vec<String>> {
    backend.is_oci().then(|| backend_prefix(backend))
}

pub(crate) fn run_local_output(prefix: &[String], args: &[&str]) -> Option<String> {
    // Bounded by PROBE_TIMEOUT: these are control-plane probes (`ps`, `stats`)
    // on the recurring container-refresh cadence — a wedged runtime (stuck
    // podman machine, broken overlay) must fail the probe fast, not hang the
    // hydrate thread forever (the raw `Command::output()` this replaced had no
    // deadline).
    let mut argv: Vec<String> = prefix.to_vec();
    argv.extend(args.iter().map(|a| a.to_string()));
    let (ok, stdout) = output_with_timeout(&argv, PROBE_TIMEOUT).ok()?;
    ok.then_some(stdout)
}

/// Run a control-plane command (locally, or on the remote over ssh). Returns
/// whether it succeeded.
pub(crate) fn run_control_owned(
    spec: &SandboxSpec,
    argv: &[String],
    timeout: Duration,
) -> Option<bool> {
    run_control_t_owned(&spec.placement, argv, timeout)
}

fn run_control_t_owned(placement: &Placement, argv: &[String], timeout: Duration) -> Option<bool> {
    let argv = placement.control_argv(argv);
    status_with_timeout(&argv, timeout).ok()
}

/// Like [`run_control_t_owned`] but also captures stdout. Wraps argv through the
/// placement's control primitive (ssh batch / kubectl exec / provider).
fn output_control_owned(
    spec: &SandboxSpec,
    argv: &[String],
    timeout: Duration,
) -> Option<(bool, String)> {
    let full: Vec<String> = spec.placement.control_argv(argv);
    output_with_timeout(&full, timeout).ok()
}

/// Local uid/gid via `id` (no libc dep). None if `id` is unavailable.
fn local_uid_gid() -> Option<(u32, u32)> {
    let uid = Command::new("id").arg("-u").output().ok()?;
    let gid = Command::new("id").arg("-g").output().ok()?;
    let u = String::from_utf8_lossy(&uid.stdout).trim().parse().ok()?;
    let g = String::from_utf8_lossy(&gid.stdout).trim().parse().ok()?;
    Some((u, g))
}

/// Runtime substrate the bwrap backend hardcodes into its argv (read-only).
/// Anything covered here must be skipped when emitting `spec.mounts`, and
/// counts as "already reachable in-sandbox" for identity-key resolution.
pub const BWRAP_SUBSTRATE: &[&str] = &[
    "/nix/store",
    "/run/current-system",
    "/bin",
    "/usr",
    "/lib",
    "/lib64",
    "/etc",
];

// SSH credential plumbing (flattened-config materialization, identity-key
// mounts) lives in `crate::ssh_creds`; re-exported here for existing callers.
pub use crate::ssh_creds::prepare_ssh_config;
pub use crate::ssh_creds::prepare_ssh_dir;
pub use crate::ssh_creds::prepare_ssh_dir_for_mounts;

#[derive(Debug, Default, Clone)]
pub struct SandboxStats {
    pub cpu: String,
    pub mem: String,
}

pub fn stats(spec: &SandboxSpec) -> Option<SandboxStats> {
    if !spec.backend.is_oci() {
        return None;
    }
    // Build the argv from oci_prefix (so rootful/`oci_host` specs hit the daemon
    // that actually holds the container — a bare `binary()` queries the local
    // rootless store, always empty for those) and wrap it through the
    // placement's control primitive (ssh/kubectl/provider) for remote worktrees.
    // format: CPUPerc|MemUsage
    let mut argv = oci_prefix(spec);
    argv.extend([
        "stats".into(),
        "--no-stream".into(),
        "--format".into(),
        "{{.CPUPerc}}|{{.MemUsage}}".into(),
        spec.name.clone(),
    ]);
    // Bounded like every other control-plane probe: a wedged runtime must not
    // hang the caller.
    let (_, stdout) = output_control_owned(spec, &argv, PROBE_TIMEOUT)?;
    parse_sandbox_stats(stdout.trim())
}

fn parse_sandbox_stats(output: &str) -> Option<SandboxStats> {
    let parts: Vec<&str> = output.split('|').collect();
    if parts.len() != 2 {
        return None;
    }
    let mem = parts[1]
        .split('/')
        .next()
        .unwrap_or(parts[1])
        .trim()
        .to_string();
    Some(SandboxStats {
        cpu: parts[0].trim().to_string(),
        mem,
    })
}

pub fn identify_orphans(active_worktrees: &[String], containers: &[String]) -> Vec<String> {
    // Reconcile v2 worktree and profile locators, legacy slug forms, companions,
    // and Compose service replicas. Names remain locators; verified ownership
    // labels refine destructive GC candidates below.
    // Try the unstripped name first because a real worktree slug may end in a
    // companion suffix. This check can only add keeps; names without a companion
    // suffix keep the existing behavior. If that aliases one worktree's main
    // container and another's companion, keep it (fail-closed over-keep),
    // never remove it.
    // Reaping is fail-closed: any container that maps to an active worktree by any
    // of these forms is kept.
    let active_bases: Vec<Vec<String>> = active_worktrees
        .iter()
        .map(|worktree| {
            let slug = util::slugify(worktree);
            let hashed = format!("{slug}-{}", util::short_hash(worktree, 6));
            let digest = worktree_name_digest(worktree.as_bytes());
            let compact =
                compact_name_digest(b"thegn.sandbox-worktree-name.v2\0", worktree.as_bytes());
            let short = digest[..13].to_string();
            vec![slug, hashed, digest, compact, short]
        })
        .collect();

    let maps_to_active = |rest: &str| -> bool {
        active_bases.iter().any(|bases| {
            bases.iter().any(|base| {
                if rest == base || rest.ends_with(&format!("-{base}")) {
                    return true;
                }
                // V2 profile names carry the exact worktree digest before the
                // profile/worktree-pair digest. Keep them without interpreting
                // any user-controlled suffix as a companion role.
                if base.len() == 13 && rest.contains(&format!("-{base}-")) {
                    return true;
                }
                if base.len() == 32 && rest.contains(&format!("-{base}")) {
                    return true;
                }
                let suffix = rest.strip_prefix(base).or_else(|| {
                    rest.find(&format!("-{base}"))
                        .map(|index| &rest[index + base.len() + 1..])
                });
                let Some(suffix) = suffix else {
                    return false;
                };
                let Some(separator) = suffix.chars().next().filter(|ch| *ch == '-' || *ch == '_')
                else {
                    return false;
                };
                let service_and_replica = &suffix[separator.len_utf8()..];
                let Some((service, replica)) = service_and_replica.rsplit_once(separator) else {
                    return false;
                };
                // Known fail-closed over-keep: dead `wt-feat-fix-2` can look
                // like service `fix` replica 2 while live `wt-feat` exists.
                !service.is_empty()
                    && !replica.is_empty()
                    && replica.bytes().all(|byte| byte.is_ascii_digit())
            })
        })
    };

    containers
        .iter()
        .filter(|c| c.starts_with(CONTAINER_PREFIX))
        .filter(|c| {
            let raw = c.strip_prefix(CONTAINER_PREFIX).unwrap_or(c.as_str());
            if maps_to_active(raw) {
                return false;
            }
            // Strip the companion suffixes to get the worktree/profile container
            // base (`thegn-{slug}` or `thegn-{profile}-{slug}`).
            let base = strip_vpn_suffix(strip_agent_suffix(c));
            let Some(rest) = base.strip_prefix(CONTAINER_PREFIX) else {
                return true;
            };
            // Keep plain/profile bases and service-replica suffixes for every
            // active slug; unknown forms remain eligible for orphan cleanup.
            !maps_to_active(rest)
        })
        .cloned()
        .collect()
}

/// The "list every container, including stopped" command for `backend`, appended
/// to [`backend_prefix`]. `None` ⇒ this backend is not swept.
///
/// Apple's CLI is not docker-compatible here: it has no `ps`, and no Go
/// templates. It does have `ls --format json`, whose entries carry a top-level
/// `id` — and since `container run --name X` "uses the specified name as the
/// container ID", thegn's existing `thegn-{slug}` scheme lands in that field
/// unchanged.
///
/// `wsl` is deliberately absent: its command shape is unverified, and this feeds
/// a **force-remove**. A wrong guess here deletes someone's container, so it
/// waits for someone who can check it against the real runtime.
/// Apple is list-only until its label-filter semantics are verified; Smol is
/// reserved (never created), so there is nothing to sweep.
pub(crate) fn gc_list_argv(backend: Backend) -> Option<Vec<&'static str>> {
    match backend {
        Backend::Podman | Backend::PodmanRootful | Backend::Docker => {
            Some(vec!["ps", "-a", "--format", "{{.Names}}"])
        }
        Backend::Apple => Some(vec!["ls", "-a", "--format", "json"]),
        _ => None,
    }
}

/// Container names from `backend`'s list output. Pure, so both shapes are tested
/// without a runtime. Unparseable output yields nothing — the sweep force-removes
/// what this returns, so "I don't understand this" must mean "delete nothing",
/// never "delete everything".
pub(crate) fn parse_container_list(backend: Backend, stdout: &str) -> Vec<String> {
    match backend {
        Backend::Apple => serde_json::from_str::<serde_json::Value>(stdout)
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(|e| e.get("id")?.as_str().map(str::to_string))
            .collect(),
        _ => stdout
            .lines()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
    }
}

/// Remove orphaned thegn containers (containers whose worktree no longer
/// exists in the DB). Returns the names of containers that were removed.
///
/// Sweeps every OCI backend that could hold a thegn container, not a fixed list:
/// the old `[Podman, Docker, Smol]` silently leaked **rootful podman** (a
/// separate container store, so the rootless pass never sees it) on Linux and
/// **apple** on macOS — where each leaked container also pins its own Linux VM.
pub fn run_gc(db_worktrees: &[String]) -> Vec<String> {
    let report = run_gc_detailed(db_worktrees);
    let unverified_count = report
        .unverified
        .iter()
        .map(|(_, names)| names.len())
        .sum::<usize>();
    if unverified_count > 0 {
        tracing::info!(
            target: "thegn::sandbox",
            count = unverified_count,
            "orphan GC kept unverified containers; run `thegn sandbox gc` to list them"
        );
    }
    report
        .removed
        .into_iter()
        .flat_map(|(_, names)| names)
        .collect()
}

/// [`run_gc`] results grouped by backend for the on-demand `thegn sandbox gc`
/// report. Only this profile's labelled orphans are removed; failed removals
/// and unverified orphan-looking names are returned for the user to review.
/// The startup sweep uses the flattened successes and logs failures.
pub struct GcReport {
    pub removed: Vec<(&'static str, Vec<String>)>,
    pub failed: Vec<(&'static str, Vec<String>)>,
    pub unverified: Vec<(&'static str, Vec<String>)>,
}

struct GcBackendPlan {
    backend: Backend,
    listed: Vec<String>,
    remove: Vec<String>,
    unverified: Vec<String>,
}

/// Force-remove each planned orphan and return only the names the runtime
/// confirmed removing. A failed or timed-out `rm -f` may leave the container
/// (and its VPN sidecar staging) in place, so it must not be reported as removed
/// nor feed the staging sweep, which deletes staging for names gone everywhere.
fn remove_gc_orphans(orphans: Vec<String>, mut rm: impl FnMut(&str) -> bool) -> Vec<String> {
    orphans
        .into_iter()
        .filter(|orphan| {
            let ok = rm(orphan);
            if !ok {
                tracing::warn!(
                    target: "thegn::sandbox",
                    container = %orphan,
                    "orphan GC could not remove container; kept"
                );
            }
            ok
        })
        .collect()
}

pub fn run_gc_detailed(db_worktrees: &[String]) -> GcReport {
    let state_home = util::xdg_state_home();
    sweep_stale_env_files_in(
        &state_home,
        std::path::Path::new(SECRET_ENV_DIR_REL),
        SystemTime::now(),
        SECRET_ENV_FILE_MAX_AGE,
    );
    sweep_stale_env_files_in(
        &state_home,
        std::path::Path::new(LEGACY_SECRET_ENV_DIR_REL),
        SystemTime::now(),
        SECRET_ENV_FILE_MAX_AGE,
    );
    crate::sandbox_compose::sweep_stale_label_files_in(
        &state_home,
        SystemTime::now(),
        SECRET_ENV_FILE_MAX_AGE,
    );
    let removed_adoption_records = crate::sandbox_compose::sweep_stale_adoption_records_in(
        &state_home,
        db_worktrees,
        SystemTime::now(),
        SECRET_ENV_FILE_MAX_AGE,
    );
    if removed_adoption_records > 0 {
        tracing::debug!(
            target: "thegn::sandbox",
            removed = removed_adoption_records,
            "swept stale Compose adoption records"
        );
    }
    let mut listed_names = std::collections::HashSet::new();
    let mut plans = Vec::new();
    let mut listed_any = false;
    for backend in Backend::all_oci() {
        let Some(list) = gc_list_argv(backend) else {
            continue;
        };
        // `available` (not a bare PATH check) so a backend whose daemon is down
        // is skipped rather than probed — we could not list it anyway — and so
        // `sudo -n podman` only runs where rootful is actually usable. Rides the
        // probe cache, so this costs nothing after the resolver's first pass.
        if available(&Placement::Local, backend) != RuntimeProbe::Present {
            continue;
        }

        // Bounded like every other control-plane call — this runs on the startup
        // spawn_blocking task, so a wedged runtime must not pin it forever.
        let mut ps = backend_prefix(backend);
        ps.extend(list.iter().map(|s| (*s).to_string()));
        let (ok, stdout) = match output_with_timeout(&ps, PROBE_TIMEOUT) {
            Ok(result) => result,
            Err(_) => continue,
        };
        if !ok {
            continue;
        }

        let containers = parse_container_list(backend, &stdout);
        listed_any = true;
        listed_names.extend(containers.iter().cloned());
        let identity = crate::sandbox_manage::owner_identity();
        let mine = crate::sandbox_manage::gc_owned_list_argv(backend, &identity).and_then(|argv| {
            let mut command = backend_prefix(backend);
            command.extend(argv);
            output_with_timeout(&command, PROBE_TIMEOUT)
                .ok()
                .filter(|(ok, _)| *ok)
                .map(|(_, stdout)| parse_container_list(backend, &stdout))
        });
        let labelled = crate::sandbox_manage::gc_labelled_list_argv(backend).and_then(|argv| {
            let mut command = backend_prefix(backend);
            command.extend(argv);
            output_with_timeout(&command, PROBE_TIMEOUT)
                .ok()
                .filter(|(ok, _)| *ok)
                .map(|(_, stdout)| parse_container_list(backend, &stdout))
        });
        let plan = crate::sandbox_manage::plan_gc(
            db_worktrees,
            &containers,
            if labelled.is_some() {
                mine.as_deref()
            } else {
                None
            },
            labelled.as_deref(),
        );
        let plan = if labelled.is_some() {
            crate::sandbox_manage::refine_gc_plan(plan, db_worktrees, &mut |name| {
                let mut command = backend_prefix(backend);
                command.extend(crate::sandbox_manage::gc_label_probe_argv(name));
                output_with_timeout(&command, PROBE_TIMEOUT)
                    .ok()
                    .filter(|(ok, _)| *ok)
                    .map(|(_, stdout)| {
                        let mut lines = stdout.lines();
                        (
                            lines.next().unwrap_or_default().to_string(),
                            lines.next().unwrap_or_default().to_string(),
                        )
                    })
            })
        } else {
            plan
        };

        plans.push(GcBackendPlan {
            backend,
            listed: containers,
            remove: plan.remove,
            unverified: plan.unverified,
        });
    }
    let (removed_report, failed_report, unverified_report, swept_vpn_staging) = gc_remove_and_sweep(
        plans,
        listed_any.then_some(listed_names),
        &state_home,
        SystemTime::now(),
        |backend, orphan| {
            let mut rm = backend_prefix(backend);
            rm.extend(["rm".into(), "-f".into(), orphan.to_string()]);
            status_with_timeout(&rm, PROBE_TIMEOUT) == Ok(true)
        },
    );
    if swept_vpn_staging > 0 {
        tracing::debug!(
            target: "thegn::sandbox",
            removed = swept_vpn_staging,
            "swept orphan VPN staging dirs"
        );
    }
    GcReport {
        removed: removed_report,
        failed: failed_report,
        unverified: unverified_report,
    }
}

/// Container names grouped by backend label, as `gc_remove_and_sweep` reports them.
type GcByBackend = Vec<(&'static str, Vec<String>)>;

fn gc_remove_and_sweep(
    plans: Vec<GcBackendPlan>,
    listed_names: Option<std::collections::HashSet<String>>,
    state_home: &std::path::Path,
    now: SystemTime,
    mut rm: impl FnMut(Backend, &str) -> bool,
) -> (GcByBackend, GcByBackend, GcByBackend, usize) {
    let mut removed_report = Vec::new();
    let mut failed_report = Vec::new();
    let mut unverified_report = Vec::new();
    let mut remaining_names = std::collections::HashSet::new();
    let mut removed_names = Vec::new();
    for plan in plans {
        let backend = plan.backend;
        let attempted = plan.remove;
        let removed = remove_gc_orphans(attempted.clone(), |name| rm(backend, name));
        let failed: Vec<String> = attempted
            .into_iter()
            .filter(|name| !removed.contains(name))
            .collect();
        remaining_names.extend(
            plan.listed
                .into_iter()
                .filter(|name| !removed.contains(name)),
        );
        removed_names.extend(removed.iter().cloned());
        if !removed.is_empty() {
            removed_report.push((backend.label(), removed));
        }
        if !failed.is_empty() {
            failed_report.push((backend.label(), failed));
        }
        if !plan.unverified.is_empty() {
            unverified_report.push((backend.label(), plan.unverified));
        }
    }
    let gone_names: Vec<String> = removed_names
        .into_iter()
        .filter(|name| !remaining_names.contains(name))
        .collect();
    let swept = sweep_orphan_vpn_staging_in(
        state_home,
        std::path::Path::new("thegn/vpn"),
        listed_names.as_ref(),
        &gone_names,
        now,
        SECRET_ENV_FILE_MAX_AGE,
    );
    (removed_report, failed_report, unverified_report, swept)
}

/// Which owned resource kinds a prune touches. Default = all three.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PruneKinds {
    pub containers: bool,
    pub images: bool,
    pub volumes: bool,
}

impl PruneKinds {
    /// All three kinds — the default when no per-kind flag is given.
    pub fn all() -> PruneKinds {
        PruneKinds {
            containers: true,
            images: true,
            volumes: true,
        }
    }
}

/// What a prune affected (removed when `execute`, else the would-remove listing).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PruneReport {
    /// Owned + stopped container names.
    pub containers: Vec<String>,
    /// Owned image references.
    pub images: Vec<String>,
    /// Prunable owned volume names.
    pub volumes: Vec<String>,
    /// Persistent-role volumes SKIPPED (named, so the user sees what was kept).
    pub kept_volumes: Vec<String>,
    /// Reclaimable bytes across images + volumes, where the engine reported size.
    pub bytes: u64,
    /// Resources an executing prune tried and FAILED to remove, as
    /// `"<kind> <name>"` (e.g. `"image localhost/thegn/base:abc"`). Never in the
    /// removed lists above: a report only claims removals whose `rm` exited zero.
    pub failed: Vec<String>,
}

impl PruneReport {
    pub fn is_empty(&self) -> bool {
        self.containers.is_empty() && self.images.is_empty() && self.volumes.is_empty()
    }
}

/// Prune thegn-owned, stopped containers and `thegn.managed` images/volumes
/// across the detected docker/podman backends. Owned-only by construction: the
/// removal argv is built from an ownership witness (`sandbox_manage`), so a
/// foreign resource is never targeted; persistent-role volumes are skipped and
/// named. When `execute` is false this only lists candidates (the dry-run /
/// pre-confirm plan); when true it removes each and returns what it removed.
///
/// A resource whose removal fails (an image still used by a container, a volume
/// still mounted, a timed-out engine) is left out of the executed report and
/// its bytes are not counted as reclaimed.
pub fn prune_local(kinds: PruneKinds, execute: bool) -> PruneReport {
    let backends: Vec<Backend> = [Backend::Podman, Backend::PodmanRootful, Backend::Docker]
        .into_iter()
        .filter(|b| available(&Placement::Local, *b) == RuntimeProbe::Present)
        .collect();
    prune_with(
        kinds,
        execute,
        &backends,
        |backend, argv| {
            let a: Vec<&str> = argv.iter().map(String::as_str).collect();
            run_local_output(&backend_prefix(backend), &a)
        },
        |backend, sub| {
            let mut a = backend_prefix(backend);
            a.extend(sub);
            status_with_timeout(&a, PROBE_TIMEOUT) == Ok(true)
        },
    )
}

/// The runtime-agnostic body of [`prune_local`]: `list` runs a listing argv on
/// a backend (stdout, or `None`), `rm` runs a removal sub-argv and reports
/// whether it exited zero. A resource lands in the removed lists (and its size
/// in `bytes`) only when `execute` is false (the plan) or its `rm` succeeded;
/// a failed `rm` is recorded in `failed` instead.
fn prune_with(
    kinds: PruneKinds,
    execute: bool,
    backends: &[Backend],
    list: impl Fn(Backend, &[String]) -> Option<String>,
    rm: impl Fn(Backend, Vec<String>) -> bool,
) -> PruneReport {
    use crate::sandbox_manage as m;
    let mut rep = PruneReport::default();
    // `true` when the resource counts as removed (or, in a plan, removable);
    // a failed or unbuildable removal is recorded in `failed`.
    let attempt =
        |rep: &mut PruneReport, backend: Backend, sub: Option<Vec<String>>, label: String| {
            if !execute {
                return true;
            }
            let ok = sub.is_some_and(|sub| rm(backend, sub));
            if !ok {
                rep.failed.push(label);
            }
            ok
        };
    for &backend in backends {
        // Containers first, so their images/volumes are free to remove next.
        if kinds.containers
            && let Some(argv) = m::mgmt_list_argv(backend)
            && let Some(out) = list(backend, &argv)
        {
            let rows = if backend == Backend::Docker {
                parse_docker_ps(&out)
            } else {
                parse_podman_ps(&out)
            };
            for c in rows.iter().filter(|c| {
                c.ours
                    && !m::container_running(&c.status)
                    && m::container_health(&c.status) != m::Health::Paused
            }) {
                if let Some(owned) = m::OwnedContainer::claim(&c.name) {
                    let sub = m::mgmt_control_argv(backend, m::ControlOp::Remove, &owned);
                    if attempt(&mut rep, backend, sub, format!("container {}", c.name)) {
                        rep.containers.push(c.name.clone());
                    }
                }
            }
        }
        if kinds.images
            && let Some(argv) = m::mgmt_image_list_argv(backend)
            && let Some(out) = list(backend, &argv)
        {
            for img in m::parse_owned_images(&out) {
                let sub = m::mgmt_image_rm_argv(backend, &img);
                if attempt(&mut rep, backend, sub, format!("image {}", img.reference)) {
                    rep.bytes += img.size_bytes.unwrap_or(0);
                    rep.images.push(img.reference);
                }
            }
        }
        if kinds.volumes
            && let Some(argv) = m::mgmt_volume_list_argv(backend)
            && let Some(out) = list(backend, &argv)
        {
            for vol in m::parse_owned_volumes(&out) {
                if vol.is_persistent() {
                    rep.kept_volumes.push(vol.name().to_string());
                    continue;
                }
                let sub = m::mgmt_volume_rm_argv(backend, &vol);
                if attempt(&mut rep, backend, sub, format!("volume {}", vol.name())) {
                    rep.bytes += vol.size_bytes.unwrap_or(0);
                    rep.volumes.push(vol.name().to_string());
                }
            }
        }
    }
    rep
}

#[cfg(test)]
#[path = "sandbox_tests.rs"]
mod tests;
