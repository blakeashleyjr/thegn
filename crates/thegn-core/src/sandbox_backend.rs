//! Backend **selection + availability probing** for a [`Placement`] — the
//! decision layer between `[sandbox]` config and a concrete [`Backend`]. Split
//! out of `sandbox.rs` (god-file ratchet) as a coherent unit: `pick_backend_with`
//! walks the config/chain, `available`/`available_probe` do the memoized
//! per-`(placement, backend)` probe, and `placement_reachable` distinguishes an
//! unreachable remote from one that merely lacks a runtime.
//!
//! The three-state [`RuntimeProbe`] is the crux: a remote SSH probe that fails
//! at the *transport* (ssh exit 255, killed connection) must read as
//! `Unreachable`, NOT `Absent` — otherwise a reachable host with podman
//! installed gets silently degraded to `Backend::None`, which for a remote
//! placement ships a `cd <local-path>` to the wrong machine.

use crate::config::{OnMissing, SandboxConfig};
use crate::placement::{Placement, RuntimeProbe};
use crate::sandbox::{Backend, backend_prefix, output_and_stderr_with_timeout, run_local_output};

/// Whether a resolve may degrade an unusable *explicit* backend into a walk of
/// `backend_chain`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fallthrough {
    /// Walk the chain and end at the host shell. The standalone default, and
    /// what `auto` means in any mode.
    Chain,
    /// Answer only for the backend that was asked for; `None` when it isn't
    /// usable, with no message.
    ///
    /// For a caller that is **already iterating the chain itself** — the spawn
    /// path, which must re-enter per candidate because a backend can also fail
    /// *after* resolution (at `ensure`/`preflight_exec`). Without this the two
    /// expansions compose: each of N candidates re-walks all N entries, so one
    /// pane spawn re-probed every runtime and printed the host-fallback warning
    /// N times. On macOS — where podman, docker and `container` are all commonly
    /// *installed but dormant*, so nothing short-circuits — that was six
    /// identical warnings and a ~1s stall on every spawn.
    Exact,
}

/// `[sandbox] on_missing = "fail"` refused a host-shell fallback after the whole
/// backend chain was tried. Carries the user-facing message; the caller refuses
/// its own pane or command with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxMissing(pub String);

impl std::fmt::Display for SandboxMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SandboxMissing {}

/// Resolve the backend for `placement` from the config/chain. `Ok(Some(b))` is a
/// decision (including `Ok(Some(Backend::None))` = run a bare/host shell); `Ok(None)`
/// means **undecidable because a remote host was unreachable** — the caller must
/// halt with an "unreachable" message rather than degrade to a host shell (which,
/// for a remote placement, would ship a `cd <local-path>` to the wrong machine).
///
/// `Err` means the whole chain was tried, nothing is usable, and
/// `on_missing = "fail"` refuses the host shell.
///
/// Under [`Fallthrough::Exact`], `Ok(None)` additionally means "the requested
/// backend isn't usable" — the caller owns the chain, so it owns the fallback
/// message too.
///
/// The progress stream always closes this resolve: selected backends and
/// reachable host-shell fallbacks emit `PhaseDone`, including an `Exact`-mode
/// `Ok(None)`; an `on_missing = "fail"` refusal and an undecidable remote emit
/// `PhaseFailed`. In the last case a
/// preceding `Connect` phase has usually already closed Resolve in the observer,
/// so the terminal event is typically a no-op there.
pub(crate) fn pick_backend_with(
    cfg: &SandboxConfig,
    placement: &Placement,
    mode: Fallthrough,
) -> Result<Option<Backend>, SandboxMissing> {
    pick_backend_with_notice(cfg, placement, mode, warn_missing)
}

fn pick_backend_with_notice(
    cfg: &SandboxConfig,
    placement: &Placement,
    mode: Fallthrough,
    missing: impl FnMut(&SandboxConfig, &str),
) -> Result<Option<Backend>, SandboxMissing> {
    pick_backend_with_notice_on(cfg, placement, mode, missing, host_os(), available)
}

/// Resolve through the normal backend picker using a supplied availability probe.
/// The injected probe is useful to callers that must compose selection with a
/// separately injected launch preflight.
pub fn pick_backend_with_probe(
    cfg: &SandboxConfig,
    placement: &Placement,
    mode: Fallthrough,
    probe: impl FnMut(&Placement, Backend) -> RuntimeProbe,
) -> Result<Option<Backend>, SandboxMissing> {
    pick_backend_with_notice_on(cfg, placement, mode, warn_missing, host_os(), probe)
}

/// [`pick_backend_with_notice`] with the host OS and the runtime probe injected,
/// so a test can resolve "as a Mac would" and count probes.
fn pick_backend_with_notice_on(
    cfg: &SandboxConfig,
    placement: &Placement,
    mode: Fallthrough,
    mut missing: impl FnMut(&SandboxConfig, &str),
    os: HostOs,
    mut probe: impl FnMut(&Placement, Backend) -> RuntimeProbe,
) -> Result<Option<Backend>, SandboxMissing> {
    let suitable = |b: Backend| backend_suitable_on(b, placement, os);
    let unsuitable_reason = |b: Backend| unsuitable_reason_on(b, placement, os);

    // Open the resolve phase so the splash's "sandbox" step names what the
    // resolver is probing (a wedged runtime probe otherwise freezes an opaque
    // spinner — see `output_with_timeout`'s bounded process-tree supervision. A no-op when no
    // progress sink is installed on this thread (CLI, tests).
    crate::progress::emit(crate::progress::SandboxPhase::Resolve);

    // A remote probe that returned `Unreachable` means we couldn't learn what
    // runtimes exist. If the chain then finds nothing, we must NOT silently pick
    // `Backend::None` for the remote — that ships a bare-shell `cd <local-path>`
    // to a host we never reached. Track it and return `None` (undecidable).
    let mut saw_unreachable = false;

    // Explicit backend: use it if suitable+present; otherwise warn and fall
    // through to the chain. `Auto` falls straight through to the chain. The miss
    // is only ever a warning: `on_missing = "fail"` applies once the whole chain
    // is spent (see `host_fallback`), never before a later entry was tried.
    let result: Result<Option<Backend>, SandboxMissing> = (|| {
        if let Some(explicit) = Backend::from_config(cfg.backend) {
            match explicit {
                Backend::None => return Ok(Some(Backend::None)),
                b => {
                    if suitable(b) {
                        crate::progress::emit(crate::progress::SandboxPhase::ResolveProbe {
                            backend: b.label().to_string(),
                        });
                        match probe(placement, b) {
                            RuntimeProbe::Present => return Ok(Some(b)),
                            RuntimeProbe::Unreachable => saw_unreachable = true,
                            RuntimeProbe::Absent => {}
                        }
                    }
                    // The caller owns the chain in `Exact` mode — answering for
                    // this backend only is the whole point, so don't walk and don't
                    // announce a fallback the caller may not even take.
                    if mode == Fallthrough::Exact {
                        return Ok(None);
                    }
                    missing(
                        cfg,
                        &format!(
                            "sandbox backend '{}' unavailable{}; trying the chain",
                            cfg.backend,
                            if b.is_reserved() {
                                " (reserved: accepted by config but not implemented in this build; set [sandbox] backend to an implemented backend, e.g. \"jobobject\" or a container runtime)"
                            } else if suitable(b) {
                                ""
                            } else {
                                unsuitable_reason(b)
                            }
                        ),
                    );
                }
            }
        }

        for name in &cfg.backend_chain {
            let Some(b) = Backend::parse(name) else {
                continue;
            };
            let is_win_native = b == Backend::WinAppContainer || b == Backend::WinJobObject;
            if b == Backend::None {
                // Don't quietly pick the host-shell terminal for a remote we couldn't
                // reach — surface the unreachable host so the caller halts.
                if !placement.is_local() && saw_unreachable {
                    return Ok(None);
                }
                return host_fallback(
                    cfg,
                    placement,
                    "sandbox: no container backend available",
                    &mut missing,
                    is_win_native,
                );
            }
            if suitable(b) {
                crate::progress::emit(crate::progress::SandboxPhase::ResolveProbe {
                    backend: b.label().to_string(),
                });
                match probe(placement, b) {
                    RuntimeProbe::Present => return Ok(Some(b)),
                    RuntimeProbe::Unreachable => saw_unreachable = true,
                    RuntimeProbe::Absent => {}
                }
            }
        }
        // Chain didn't include "none". A reachable host with no runtime still falls
        // back to the host shell; an unreachable remote stays undecidable.
        if !placement.is_local() && saw_unreachable {
            return Ok(None);
        }
        host_fallback(
            cfg,
            placement,
            "sandbox: no usable backend in chain",
            &mut missing,
            false,
        )
    })();
    match &result {
        Ok(Some(_)) => crate::progress::emit(crate::progress::SandboxPhase::PhaseDone),
        Ok(None) if !placement.is_local() && saw_unreachable => {
            crate::progress::emit(crate::progress::SandboxPhase::PhaseFailed {
                err: format!("{} unreachable", placement.label()),
            });
        }
        Ok(None) => crate::progress::emit(crate::progress::SandboxPhase::PhaseDone),
        Err(e) => {
            crate::progress::emit(crate::progress::SandboxPhase::PhaseFailed { err: e.0.clone() })
        }
    }
    result
}

/// The chain is spent and only a bare host shell is left: refuse it under
/// `on_missing = "fail"`, otherwise announce it (unless `quiet`) and take it.
fn host_fallback(
    cfg: &SandboxConfig,
    placement: &Placement,
    lead: &str,
    missing: &mut impl FnMut(&SandboxConfig, &str),
    quiet: bool,
) -> Result<Option<Backend>, SandboxMissing> {
    if cfg.on_missing == OnMissing::Fail {
        return Err(SandboxMissing(format!(
            "{lead} and [sandbox] on_missing = \"fail\"; refusing to run on the host"
        )));
    }
    if !quiet {
        missing(cfg, &host_fallback_msg(cfg, placement, lead));
    }
    Ok(Some(Backend::None))
}

/// Whether `backend` can even be *considered* for `placement`, before probing
/// whether its runtime is present. Pure so the placement/backend matrix is
/// unit-tested without spawning a probe. Two rules:
///
///  - Native Windows declines OCI runtimes even when Docker/Podman Desktop is
///    installed: their Linux containers live in a WSL2 VM that can't bind-mount
///    the worktree at its real absolute path (git worktree metadata carries host
///    paths), breaking the sandbox contract. WSL as an explicit backend stays
///    eligible.
///  - A host-toolchain backend (bwrap, systemd-nspawn, win-native) is a LOCAL
///    isolation primitive — it wraps argv with host-namespace syscalls, so it
///    only means anything on the box thegn runs on. On a non-local placement
///    (ssh / k8s / provider) the placement ITSELF is the isolation boundary, so a
///    nested bwrap is meaningless — and probing for it over the remote exec
///    channel just answers `Unreachable` and stalls the resolver. Unsuitable, so
///    the chain skips straight past it to an in-placement runtime or a bare shell.
pub(crate) fn backend_suitable(b: Backend, placement: &Placement) -> bool {
    backend_suitable_on(b, placement, host_os())
}

/// The OS a backend is being considered for, as a value rather than a `cfg!` —
/// so the Linux, macOS and Windows arms are all unit-testable from one host, the
/// same idiom `thegn_svc::ipc::IpcEndpoint::classify(path, windows)` uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostOs {
    Linux,
    MacOs,
    Windows,
    Other,
}

impl HostOs {
    /// The name to use when telling a user which OS a decision was made for.
    pub fn as_str(self) -> &'static str {
        match self {
            HostOs::Linux => "Linux",
            HostOs::MacOs => "macOS",
            HostOs::Windows => "Windows",
            HostOs::Other => "this OS",
        }
    }
}

/// Why `b` is unsuitable for `placement` on `os`, phrased as a suffix for
/// "sandbox backend '…' unavailable{…}". Pure, so every platform arm is testable
/// on a single host.
fn unsuitable_reason_on(b: Backend, placement: &Placement, os: HostOs) -> &'static str {
    if os == HostOs::Windows && placement.is_local() && b.is_oci() && b != Backend::Wsl {
        " on native Windows (Linux containers can't bind-mount the worktree \
         at its real path — use WSL2 for container sandboxes)"
    } else if b.is_host_toolchain() && !placement.is_local() {
        " on a non-local placement (a host-toolchain backend can't nest inside \
         ssh/k8s/provider — the placement is already the isolation boundary)"
    } else if placement.is_local() && !backend_runs_on(b, os) {
        // The OS gate. Without naming it, a Mac reported bwrap as unavailable
        // "for this image mode", which sends the reader looking for a config
        // problem that doesn't exist.
        match os {
            HostOs::MacOs => " on macOS",
            HostOs::Linux => " on Linux",
            HostOs::Windows => " on Windows",
            HostOs::Other => " on this OS",
        }
    } else {
        " for this image mode"
    }
}

/// The OS this binary was built for.
pub const fn host_os() -> HostOs {
    if cfg!(target_os = "linux") {
        HostOs::Linux
    } else if cfg!(target_os = "macos") {
        HostOs::MacOs
    } else if cfg!(windows) {
        HostOs::Windows
    } else {
        HostOs::Other
    }
}

/// Whether `b` can run on `os` **at all**, independent of whether its runtime is
/// installed. Purely a property of the backend and the OS.
///
/// This is what stops the resolver spending probes on the impossible: without it
/// a macOS box walks `bwrap` (a Linux namespace tool) and `jobobject` (a Windows
/// API) on every pane spawn, and a Linux box walks `apple` and `wsl`. Each miss
/// is a real syscall/exec, and — because a local `Absent` was only cached for 30s
/// — it was paid again every half minute for the life of the session.
pub(crate) fn backend_runs_on(b: Backend, os: HostOs) -> bool {
    match b {
        // The host itself: no OS opinion at all.
        Backend::None => true,
        // Linux-container runtimes. Portable across Linux and macOS, where thegn
        // drives the CLI directly (macOS via the runtime's own Linux VM), but
        // deliberately NOT claimed on Windows: thegn does not drive
        // podman-machine / Docker Desktop's WSL2 VM, and that Linux guest can't
        // bind the worktree at its real Windows path anyway — `wsl` is the
        // supported route there. A driven-and-verified podman-machine-on-Windows
        // backend is a plausible future addition; until something actually
        // implements and verifies it, the row under-promises rather than
        // declaring a cell nothing enforces (same doctrine as smolmachines).
        Backend::Podman | Backend::Docker | Backend::Smol => os != HostOs::Windows,
        // `sudo -n podman` needs a host root-owned podman. On macOS podman runs
        // rootless inside a Linux VM (`podman machine`), so there is no host root
        // daemon to sudo into: not a candidate there (and Windows, per the above).
        // Linux-only, so BSD/other hosts lose it too.
        Backend::PodmanRootful => os == HostOs::Linux,
        // Linux host-namespace primitives.
        Backend::Bwrap | Backend::Systemd => os == HostOs::Linux,
        // Apple's `container` is macOS-native (its per-container Linux VM is what
        // earns `IsolationClass::GuestKernel`). Gating here rather than in the
        // probe also stops a Linux box that ships some unrelated `container`
        // executable from matching a bare PATH probe.
        Backend::Apple => os == HostOs::MacOs,
        // Windows-native.
        Backend::Wsl | Backend::WinAppContainer | Backend::WinJobObject => os == HostOs::Windows,
    }
}

/// [`backend_suitable`] with the OS explicit — pure, so every platform arm is
/// covered by tests on a single host.
pub(crate) fn backend_suitable_on(b: Backend, placement: &Placement, os: HostOs) -> bool {
    // A backend that can't run on this OS is never a candidate, local or remote…
    // except across a placement boundary: a remote host may be a different OS
    // entirely, so only gate the OS for LOCAL placements.
    if placement.is_local() && !backend_runs_on(b, os) {
        return false;
    }
    // Native Windows declines OCI for LOCAL placements only: a Linux container
    // can't see the worktree at its real path. A remote host has no such limit.
    if placement.is_local() && os == HostOs::Windows && b.is_oci() && b != Backend::Wsl {
        return false;
    }
    match b {
        Backend::None => true,
        _ if b.is_oci() => true,
        _ if b.is_host_toolchain() => placement.is_local(),
        _ => false,
    }
}

/// "…; running on the host", plus the actionable part when a runtime is sitting
/// right there but stopped.
///
/// Falling back to the host silently downgrades the security boundary, and the
/// most common reason is a service the user already has installed and could
/// start in one command. Saying only "no container backend available" sends
/// someone off to install software they have — so name the stopped ones.
fn host_fallback_msg(cfg: &SandboxConfig, placement: &Placement, lead: &str) -> String {
    let down: Vec<&'static str> = cfg
        .backend_chain
        .iter()
        .filter_map(|n| Backend::parse(n))
        .filter(|b| *b != Backend::None && backend_suitable(*b, placement))
        // PATH presence is local evidence only. An unsuccessful runtime probe
        // does not distinguish a stopped service from permissions or failure.
        .filter(|b| {
            placement.is_local()
                && backend_installed_locally(*b)
                && available(placement, *b) != RuntimeProbe::Present
        })
        .map(|b| b.label())
        .collect();
    if down.is_empty() {
        return format!("{lead}; running on the host (no kernel boundary)");
    }
    let subject = down.join(", ");
    format!(
        "{lead}; running on the host (no kernel boundary). {subject} installed but \
         unavailable — check runtime health and access with `thegn doctor`"
    )
}

/// Announce, **once**, that a resolution walked its whole chain and landed on a
/// bare host shell — the message the private `pick_backend_with` emits for
/// itself under
/// [`Fallthrough::Chain`], exposed for the caller that drives the chain under
/// [`Fallthrough::Exact`] and therefore has to say it at the right moment
/// (after the last candidate, not once per candidate).
///
/// Only warns. The caller must apply `[sandbox] on_missing = "fail"` (refuse its
/// own pane or command) *before* calling this. Names any installed-but-stopped
/// runtime so the reader isn't sent off to install software they already have.
pub fn host_fallback_notice(cfg: &SandboxConfig, placement: &Placement) {
    warn_missing(
        cfg,
        &host_fallback_msg(cfg, placement, "sandbox: no container backend available"),
    );
}

/// The default notice sink. Never exits: `fail` is an [`SandboxMissing`] error
/// from the picker, and "prompt" is treated as "warn" (the picker layer can
/// offer choices).
fn warn_missing(_cfg: &SandboxConfig, what: &str) {
    crate::msg::warn(what);
}

/// Did `placement`'s control transport reach the host while probing the
/// explicit backend and configured chain? A local placement is always
/// reachable; a remote one is reachable if any suitable-backend probe returned
/// a definite `Present`/`Absent` (not `Unreachable`). A placement that probed
/// nothing is treated as reachable — absence of evidence isn't "down". Rides
/// the probe cache, so it's cheap once resolution has already probed. Used to
/// choose "host unreachable" vs "no runtime" in a `SandboxHalt` message.
pub fn placement_reachable(
    placement: &Placement,
    explicit_backend: Option<Backend>,
    chain: &[String],
) -> bool {
    placement_reachable_with(placement, explicit_backend, chain, available)
}

fn placement_reachable_with(
    placement: &Placement,
    explicit_backend: Option<Backend>,
    chain: &[String],
    mut probe: impl FnMut(&Placement, Backend) -> RuntimeProbe,
) -> bool {
    if placement.is_local() {
        return true;
    }
    let mut probed_any = false;
    for b in explicit_backend
        .into_iter()
        .chain(chain.iter().filter_map(|n| Backend::parse(n)))
        // Same suitability gate as `pick_backend_with`: never probe a host-toolchain
        // backend (bwrap, …) over a non-local transport — it can't run there, so
        // its `Unreachable` answer is noise that would both mislabel reachability
        // and re-incur the very remote probe the picker now skips.
        .filter(|b| *b != Backend::None && backend_suitable(*b, placement))
    {
        probed_any = true;
        if probe(placement, b) != RuntimeProbe::Unreachable {
            return true;
        }
    }
    !probed_any
}

thread_local! {
    /// Per-resolution-pass probe memo (see [`probe_pass_guard`]). `Some` only
    /// while a pass guard is live; keyed like the global cache.
    static PASS_MEMO: std::cell::RefCell<Option<std::collections::HashMap<(String, Backend), RuntimeProbe>>> =
        const { std::cell::RefCell::new(None) };
    static PASS_EPOCH: std::cell::Cell<i64> = const { std::cell::Cell::new(i64::MIN) };
}

static OBSERVED_RECHECK_EPOCH: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// Publish an epoch read from the shared state database before backend use.
/// A pass on another worker clears its thread-local memo at its next probe.
pub fn observe_recheck_epoch(epoch: i64) -> bool {
    let previous = OBSERVED_RECHECK_EPOCH.fetch_max(epoch, std::sync::atomic::Ordering::AcqRel);
    if previous < epoch {
        clear_probe_cache();
        true
    } else {
        sync_pass_epoch();
        false
    }
}

fn sync_pass_epoch() {
    let epoch = OBSERVED_RECHECK_EPOCH.load(std::sync::atomic::Ordering::Acquire);
    PASS_EPOCH.with(|seen| {
        if seen.get() != epoch {
            PASS_MEMO.with(|memo| {
                if let Some(entries) = memo.borrow_mut().as_mut() {
                    entries.clear();
                }
            });
            seen.set(epoch);
        }
    });
}

fn memo_epoch_is(epoch: i64) -> bool {
    OBSERVED_RECHECK_EPOCH.load(std::sync::atomic::Ordering::Acquire) == epoch
}

/// The latest shared recheck epoch observed by this process.
pub fn observed_recheck_epoch() -> i64 {
    OBSERVED_RECHECK_EPOCH.load(std::sync::atomic::Ordering::Acquire)
}

/// Scope a **probe pass**: while the returned guard is alive, `available`
/// memoizes *every* result — **including `Unreachable`** — on the current thread,
/// so an already-unreachable placement is probed once per `(placement, backend)`
/// rather than re-probed for every candidate the resolver walks. That storm is
/// the multiplier behind a hung-transport stall: N candidates × M chain backends,
/// each independently re-probing because the global cache (rightly) refuses to
/// persist `Unreachable`. The memo lives only for the pass — thread-local,
/// dropped with the guard — so the "never strand a host across sessions" rule is
/// intact: the next open starts with an empty pass and re-probes. Nesting is
/// safe; only the outermost guard installs and clears the memo.
#[must_use]
pub fn probe_pass_guard() -> ProbePass {
    sync_pass_epoch();
    let outermost = PASS_MEMO.with(|m| {
        let mut slot = m.borrow_mut();
        if slot.is_none() {
            *slot = Some(std::collections::HashMap::new());
            true
        } else {
            false
        }
    });
    ProbePass { outermost }
}

/// RAII guard for a [`probe_pass_guard`] scope. Clears the pass memo on drop
/// (only if it installed one), so an early return or a panic can't leak a stale
/// `Unreachable` into a later pass.
pub struct ProbePass {
    outermost: bool,
}

impl Drop for ProbePass {
    fn drop(&mut self) {
        if self.outermost {
            PASS_MEMO.with(|m| *m.borrow_mut() = None);
        }
    }
}

type AvailCache = std::sync::Mutex<
    std::collections::HashMap<(String, Backend), (RuntimeProbe, std::time::Instant)>,
>;

/// The process-wide probe memo. Module-level (rather than a static inside
/// `available`) so [`clear_probe_cache`] can reach it.
fn avail_cache() -> &'static std::sync::OnceLock<AvailCache> {
    static CACHE: std::sync::OnceLock<AvailCache> = std::sync::OnceLock::new();
    &CACHE
}

/// Drop every memoized probe result, so the next `available` re-asks the OS.
///
/// The counterpart to caching a local `Absent` forever: that is right for a
/// running process making a selection, and wrong the moment a user goes and
/// starts the runtime we told them to start. Any surface offering a "re-check"
/// must call this first, or it will cheerfully re-render the stale answer it
/// just told the user to fix.
pub fn clear_probe_cache() {
    if let Some(cache) = avail_cache().get() {
        cache.lock().unwrap().clear();
    }
    PASS_MEMO.with(|m| {
        if let Some(map) = m.borrow_mut().as_mut() {
            map.clear();
        }
    });
    PASS_EPOCH.with(|seen| {
        seen.set(OBSERVED_RECHECK_EPOCH.load(std::sync::atomic::Ordering::Acquire));
    });
    crate::sandbox_userns::clear_status_cache();
}

/// Forget one backend's availability answer after a launch-time failure proves
/// that the selected runtime is no longer usable.
pub fn invalidate_probe(placement: &Placement, backend: Backend) {
    let key = (format!("{placement:?}"), backend);
    if let Some(cache) = avail_cache().get() {
        cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&key);
    }
    PASS_MEMO.with(|memo| {
        if let Some(entries) = memo.borrow_mut().as_mut() {
            entries.remove(&key);
        }
    });
    if backend == Backend::Bwrap {
        crate::sandbox_userns::clear_status_cache();
    }
}

/// Re-probe one backend immediately before launch.
pub fn recheck_available(placement: &Placement, backend: Backend) -> RuntimeProbe {
    sync_pass_epoch();
    let key = (format!("{placement:?}"), backend);
    let cache =
        avail_cache().get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    invalidate_probe(placement, backend);
    recheck_available_with(cache, &key, || available_probe(placement, backend))
}

fn recheck_available_with(
    cache: &AvailCache,
    key: &(String, Backend),
    probe: impl FnOnce() -> RuntimeProbe,
) -> RuntimeProbe {
    let epoch = OBSERVED_RECHECK_EPOCH.load(std::sync::atomic::Ordering::Acquire);
    // The probe must not go through `available`: its memo can otherwise return a
    // stale answer, and a concurrent `available` can refill the entry between a
    // clear and that lookup. Do not retain a failed result for launch preflight.
    cache.lock().unwrap().remove(key);
    let result = probe();
    if result == RuntimeProbe::Present {
        let mut cache = cache.lock().unwrap();
        if memo_epoch_is(epoch) {
            cache.insert(key.clone(), (result, std::time::Instant::now()));
        }
    } else {
        // A concurrent normal availability lookup may have repopulated the old
        // answer while the uncached subprocess was running. A confirmed failure
        // always wins for this backend.
        let mut cache = cache.lock().unwrap();
        if memo_epoch_is(epoch) {
            cache.remove(key);
        }
    }
    PASS_MEMO.with(|memo| {
        if let Some(entries) = memo.borrow_mut().as_mut() {
            entries.remove(key);
        }
    });
    result
}

/// Result of checking the selected backend's actual launch prerequisite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchProbe {
    Present,
    Unavailable(String),
    Indeterminate(String),
}

/// Probe the backend and daemon target represented by this resolved spec.
pub fn preflight_launch(spec: &crate::sandbox::SandboxSpec) -> LaunchProbe {
    if spec.backend.is_oci() {
        let argv = oci_preflight_argv(spec);
        let result = output_and_stderr_with_timeout(&argv, crate::sandbox::PROBE_TIMEOUT);
        return oci_launch_probe_result(result.ok());
    }
    if spec.backend == Backend::Bwrap {
        return match crate::sandbox_userns::launch_status(
            spec.network.resolved() == crate::config::Network::None,
        ) {
            crate::sandbox_userns::UsernsStatus::Available
            | crate::sandbox_userns::UsernsStatus::SetuidBwrap => LaunchProbe::Present,
            crate::sandbox_userns::UsernsStatus::Unknown(reason) => {
                LaunchProbe::Indeterminate(reason)
            }
            status => LaunchProbe::Unavailable(format!("namespace creation is denied: {status:?}")),
        };
    }
    LaunchProbe::Present
}

fn oci_preflight_argv(spec: &crate::sandbox::SandboxSpec) -> Vec<String> {
    let mut argv = crate::sandbox::oci_prefix(spec);
    argv.push("version".to_string());
    argv
}

fn oci_launch_probe_result(result: Option<(bool, String, String)>) -> LaunchProbe {
    match result {
        Some((true, _, _)) => LaunchProbe::Present,
        Some((false, _, stderr)) => LaunchProbe::Unavailable(if stderr.trim().is_empty() {
            "configured OCI daemon did not answer the version probe".into()
        } else {
            stderr
        }),
        None => LaunchProbe::Indeterminate("OCI daemon probe could not start or timed out".into()),
    }
}

fn pass_memo_get(key: &(String, Backend)) -> Option<RuntimeProbe> {
    PASS_MEMO.with(|m| m.borrow().as_ref().and_then(|map| map.get(key).copied()))
}

fn pass_memo_put(key: &(String, Backend), v: RuntimeProbe) {
    PASS_MEMO.with(|m| {
        if let Some(map) = m.borrow_mut().as_mut() {
            map.insert(key.clone(), v);
        }
    });
}

/// Three-state availability of `backend`'s runtime in this placement (locally on
/// PATH, or probed through the placement's control primitive: ssh / kubectl exec
/// / provider). `Unreachable` (remote transport failed) is distinct from `Absent`
/// so a reachable remote is never silently degraded to `Backend::None`.
///
/// **Memoized** (D3): probe once per `(placement, backend)`; cache `Present`
/// permanently, `Absent` only 30s (a permanent `false` stranded a remote host),
/// and **never** cache `Unreachable` globally — a transient blip must not strand
/// the host across sessions. Within a single [`probe_pass_guard`] scope, though,
/// even `Unreachable` is memoized so one wedged transport isn't re-probed for
/// every candidate in the pass.
pub(crate) fn available(placement: &Placement, backend: Backend) -> RuntimeProbe {
    sync_pass_epoch();
    let epoch = OBSERVED_RECHECK_EPOCH.load(std::sync::atomic::Ordering::Acquire);
    let cache =
        avail_cache().get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let key = (format!("{placement:?}"), backend);
    // Pass memo first: freshest within a resolve pass, and the only place an
    // `Unreachable` is remembered (dedupes the per-candidate probe storm).
    if let Some(v) = pass_memo_get(&key) {
        if memo_epoch_is(epoch) {
            return v;
        }
        sync_pass_epoch();
    }
    if let Some(&(v, at)) = cache.lock().unwrap().get(&key)
        && cache_is_fresh(v, at, placement.is_local(), backend)
    {
        if memo_epoch_is(epoch) {
            pass_memo_put(&key, v);
            return v;
        }
        sync_pass_epoch();
    }
    // A remote probe rides ssh: retry an `Unreachable` answer through a short
    // backoff before believing it — a one-off transport flap must not abort a
    // provisioning run with "runtime not detected" (the false-negative bug).
    let v = if placement.is_local() {
        available_probe(placement, backend)
    } else {
        use crate::progress::{SandboxPhase, emit};
        emit(SandboxPhase::Connect {
            host: placement.label(),
        });
        let policy = crate::retry::ReconnectPolicy::probe();
        let mut attempt: u32 = 0;
        let v = probe_with_retry(&policy, &mut std::thread::sleep, &mut || {
            attempt += 1;
            if attempt > 1 {
                emit(SandboxPhase::ConnectRetry {
                    attempt,
                    max: policy.max_attempts,
                });
            }
            available_probe(placement, backend)
        });
        if v == RuntimeProbe::Unreachable {
            emit(SandboxPhase::PhaseFailed {
                err: format!("{} unreachable", placement.label()),
            });
        } else {
            emit(SandboxPhase::PhaseDone);
        }
        v
    };
    if avail_cacheable(v) {
        let mut cache = cache.lock().unwrap();
        if memo_epoch_is(epoch) {
            cache.insert(key.clone(), (v, std::time::Instant::now()));
        }
    }
    // Always record in the pass memo (incl. `Unreachable`) so this pass doesn't
    // re-probe the same (placement, backend). No-op when no pass is active.
    if memo_epoch_is(epoch) {
        pass_memo_put(&key, v);
    }
    v
}

/// How long a local `Absent` is trusted by the ambient container listing before
/// it is re-probed. `cache_is_fresh` caches a local `Absent` forever (right for
/// backend selection), but a user who starts podman/docker after launch must
/// see their containers appear; the listing only runs while a surface that
/// shows it is visible, so this re-probe costs nothing when nothing is shown.
pub(crate) const LISTING_ABSENT_REPROBE: std::time::Duration = std::time::Duration::from_secs(60);

/// Pure policy: may the listing reuse a cached answer of this `age`?
fn listing_cache_usable(v: RuntimeProbe, age: std::time::Duration) -> bool {
    match v {
        RuntimeProbe::Present => true,
        RuntimeProbe::Absent => age < LISTING_ABSENT_REPROBE,
        RuntimeProbe::Unreachable => false,
    }
}

/// Availability of a local `backend` for the ambient container listing. Probes
/// once on a cold miss (and again once an `Absent` is older than
/// [`LISTING_ABSENT_REPROBE`]), then answers from the shared memo. Callers must
/// only reach this while the listing is demanded, so an idle TUI never probes.
pub(crate) fn available_for_listing(backend: Backend) -> RuntimeProbe {
    let cache =
        avail_cache().get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    listing_availability(cache, backend, || {
        available_probe(&Placement::Local, backend)
    })
}

fn listing_availability(
    cache: &AvailCache,
    backend: Backend,
    probe: impl FnOnce() -> RuntimeProbe,
) -> RuntimeProbe {
    listing_availability_with_epoch(cache, backend, probe, observed_recheck_epoch)
}

/// `listing_availability` with the recheck-epoch source injected, so the
/// epoch guard is testable without touching the process-wide epoch.
fn listing_availability_with_epoch(
    cache: &AvailCache,
    backend: Backend,
    probe: impl FnOnce() -> RuntimeProbe,
    current_epoch: impl Fn() -> i64,
) -> RuntimeProbe {
    let key = (format!("{:?}", Placement::Local), backend);
    if let Some(&(v, at)) = cache.lock().unwrap().get(&key)
        && listing_cache_usable(v, at.elapsed())
    {
        return v;
    }
    let epoch = current_epoch();
    let v = probe();
    if avail_cacheable(v) {
        let mut cache = cache.lock().unwrap();
        // Like `available`: a recheck that cleared the cache while this probe
        // ran must not be undone by its pre-recheck answer. A local `Absent`
        // stored here is fresh forever for selection (`cache_is_fresh`).
        if current_epoch() == epoch {
            cache.insert(key, (v, std::time::Instant::now()));
        }
    }
    v
}

/// Retry an `Unreachable` probe per the policy before accepting it; a definite
/// `Present`/`Absent` returns immediately. Pure loop over injected closures —
/// the sleep is the only side effect (unit-tested with a recording sleeper).
fn probe_with_retry(
    policy: &crate::retry::ReconnectPolicy,
    sleep: &mut dyn FnMut(std::time::Duration),
    probe: &mut dyn FnMut() -> RuntimeProbe,
) -> RuntimeProbe {
    let mut attempt: u32 = 1;
    loop {
        let v = probe();
        if v != RuntimeProbe::Unreachable || attempt >= policy.max_attempts {
            return v;
        }
        let Some(delay) = policy.backoff(attempt) else {
            return v;
        };
        sleep(delay);
        attempt += 1;
    }
}

/// Cache policy for a memoized probe result: `Present` is stored forever,
/// `Absent` is honored for 30s, `Unreachable` is never stored. Pure — unit-tested.
fn avail_cacheable(v: RuntimeProbe) -> bool {
    !matches!(v, RuntimeProbe::Unreachable)
}

/// Is a cached `(result, stamped_at)` still usable? `Present` never expires;
/// `Unreachable` is never cached so it can't appear. `Absent` depends on where:
///
/// - **remote** — expires after 30s. That window is load-bearing: caching a
///   remote `Absent` forever once stranded a host that was only briefly down, so
///   a remote must always get another chance.
/// - **local** — normally never expires. Nothing that makes a local backend absent (the
///   wrong OS, no binary on PATH, a stopped daemon) resolves itself mid-session
///   without the user acting, and re-asking cost a fresh subprocess every 30
///   seconds for the life of the process — the "it fails over and over" half of
///   the broken-first-run report. A user who *does* start their runtime gets the
///   new answer from the explicit re-probe in the support report, not from a
///   timer. Bwrap is the exception: AppArmor/userns policy can change externally,
///   so a negative proof expires after 30 seconds.
fn cache_is_fresh(v: RuntimeProbe, at: std::time::Instant, local: bool, backend: Backend) -> bool {
    match v {
        RuntimeProbe::Present => true,
        RuntimeProbe::Absent => {
            (local && backend != Backend::Bwrap)
                || at.elapsed() < std::time::Duration::from_secs(30)
        }
        RuntimeProbe::Unreachable => false,
    }
}

/// The uncached availability probe (subprocess / PATH / remote). See `available`.
fn available_probe(placement: &Placement, backend: Backend) -> RuntimeProbe {
    let from_bool = |b: bool| {
        if b {
            RuntimeProbe::Present
        } else {
            RuntimeProbe::Absent
        }
    };
    // A reserved kind (smol, wsl, AppContainer — THE-802) has no runtime
    // behind it: unavailable regardless of OS or placement. No parser yields a
    // reserved `Backend`, so this is defence in depth for direct constructors.
    if backend.is_reserved() {
        return RuntimeProbe::Absent;
    }
    if backend == Backend::Bwrap && placement.is_local() {
        return bwrap_runtime_probe(crate::sandbox_userns::status());
    }
    if backend == Backend::Systemd && placement.is_local() {
        return systemd_runtime_probe();
    }
    // Job Objects are OS APIs, not binaries on PATH — their presence is the OS
    // itself, so answer from the platform (never a PATH probe).
    if backend == Backend::WinJobObject {
        return if placement.is_local() {
            from_bool(cfg!(windows))
        } else {
            RuntimeProbe::Absent
        };
    }

    // LOCAL: a runtime with a daemon/service is only "present" if that service
    // answers. See `sandbox::liveness_argv` for why PATH presence is not enough
    // (a stopped dockerd and an unstarted Apple `container` both pass a PATH
    // probe, get selected, and then fail every pane).
    //
    // Backends with no liveness verb and local namespace runtimes are handled by
    // the dedicated probes above. Local bwrap is handled by its namespace proof.
    //
    // Deliberately NOT applied to remote placements: `probe_runtime` there is a
    // single bounded round-trip over ssh whose three-state answer distinguishes
    // Unreachable from Absent, and running a second remote command per backend
    // would multiply the very probe storm `probe_pass_guard` exists to damp.
    if placement.is_local()
        && let Some(args) = crate::sandbox::liveness_argv(backend)
    {
        return from_bool(run_local_output(&backend_prefix(backend), &args).is_some());
    }

    placement.probe_runtime(backend.binary())
}

fn bwrap_runtime_probe(status: crate::sandbox_userns::UsernsStatus) -> RuntimeProbe {
    // A setuid bwrap works without unprivileged user namespaces, so a
    // successful probe through it is as usable as the plain one.
    if matches!(
        status,
        crate::sandbox_userns::UsernsStatus::Available
            | crate::sandbox_userns::UsernsStatus::SetuidBwrap
    ) {
        RuntimeProbe::Present
    } else {
        RuntimeProbe::Absent
    }
}

/// Prove that `systemd-run --user` can launch a transient pty service, the mode
/// used by the Systemd backend, rather than relying on an invalid scope probe.
fn systemd_runtime_probe() -> RuntimeProbe {
    systemd_runtime_probe_with("systemd-run")
}

fn systemd_runtime_probe_with(binary: &str) -> RuntimeProbe {
    let argv = systemd_probe_argv(binary);
    let result = output_and_stderr_with_timeout(&argv, crate::sandbox::PROBE_TIMEOUT)
        .ok()
        .map(|(success, _, stderr)| (success, stderr));
    systemd_probe_result(result)
}

/// Return captured evidence from a fresh bounded user-service probe when it
/// failed. Presentation uses this to distinguish a missing user manager from
/// an executable, spawn, or timeout failure.
pub fn systemd_probe_failure_evidence() -> Option<String> {
    let argv = systemd_probe_argv("systemd-run");
    match output_and_stderr_with_timeout(&argv, crate::sandbox::PROBE_TIMEOUT) {
        Ok((false, _, stderr)) if !stderr.trim().is_empty() => Some(stderr),
        _ => None,
    }
}

fn systemd_probe_argv(binary: &str) -> Vec<String> {
    vec![
        binary.to_string(),
        "--user".to_string(),
        "--pty".to_string(),
        "--quiet".to_string(),
        "--collect".to_string(),
        "--wait".to_string(),
        "--".to_string(),
        "/bin/true".to_string(),
    ]
}

/// Convert one bounded `systemd-run --user` probe into backend availability.
/// Kept pure so real systemd error text is covered without a user manager.
fn systemd_probe_result(result: Option<(bool, String)>) -> RuntimeProbe {
    match result {
        Some((true, _)) => RuntimeProbe::Present,
        Some((false, _)) | None => RuntimeProbe::Absent,
    }
}

/// Is `backend`'s client binary on PATH, ignoring whether its service is up?
///
/// Only the support report needs this: selection folds installed-but-down into
/// `Absent` (the chain wants one bit — usable or not), while a human staring at
/// `thegn doctor` needs "installed, not running" separated from "not installed",
/// because those have completely different remedies.
pub fn backend_installed_locally(backend: Backend) -> bool {
    crate::util::have(backend.binary())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_backend_probe_counts_for_remote_reachability() {
        use crate::placement::{SshPlacement, TransportKind};

        let placement = Placement::Ssh(SshPlacement::plain(
            "build-host-1".into(),
            22,
            true,
            TransportKind::Ssh,
        ));
        let chain = vec!["bwrap".into(), "host".into()];
        let mut probed = Vec::new();
        let reachable =
            placement_reachable_with(&placement, Some(Backend::Podman), &chain, |_, backend| {
                probed.push(backend);
                RuntimeProbe::Unreachable
            });

        assert!(
            !reachable,
            "an unreachable explicit probe must remain a halt"
        );
        assert_eq!(probed, vec![Backend::Podman]);
    }

    fn empty_cache() -> AvailCache {
        std::sync::Mutex::new(std::collections::HashMap::new())
    }

    #[test]
    fn launch_recheck_bypasses_stale_present_and_preserves_other_cache_entries() {
        let cache = empty_cache();
        let key = (format!("{:?}", Placement::Local), Backend::Docker);
        let unrelated = (format!("{:?}", Placement::Local), Backend::Podman);
        {
            let mut entries = cache.lock().unwrap();
            entries.insert(
                key.clone(),
                (RuntimeProbe::Present, std::time::Instant::now()),
            );
            entries.insert(
                unrelated.clone(),
                (RuntimeProbe::Present, std::time::Instant::now()),
            );
        }

        assert_eq!(
            recheck_available_with(&cache, &key, || RuntimeProbe::Absent),
            RuntimeProbe::Absent
        );
        {
            let entries = cache.lock().unwrap();
            assert!(!entries.contains_key(&key));
            assert!(entries.contains_key(&unrelated));
        }

        assert_eq!(
            recheck_available_with(&cache, &key, || RuntimeProbe::Present),
            RuntimeProbe::Present
        );
        assert_eq!(
            cache.lock().unwrap().get(&key).map(|(probe, _)| *probe),
            Some(RuntimeProbe::Present)
        );
        assert!(cache.lock().unwrap().contains_key(&unrelated));
    }

    #[test]
    fn oci_launch_probe_uses_the_specified_daemon_and_preserves_indeterminate_results() {
        let local = crate::sandbox::SandboxSpec {
            backend: Backend::Docker,
            ..Default::default()
        };
        let configured = crate::sandbox::SandboxSpec {
            oci_host: Some("tcp://example-host:2376".into()),
            ..local.clone()
        };
        assert_eq!(
            oci_preflight_argv(&local),
            vec![Backend::Docker.binary().to_string(), "version".to_string()]
        );
        assert_eq!(
            oci_preflight_argv(&configured),
            vec![
                Backend::Docker.binary().to_string(),
                "-H".to_string(),
                "tcp://example-host:2376".to_string(),
                "version".to_string()
            ]
        );
        assert!(matches!(
            oci_launch_probe_result(None),
            LaunchProbe::Indeterminate(_)
        ));
        assert!(matches!(
            oci_launch_probe_result(Some((false, String::new(), "daemon stopped".into()))),
            LaunchProbe::Unavailable(_)
        ));
    }

    #[test]
    fn appcontainer_probe_is_absent_everywhere() {
        assert_eq!(
            available_probe(&Placement::Local, Backend::WinAppContainer),
            RuntimeProbe::Absent
        );
        assert_eq!(
            available_probe(&Placement::Local, Backend::WinJobObject),
            if cfg!(windows) {
                RuntimeProbe::Present
            } else {
                RuntimeProbe::Absent
            }
        );
    }

    #[test]
    fn unusable_bwrap_is_absent() {
        assert_eq!(
            bwrap_runtime_probe(crate::sandbox_userns::UsernsStatus::Denied(
                crate::sandbox_userns::BwrapFailure::NoPermissionNs,
            )),
            RuntimeProbe::Absent
        );
        assert_eq!(
            bwrap_runtime_probe(crate::sandbox_userns::UsernsStatus::Available),
            RuntimeProbe::Present
        );
        assert_eq!(
            bwrap_runtime_probe(crate::sandbox_userns::UsernsStatus::SetuidBwrap),
            RuntimeProbe::Present
        );
    }

    #[test]
    fn systemd_user_scope_errors_make_backend_unavailable() {
        for stderr in [
            "Failed to connect to bus: No medium found",
            "Failed to start transient scope unit: Unit user@1000.service not found",
        ] {
            assert_eq!(
                systemd_probe_result(Some((false, stderr.into()))),
                RuntimeProbe::Absent,
                "{stderr}"
            );
        }
        assert_eq!(
            systemd_probe_result(Some((true, String::new()))),
            RuntimeProbe::Present
        );
        assert_eq!(systemd_probe_result(None), RuntimeProbe::Absent);
    }

    #[test]
    fn systemd_probe_uses_the_pty_service_launch_mode() {
        let argv = systemd_probe_argv("fake-systemd-run");
        assert_eq!(
            argv,
            [
                "fake-systemd-run",
                "--user",
                "--pty",
                "--quiet",
                "--collect",
                "--wait",
                "--",
                "/bin/true",
            ]
        );
        assert!(!argv.iter().any(|arg| arg == "--scope"));
    }

    #[cfg(unix)]
    #[test]
    fn systemd_probe_executes_a_shim_that_checks_the_launch_arguments() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("systemd-run");
        std::fs::write(
            &shim,
            "#!/bin/sh\n[ \"$1\" = --user ] && [ \"$2\" = --pty ] && [ \"$3\" = --quiet ] && [ \"$4\" = --collect ] && [ \"$5\" = --wait ] && [ \"$6\" = -- ] && [ \"$7\" = /bin/true ]\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&shim).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&shim, permissions).unwrap();

        assert_eq!(
            systemd_runtime_probe_with(shim.to_str().unwrap()),
            RuntimeProbe::Present
        );
    }

    #[test]
    fn listing_cold_cache_probes_once_then_reuses_present() {
        let cache = empty_cache();
        let mut probes = 0;
        for _ in 0..3 {
            let v = listing_availability(&cache, Backend::Docker, || {
                probes += 1;
                RuntimeProbe::Present
            });
            assert_eq!(v, RuntimeProbe::Present);
        }
        assert_eq!(probes, 1, "a cold miss probes exactly once");
    }

    #[test]
    fn listing_absent_is_reused_until_the_reprobe_ttl_then_reprobed() {
        let cache = empty_cache();
        let probes = std::cell::Cell::new(0);
        let ask = |cache: &AvailCache| {
            listing_availability(cache, Backend::Podman, || {
                probes.set(probes.get() + 1);
                RuntimeProbe::Absent
            })
        };
        assert_eq!(ask(&cache), RuntimeProbe::Absent);
        assert_eq!(ask(&cache), RuntimeProbe::Absent);
        assert_eq!(probes.get(), 1, "fresh Absent is not re-probed");
        // Age the entry past the TTL.
        let key = (format!("{:?}", Placement::Local), Backend::Podman);
        let old = std::time::Instant::now()
            .checked_sub(LISTING_ABSENT_REPROBE + std::time::Duration::from_secs(1))
            .unwrap();
        cache
            .lock()
            .unwrap()
            .insert(key, (RuntimeProbe::Absent, old));
        assert_eq!(ask(&cache), RuntimeProbe::Absent);
        assert_eq!(probes.get(), 2, "stale Absent is re-probed");
    }

    #[test]
    fn listing_probe_spanning_a_recheck_does_not_repopulate_the_cache() {
        // A recheck (epoch advance + cache clear) lands while the listing probe
        // is in flight. Its pre-recheck `Absent` must not be stored: a local
        // `Absent` is fresh forever for selection, so it would undo the recheck.
        let cache = empty_cache();
        let epoch = std::cell::Cell::new(7_i64);
        let v = listing_availability_with_epoch(
            &cache,
            Backend::Docker,
            || {
                epoch.set(8);
                RuntimeProbe::Absent
            },
            || epoch.get(),
        );
        assert_eq!(v, RuntimeProbe::Absent);
        assert!(
            cache.lock().unwrap().is_empty(),
            "a probe that spans a recheck must not be cached"
        );

        // With a stable epoch the answer is cached as before.
        let v = listing_availability_with_epoch(
            &cache,
            Backend::Docker,
            || RuntimeProbe::Absent,
            || epoch.get(),
        );
        assert_eq!(v, RuntimeProbe::Absent);
        assert_eq!(cache.lock().unwrap().len(), 1);
    }

    #[test]
    fn listing_cache_policy_present_forever_absent_for_ttl() {
        use std::time::Duration;
        assert!(listing_cache_usable(
            RuntimeProbe::Present,
            Duration::from_secs(10_000)
        ));
        assert!(listing_cache_usable(
            RuntimeProbe::Absent,
            LISTING_ABSENT_REPROBE - Duration::from_secs(1)
        ));
        assert!(!listing_cache_usable(
            RuntimeProbe::Absent,
            LISTING_ABSENT_REPROBE
        ));
        assert!(!listing_cache_usable(
            RuntimeProbe::Unreachable,
            Duration::ZERO
        ));
    }

    #[test]
    fn pass_memo_dedupes_within_scope_and_clears_after() {
        let key = ("Provider(x)".to_string(), Backend::Podman);
        // No pass active: get/put are no-ops (the global cache path is unaffected).
        assert_eq!(pass_memo_get(&key), None);
        pass_memo_put(&key, RuntimeProbe::Unreachable);
        assert_eq!(pass_memo_get(&key), None, "no memo without a pass guard");

        {
            let _pass = probe_pass_guard();
            assert_eq!(pass_memo_get(&key), None, "pass starts empty");
            // Within the pass, even Unreachable is remembered (the whole point).
            pass_memo_put(&key, RuntimeProbe::Unreachable);
            assert_eq!(pass_memo_get(&key), Some(RuntimeProbe::Unreachable));
            // Nested guard doesn't reset the outer memo.
            {
                let _inner = probe_pass_guard();
                assert_eq!(
                    pass_memo_get(&key),
                    Some(RuntimeProbe::Unreachable),
                    "nested guard shares the outer pass"
                );
            }
            assert_eq!(
                pass_memo_get(&key),
                Some(RuntimeProbe::Unreachable),
                "inner drop doesn't clear the outer pass"
            );
        }
        // Outermost guard dropped ⇒ memo gone, so a later pass re-probes.
        assert_eq!(pass_memo_get(&key), None, "pass memo cleared on scope exit");
    }

    #[test]
    fn host_toolchain_backends_are_local_only() {
        use crate::placement::{Placement, ProviderPlacement};
        let provider = Placement::Provider(ProviderPlacement {
            provider: "machine0".into(),
            id: "thegn-thegn-ihetss".into(),
            interactive_prefix: vec![],
            control_prefix: vec![],
            up_command: vec![],
            down_command: vec![],
        });
        // bwrap: usable locally ON LINUX, meaningless on a provider (the
        // placement is the isolation) — so the resolver never probes it there
        // and never stalls. The OS is explicit because locality alone is not
        // enough: a Mac used to consider bwrap "suitable" and probe it forever.
        assert!(backend_suitable_on(
            Backend::Bwrap,
            &Placement::Local,
            HostOs::Linux
        ));
        for os in [HostOs::Linux, HostOs::MacOs, HostOs::Windows] {
            assert!(!backend_suitable_on(Backend::Bwrap, &provider, os));
            assert!(!backend_suitable_on(Backend::Systemd, &provider, os));
        }
        // OCI runtimes DO nest in a placement (a container in the sprite/pod), so
        // they stay eligible remotely — on a non-local placement the OS gate does
        // not apply, because the remote may be a different OS entirely.
        for os in [HostOs::Linux, HostOs::MacOs, HostOs::Windows] {
            assert!(backend_suitable_on(Backend::Podman, &provider, os));
            assert!(backend_suitable_on(Backend::Docker, &provider, os));
        }
        // `none` (run natively in the placement) is always eligible.
        assert!(backend_suitable(Backend::None, &provider));
        assert!(backend_suitable(Backend::None, &Placement::Local));
    }

    #[test]
    fn windows_local_oci_still_declined() {
        // `backend_runs_on` rejects these first for local placements; the test pins
        // the combined result (the placement clause in `backend_suitable_on` is
        // defence in depth behind it).
        for b in [
            Backend::Podman,
            Backend::PodmanRootful,
            Backend::Docker,
            Backend::Smol,
        ] {
            assert!(!backend_suitable_on(b, &Placement::Local, HostOs::Windows));
        }
    }

    #[test]
    fn unsuitable_reason_windows_remote_has_no_native_windows_text() {
        use crate::placement::{Placement, SshPlacement, TransportKind};
        let ssh = Placement::Ssh(SshPlacement::plain(
            "dev@box".into(),
            22,
            true,
            TransportKind::Ssh,
        ));
        let remote = unsuitable_reason_on(Backend::Podman, &ssh, HostOs::Windows);
        assert_eq!(remote, " for this image mode");
        assert!(!remote.contains("native Windows"));
        let local = unsuitable_reason_on(Backend::Wsl, &Placement::Local, HostOs::Linux);
        assert_eq!(local, " on Linux");
    }

    #[test]
    fn windows_ssh_placement_allows_remote_podman() {
        use crate::placement::{Placement, SshPlacement, TransportKind};
        let ssh = Placement::Ssh(SshPlacement::plain(
            "dev@box".into(),
            22,
            true,
            TransportKind::Ssh,
        ));
        for b in [Backend::Podman, Backend::Docker] {
            assert!(backend_suitable_on(b, &ssh, HostOs::Windows));
        }
    }

    #[test]
    fn exact_mode_answers_for_one_backend_and_never_walks_the_chain() {
        // The spawn path expands `backend_chain` into one explicit candidate per
        // entry and re-enters per candidate (a backend can still fail later, at
        // `ensure`/`preflight_exec`). If the resolver ALSO degrades into the
        // chain, the two expansions compose into an N² walk that re-probes every
        // runtime and prints the host-fallback warning once per candidate — six
        // identical warnings per spawn on a Mac with podman/docker/`container`
        // installed but dormant.
        // Every chain entry must be a backend this OS *cannot* run, so each is
        // `Absent` from the OS gate alone — no probe, no dependence on what the
        // developer happens to have installed. An earlier version of this test
        // used the real default chain and started passing/failing depending on
        // whether Apple's `container` service was running: it was asserting
        // about the machine, not about `Fallthrough`.
        let impossible: &[&str] = match host_os() {
            HostOs::Linux => &["apple", "jobobject"],
            HostOs::MacOs => &["bwrap", "systemd-run", "jobobject"],
            _ => &["bwrap", "systemd-run", "apple"],
        };
        let mut chain: Vec<String> = impossible.iter().map(|s| (*s).to_string()).collect();
        chain.push("host".into());
        let mut cfg = SandboxConfig {
            enabled: true,
            backend_chain: chain,
            // The chain walk degrading to the host is the `warn` policy; `fail`
            // would return `Err` instead.
            on_missing: crate::config::OnMissing::Warn,
            ..SandboxConfig::default()
        };

        // Same trick for the explicit request: unsuitable on this OS, so the
        // `Exact` miss path is exercised without a runtime probe.
        cfg.backend = match host_os() {
            HostOs::Linux => crate::config::SandboxBackend::Apple,
            _ => crate::config::SandboxBackend::Bwrap,
        };
        // Exact: undecidable for the caller to handle. No chain walk, so no
        // `Backend::None` and no message.
        assert_eq!(
            pick_backend_with(&cfg, &Placement::Local, Fallthrough::Exact),
            Ok(None)
        );
        // Chain (the standalone default): degrades all the way to the host.
        assert_eq!(
            pick_backend_with(&cfg, &Placement::Local, Fallthrough::Chain),
            Ok(Some(Backend::None))
        );

        // An explicit `none` is a decision, not a miss — identical in both modes.
        cfg.backend = crate::config::SandboxBackend::None;
        for mode in [Fallthrough::Exact, Fallthrough::Chain] {
            assert_eq!(
                pick_backend_with(&cfg, &Placement::Local, mode),
                Ok(Some(Backend::None)),
                "{mode:?}"
            );
        }

        // `auto` has no "requested backend" to answer exactly for — it IS the
        // chain — so Exact must not change what it means.
        cfg.backend = crate::config::SandboxBackend::Auto;
        assert_eq!(
            pick_backend_with(&cfg, &Placement::Local, Fallthrough::Exact),
            pick_backend_with(&cfg, &Placement::Local, Fallthrough::Chain),
        );
    }

    #[test]
    fn only_daemon_backed_runtimes_get_a_liveness_probe() {
        use crate::sandbox::liveness_argv;
        // Client/daemon runtimes: PATH presence is not usability, so each must
        // have a verb that actually talks to the service. This is the bug — a
        // stopped dockerd and an unstarted Apple `container` both pass a PATH
        // probe, get selected, then fail every pane.
        for b in [
            Backend::Podman,
            Backend::PodmanRootful,
            Backend::Docker,
            Backend::Apple,
        ] {
            assert!(
                liveness_argv(b).is_some(),
                "{b:?} has a daemon/service, so it needs a liveness verb"
            );
        }
        assert_eq!(
            liveness_argv(Backend::Apple),
            Some(vec!["system", "status"])
        );
        assert_eq!(liveness_argv(Backend::Docker), Some(vec!["version"]));

        // Process wrappers have no daemon: being on PATH IS being usable, so a
        // liveness verb would be a pointless subprocess on every probe.
        for b in [Backend::Bwrap, Backend::Systemd] {
            assert_eq!(
                liveness_argv(b),
                None,
                "{b:?} is a process wrapper with nothing to be 'running'"
            );
        }
        // Unverified runtimes keep the old PATH behaviour rather than a guess.
        assert_eq!(liveness_argv(Backend::Smol), None);
        assert_eq!(liveness_argv(Backend::Wsl), None);
    }

    #[test]
    fn reserved_backend_probe_is_absent() {
        let ssh = Placement::Ssh(crate::placement::SshPlacement::plain(
            "host".into(),
            22,
            false,
            crate::placement::TransportKind::Ssh,
        ));
        for backend in [Backend::Smol, Backend::Wsl, Backend::WinAppContainer] {
            assert!(backend.is_reserved(), "{backend:?}");
            // The probe answers before any OS, PATH or remote check, so the
            // answer is the same on every host OS.
            for placement in [&Placement::Local, &ssh] {
                assert_eq!(
                    available_probe(placement, backend),
                    RuntimeProbe::Absent,
                    "{backend:?} on {placement:?}"
                );
            }
        }
    }

    #[test]
    fn explicit_appcontainer_miss_explains_the_reserved_backend() {
        let cfg = SandboxConfig {
            backend: crate::config::SandboxBackend::WinAppContainer,
            backend_chain: vec!["host".into()],
            ..SandboxConfig::default()
        };
        let mut notices = Vec::new();
        let selected =
            pick_backend_with_notice(&cfg, &Placement::Local, Fallthrough::Chain, |_, message| {
                notices.push(message.to_string())
            });

        assert_eq!(selected, Ok(Some(Backend::None)));
        assert!(
            notices
                .iter()
                .any(|message| message.contains("reserved: accepted by config")),
            "explicit miss notice should explain AppContainer is reserved: {notices:?}"
        );
        assert!(
            notices.iter().any(|message| {
                message.contains("set [sandbox] backend") && message.contains("jobobject")
            }),
            "explicit miss notice should say how to change the backend: {notices:?}"
        );
    }

    #[test]
    fn os_gate_keeps_the_resolver_off_impossible_backends() {
        // The macOS first-run bug: a Mac walked bwrap (Linux namespaces) and
        // jobobject (a Windows API) on every pane spawn, and a Linux box walks
        // apple/wsl. Locality alone never ruled any of it out.
        let cases = [
            (Backend::Bwrap, HostOs::Linux, true),
            (Backend::Bwrap, HostOs::MacOs, false),
            (Backend::Bwrap, HostOs::Windows, false),
            (Backend::Apple, HostOs::MacOs, true),
            (Backend::Apple, HostOs::Linux, false),
            (Backend::WinJobObject, HostOs::Windows, true),
            (Backend::WinJobObject, HostOs::Linux, false),
            (Backend::Wsl, HostOs::Windows, true),
            (Backend::Wsl, HostOs::Linux, false),
            // Portable runtimes keep no OS opinion — except on Windows, which
            // thegn does not drive a Linux-container runtime on (see the arm).
            (Backend::Docker, HostOs::Linux, true),
            (Backend::Docker, HostOs::MacOs, true),
            (Backend::Podman, HostOs::MacOs, true),
            (Backend::PodmanRootful, HostOs::Linux, true),
            (Backend::PodmanRootful, HostOs::MacOs, false),
            (Backend::PodmanRootful, HostOs::Windows, false),
            (Backend::PodmanRootful, HostOs::Other, false),
            (Backend::Podman, HostOs::Windows, false),
            (Backend::Docker, HostOs::Windows, false),
            (Backend::Smol, HostOs::Windows, false),
        ];
        for (b, os, want) in cases {
            assert_eq!(
                backend_runs_on(b, os),
                want,
                "backend_runs_on({b:?}, {os:?}) should be {want}"
            );
        }
    }

    #[test]
    fn podman_rootful_not_runnable_on_macos() {
        assert!(!backend_runs_on(Backend::PodmanRootful, HostOs::MacOs));
        assert!(!backend_suitable_on(
            Backend::PodmanRootful,
            &Placement::Local,
            HostOs::MacOs
        ));
        assert_eq!(
            unsuitable_reason_on(Backend::PodmanRootful, &Placement::Local, HostOs::MacOs),
            " on macOS"
        );
        // Rootless podman and docker stay offered on a Mac.
        assert!(backend_runs_on(Backend::Podman, HostOs::MacOs));
        assert!(backend_runs_on(Backend::Docker, HostOs::MacOs));
    }

    #[test]
    fn default_chain_on_macos_skips_rootful_without_probe() {
        // Drive the real resolver as a Mac would, with a fake probe that records
        // what it is asked about: rootful must never be probed (never spawns
        // `sudo -n podman`), while rootless podman is.
        let cfg = SandboxConfig::default();
        let mut probed = Vec::new();
        let picked = pick_backend_with_notice_on(
            &cfg,
            &Placement::Local,
            Fallthrough::Chain,
            |_, _| {},
            HostOs::MacOs,
            |_, b| {
                probed.push(b);
                RuntimeProbe::Absent
            },
        );
        assert_eq!(picked, Ok(Some(Backend::None)));
        assert!(
            !probed.contains(&Backend::PodmanRootful),
            "podman-rootful must not be probed on macOS: {probed:?}"
        );
        assert!(probed.contains(&Backend::Podman), "{probed:?}");
        // Linux still probes it.
        let mut probed = Vec::new();
        let picked = pick_backend_with_notice_on(
            &cfg,
            &Placement::Local,
            Fallthrough::Chain,
            |_, _| {},
            HostOs::Linux,
            |_, b| {
                probed.push(b);
                RuntimeProbe::Absent
            },
        );
        assert_eq!(picked, Ok(Some(Backend::None)));
        assert!(probed.contains(&Backend::PodmanRootful), "{probed:?}");
    }

    #[test]
    fn unreachable_probe_is_never_cached_present_forever_absent_ttl() {
        assert!(avail_cacheable(RuntimeProbe::Present));
        assert!(avail_cacheable(RuntimeProbe::Absent));
        assert!(
            !avail_cacheable(RuntimeProbe::Unreachable),
            "a transient unreachable must not be memoized"
        );
        let now = std::time::Instant::now();
        let stale = now - std::time::Duration::from_secs(31);
        for local in [true, false] {
            assert!(
                cache_is_fresh(RuntimeProbe::Present, now, local, Backend::Docker),
                "present never expires (local={local})"
            );
            assert!(
                cache_is_fresh(RuntimeProbe::Absent, now, local, Backend::Docker),
                "fresh absent honored (local={local})"
            );
            assert!(
                !cache_is_fresh(RuntimeProbe::Unreachable, now, local, Backend::Docker),
                "unreachable is never stored, so never considered fresh (local={local})"
            );
        }
        assert!(
            !cache_is_fresh(RuntimeProbe::Absent, stale, false, Backend::Docker),
            "a REMOTE absent still expires after 30s — caching it forever once \
             stranded a host that was only briefly down"
        );
        assert!(
            cache_is_fresh(RuntimeProbe::Absent, stale, true, Backend::Docker),
            "a LOCAL absent never expires: the wrong OS, a missing binary or a \
             stopped daemon don't fix themselves mid-session, and re-probing \
             every 30s is what made the failure repeat"
        );
        assert!(
            !cache_is_fresh(RuntimeProbe::Absent, stale, true, Backend::Bwrap),
            "a local bwrap negative proof expires after 30s"
        );
    }

    #[test]
    fn probe_retry_rides_through_a_transient_flap() {
        // Unreachable → Unreachable → Present: the flap is retried away.
        let policy = crate::retry::ReconnectPolicy::probe();
        let mut calls = 0;
        let mut slept = Vec::new();
        let v = probe_with_retry(&policy, &mut |d| slept.push(d), &mut || {
            calls += 1;
            if calls < 3 {
                RuntimeProbe::Unreachable
            } else {
                RuntimeProbe::Present
            }
        });
        assert_eq!(v, RuntimeProbe::Present);
        assert_eq!(calls, 3);
        assert_eq!(slept.len(), 2, "slept between attempts");
    }

    #[test]
    fn probe_retry_definite_answer_returns_immediately() {
        let policy = crate::retry::ReconnectPolicy::probe();
        let mut calls = 0;
        let v = probe_with_retry(&policy, &mut |_| panic!("no sleep"), &mut || {
            calls += 1;
            RuntimeProbe::Absent
        });
        assert_eq!(v, RuntimeProbe::Absent);
        assert_eq!(calls, 1, "a definite answer needs no retry");
    }

    #[test]
    fn probe_retry_gives_up_after_budget() {
        let policy = crate::retry::ReconnectPolicy::probe(); // 3 attempts
        let mut calls = 0;
        let v = probe_with_retry(&policy, &mut |_| {}, &mut || {
            calls += 1;
            RuntimeProbe::Unreachable
        });
        assert_eq!(
            v,
            RuntimeProbe::Unreachable,
            "still unreachable after budget"
        );
        assert_eq!(calls, 3, "exactly max_attempts probes");
    }

    #[test]
    fn a_present_backend_closes_the_resolve_progress_phase() {
        use crate::progress::{SandboxPhase, scoped};
        use std::sync::{Arc, Mutex};

        let backend = [
            Backend::Podman,
            Backend::Bwrap,
            Backend::Apple,
            Backend::WinJobObject,
        ]
        .into_iter()
        .find(|backend| backend_suitable(*backend, &Placement::Local))
        .expect("at least one supported backend for the host");
        let cfg = SandboxConfig {
            backend_chain: vec![backend.label().to_string()],
            ..SandboxConfig::default()
        };
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink_seen = seen.clone();
        let _guard = scoped(Box::new(move |event| {
            sink_seen.lock().unwrap().push(event);
        }));
        let _pass = probe_pass_guard();
        pass_memo_put(
            &(format!("{:?}", Placement::Local), backend),
            RuntimeProbe::Present,
        );

        let resolved = pick_backend_with_notice(
            &cfg,
            &Placement::Local,
            Fallthrough::Chain,
            |_: &SandboxConfig, _: &str| {},
        );

        assert_eq!(resolved, Ok(Some(backend)));
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                SandboxPhase::Resolve,
                SandboxPhase::ResolveProbe {
                    backend: backend.label().to_string(),
                },
                SandboxPhase::PhaseDone,
            ],
            "a selected backend closes the resolve phase it opened"
        );
    }

    /// Podman explicitly requested, Linux host, `present` the only usable backend.
    fn pick_with_policy(
        on_missing: OnMissing,
        chain: &[&str],
        present: Option<Backend>,
    ) -> (Result<Option<Backend>, SandboxMissing>, Vec<String>) {
        let cfg = SandboxConfig {
            enabled: true,
            backend: crate::config::SandboxBackend::Podman,
            backend_chain: chain.iter().map(|s| (*s).to_string()).collect(),
            on_missing,
            ..SandboxConfig::default()
        };
        let mut notices = Vec::new();
        let picked = pick_backend_with_notice_on(
            &cfg,
            &Placement::Local,
            Fallthrough::Chain,
            |_, message| notices.push(message.to_string()),
            HostOs::Linux,
            |_, b| {
                if Some(b) == present {
                    RuntimeProbe::Present
                } else {
                    RuntimeProbe::Absent
                }
            },
        );
        (picked, notices)
    }

    #[test]
    fn fail_policy_tries_whole_chain_before_refusing() {
        let (picked, notices) = pick_with_policy(OnMissing::Fail, &["bwrap"], Some(Backend::Bwrap));
        assert_eq!(picked, Ok(Some(Backend::Bwrap)));
        assert!(
            notices.iter().any(|m| m.contains("trying the chain")),
            "the explicit miss is announced as a warning: {notices:?}"
        );
    }

    /// The same case through the production notice sink, which is what used to
    /// exit on the explicit miss before `bwrap` was ever probed.
    #[test]
    fn fail_policy_reaches_later_backend_with_production_sink() {
        let cfg = SandboxConfig {
            enabled: true,
            backend: crate::config::SandboxBackend::Podman,
            backend_chain: vec!["bwrap".to_string()],
            on_missing: OnMissing::Fail,
            ..SandboxConfig::default()
        };
        let picked = pick_backend_with_notice_on(
            &cfg,
            &Placement::Local,
            Fallthrough::Chain,
            warn_missing,
            HostOs::Linux,
            |_, b| {
                if b == Backend::Bwrap {
                    RuntimeProbe::Present
                } else {
                    RuntimeProbe::Absent
                }
            },
        );
        assert_eq!(picked, Ok(Some(Backend::Bwrap)));
    }

    #[test]
    fn fail_policy_refuses_host_fallback_with_error() {
        use crate::progress::{SandboxPhase, scoped};
        use std::sync::{Arc, Mutex};

        // An explicit `host` entry and running off the end of the chain are the
        // two distinct host-fallback points.
        for chain in [&["podman", "host"][..], &["podman"][..]] {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let sink_seen = seen.clone();
            let _guard = scoped(Box::new(move |event| {
                sink_seen.lock().unwrap().push(event);
            }));
            let (picked, notices) = pick_with_policy(OnMissing::Fail, chain, None);
            let Err(SandboxMissing(message)) = picked else {
                panic!("{chain:?} must be refused, got {picked:?}");
            };
            assert!(message.contains("on_missing = \"fail\""), "{message}");
            assert!(
                !notices.iter().any(|m| m.contains("running on the host")),
                "a refusal must not claim a host launch: {notices:?}"
            );
            assert_eq!(
                seen.lock().unwrap().last(),
                Some(&SandboxPhase::PhaseFailed { err: message }),
                "a refusal closes the resolve phase as failed"
            );
        }
    }

    #[test]
    fn warn_policy_still_falls_back_to_host() {
        for chain in [&["podman", "host"][..], &["podman"][..]] {
            let (picked, notices) = pick_with_policy(OnMissing::Warn, chain, None);
            assert_eq!(picked, Ok(Some(Backend::None)));
            assert!(
                notices.iter().any(|m| m.contains("running on the host")),
                "{notices:?}"
            );
        }
    }
}
