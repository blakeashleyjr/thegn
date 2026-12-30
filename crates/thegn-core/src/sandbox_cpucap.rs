//! First-party CPU capping for interactive worktree panes.
//!
//! On the host-toolchain backends (`bwrap`, plain `none`) a pane's process tree
//! — including whatever `cargo build` the user runs in that tab — is otherwise
//! free to peg every core. This module wraps such a pane in a `systemd-run
//! --user --scope` transient unit with a cgroup v2 `CPUQuota`, and joins it to a
//! shared [`CPU_SLICE`] so the *aggregate* of all panes is bounded too. When the
//! host lacks cgroup `cpu` delegation it degrades to a soft `nice` (priority
//! only). thegn's own background jobs (the fold gate, an agent handoff, an LSP
//! server, a control-API session) join the same slice but carry no per-pane
//! `CPUQuota` — see `CapRole`. The OCI backends carry `--cpus`/`--memory` natively, and the Systemd
//! backend caps inline via `systemd_cap_args`, so neither is scope-wrapped.
//!
//! Extracted from the oversized `sandbox.rs` (kept flat). The
//! argv builders are pure over the probed mechanism ([`CpuCap`]) so they are
//! unit-tested deterministically, mirroring `thegn-host`'s `CapBackend`.

use crate::sandbox::{Backend, SandboxLimits, SandboxSpec};
use crate::sandbox_backend::HostOs;
use crate::util;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Parent user slice that every capped worktree pane joins, so the *aggregate*
/// CPU of all thegn panes is bounded by a single `CPUQuota` (set once at host
/// startup via `systemctl --user set-property`). Panes attach with
/// `--slice=<this>`; a per-pane `-p CPUQuota` nests inside it.
pub const CPU_SLICE: &str = "thegn.slice";

/// Nice level for the soft (`nice`) fallback used when there is no cgroup `cpu`
/// delegation — lowers scheduling priority so a busy pane yields, without a hard
/// ceiling.
const CPU_NICE: i32 = 10;

/// How an interactive worktree pane gets its CPU/mem ceiling on a host-toolchain
/// backend (bwrap / none). Resolved once from PATH + cgroup delegation;
/// `cap_prefix` is pure over it so it is unit-testable deterministically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuCap {
    /// `systemd-run --user --scope` with a real cgroup v2 `CPUQuota` ceiling.
    ScopeHard,
    /// `nice -n N` (+ `ionice -c3`) — priority only, no hard cap.
    NiceSoft,
    /// No wrapper available; run uncapped.
    None,
}

impl CpuCap {
    /// Short human label for `thegn doctor` / status.
    pub fn label(self) -> &'static str {
        match self {
            CpuCap::ScopeHard => "hard — systemd user scope",
            CpuCap::NiceSoft => "SOFT — nice",
            CpuCap::None => "none",
        }
    }

    /// Whether this mechanism can ever *reach* a pane on `os`.
    ///
    /// **This used to be OS-dependent, and is no longer.** The reasoning was:
    /// `cap_prefix` wraps only `Backend::Bwrap` or a local `Backend::None`; on a
    /// Mac bwrap is impossible, and a local `Backend::None` never produces a spec
    /// (`sandbox::resolve_placed` returns `None` for it — "none + local" *means*
    /// the caller's plain host shell), so `wrap_pane_argv` was never called and
    /// no macOS pane was ever wrapped.
    ///
    /// That was true, and it was also the bug: it meant an uncontained pane got
    /// no ceiling on ANY OS, which is how `thegn.slice` came to sit correctly
    /// configured and empty while every pane ran uncapped beside it.
    /// [`wrap_uncontained_pane_argv`] now caps that pane directly, without a
    /// spec, from platform-neutral host code — so a detected mechanism reaches a
    /// pane everywhere it is detected.
    ///
    /// The distinction the method exists to draw therefore collapses to the one
    /// case left: [`CpuCap::None`], which by definition wraps nothing. Kept as a
    /// named concept rather than inlined, because "probed" and "applies" are
    /// genuinely different questions and the next divergence should have a place
    /// to live — `thegn doctor` must keep reporting what is observed, not what
    /// was picked.
    pub fn reachable_on(self, _os: HostOs) -> bool {
        !matches!(self, CpuCap::None)
    }

    /// [`label`](Self::label), qualified when the mechanism cannot reach a pane
    /// on this OS. What `thegn doctor` should print.
    pub fn label_on(self, os: HostOs) -> String {
        if self.reachable_on(os) || self == CpuCap::None {
            return self.label().to_string();
        }
        format!(
            "none — {} is present but never applies here (host panes are not wrapped on {})",
            match self {
                CpuCap::ScopeHard => "systemd-run",
                _ => "nice",
            },
            os.as_str()
        )
    }
}

/// Pure decision: pick the enforcement mechanism from the probed facts. Split
/// from the probe so the 4-way ladder is exhaustively unit-testable.
pub fn choose_cpu_cap(
    systemd_run: bool,
    cgroup_cpu_delegated: bool,
    user_manager: bool,
    nice: bool,
) -> CpuCap {
    if systemd_run && cgroup_cpu_delegated && user_manager {
        CpuCap::ScopeHard
    } else if nice {
        CpuCap::NiceSoft
    } else {
        CpuCap::None
    }
}

/// The host facts used to select and explain the CPU cap. Cached together so
/// doctor reports the same probe that selected the active mechanism.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapFacts {
    pub systemd_run: bool,
    pub cgroup_cpu_delegated: bool,
    pub user_manager: bool,
    pub nice: bool,
}

impl CapFacts {
    /// The selected mechanism, using the existing cap-selection ladder.
    pub fn cap(self) -> CpuCap {
        choose_cpu_cap(
            self.systemd_run,
            self.cgroup_cpu_delegated,
            self.user_manager,
            self.nice,
        )
    }

    /// Hard-cap prerequisites that are missing, in decision-ladder order.
    pub fn hard_cap_gaps(self) -> Vec<&'static str> {
        let mut gaps = Vec::new();
        if !self.systemd_run {
            gaps.push("systemd-run not found");
        }
        if !self.cgroup_cpu_delegated {
            gaps.push("no cgroup v2 cpu delegation");
        }
        if !self.user_manager {
            gaps.push("no reachable systemd user manager");
        }
        gaps
    }

    /// Why the selected soft cap could not be a hard systemd scope.
    pub fn soft_reason(self) -> Option<String> {
        (self.cap() == CpuCap::NiceSoft).then(|| self.hard_cap_gaps().join(", "))
    }

    /// Mechanism label with the actual missing hard-cap prerequisites.
    pub fn label_on(self, os: HostOs) -> String {
        let label = self.cap().label_on(os);
        match self.soft_reason() {
            Some(reason) => format!("{label} ({reason})"),
            None => label,
        }
    }
}

/// True when this process runs under cgroup v2 with the `cpu` controller
/// available in its own cgroup — the precondition for a `systemd-run --scope`
/// `CPUQuota` to actually bite (otherwise the scope is created but the quota is
/// silently ignored). Reads the unified `0::<path>` line of `/proc/self/cgroup`
/// and checks that cgroup's `cgroup.controllers` for `cpu`.
fn cgroup_cpu_delegated() -> bool {
    let Ok(self_cg) = std::fs::read_to_string("/proc/self/cgroup") else {
        return false;
    };
    // A cgroup v2 (unified) host emits a single `0::<path>` line; a legacy v1 /
    // hybrid host won't, and we can't offer a hard cap there.
    let Some(rel) = self_cg.lines().find_map(|l| l.strip_prefix("0::")) else {
        return false;
    };
    let rel = rel.trim().trim_start_matches('/');
    let controllers = std::path::Path::new("/sys/fs/cgroup")
        .join(rel)
        .join("cgroup.controllers");
    std::fs::read_to_string(controllers)
        .map(|s| s.split_whitespace().any(|c| c == "cpu"))
        .unwrap_or(false)
}

/// Probe (once) how this host can cap an interactive pane's CPU. Reads PATH and
/// cgroup v2 controller delegation; memoized because neither changes within a
/// run. Free when unused — nothing calls it unless a cap is configured.
pub fn detect_cap_facts() -> CapFacts {
    static FACTS: OnceLock<CapFacts> = OnceLock::new();
    *FACTS.get_or_init(|| CapFacts {
        systemd_run: util::have("systemd-run"),
        cgroup_cpu_delegated: cgroup_cpu_delegated(),
        user_manager: user_manager_reachable(
            std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
            std::env::var_os("DBUS_SESSION_BUS_ADDRESS").as_deref(),
            &|path| path.exists(),
        ),
        nice: util::have("nice"),
    })
}

/// Environment required by the outer `systemd-run --user` client. A scope
/// wrapper passes these explicitly because some callers deliberately clear
/// their child environment; the wrapped command removes them again before it
/// enters the sandbox.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ScopeProbeKey {
    runtime_dir: Option<String>,
    bus_address: Option<String>,
}

type ScopeBusEnv = ScopeProbeKey;

const SCOPE_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const SCOPE_PROBE_TTL: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy)]
struct ScopeProbeResult {
    usable: bool,
    checked_at: Instant,
}

#[derive(Default)]
struct ScopeProbeCache {
    state: Mutex<ScopeProbeState>,
}

#[derive(Default)]
struct ScopeProbeState {
    results: HashMap<ScopeBusEnv, ScopeProbeResult>,
    invalidations: HashMap<ScopeBusEnv, u64>,
}

static SCOPE_PROBES: OnceLock<ScopeProbeCache> = OnceLock::new();

fn scope_probe_cache() -> &'static ScopeProbeCache {
    SCOPE_PROBES.get_or_init(ScopeProbeCache::default)
}

fn cached_scope_probe(
    cache: &ScopeProbeCache,
    bus_env: &ScopeBusEnv,
    now: Instant,
) -> Option<bool> {
    let mut state = cache.state.lock().ok()?;
    state
        .results
        .retain(|_, result| now.saturating_duration_since(result.checked_at) < SCOPE_PROBE_TTL);
    state.results.get(bus_env).map(|result| result.usable)
}

#[cfg(test)]
fn remember_scope_probe(cache: &ScopeProbeCache, bus_env: ScopeBusEnv, usable: bool, now: Instant) {
    if let Ok(mut state) = cache.state.lock() {
        state
            .results
            .retain(|_, result| now.saturating_duration_since(result.checked_at) < SCOPE_PROBE_TTL);
        state.results.insert(
            bus_env,
            ScopeProbeResult {
                usable,
                checked_at: now,
            },
        );
    }
}

fn forget_scope_probe(cache: &ScopeProbeCache, bus_env: &ScopeBusEnv) {
    if let Ok(mut state) = cache.state.lock() {
        state.results.remove(bus_env);
        let generation = state.invalidations.entry(bus_env.clone()).or_default();
        *generation = generation.wrapping_add(1);
    }
}

fn scope_usable_cached_with(
    cache: &ScopeProbeCache,
    bus_env: &ScopeBusEnv,
    probe: impl Fn() -> bool,
) -> bool {
    loop {
        let generation = {
            let Ok(mut state) = cache.state.lock() else {
                return probe();
            };
            let now = Instant::now();
            state.results.retain(|_, result| {
                now.saturating_duration_since(result.checked_at) < SCOPE_PROBE_TTL
            });
            if let Some(result) = state.results.get(bus_env) {
                return result.usable;
            }
            *state.invalidations.get(bus_env).unwrap_or(&0)
        };
        let usable = probe();
        let Ok(mut state) = cache.state.lock() else {
            return usable;
        };
        let current_generation = *state.invalidations.get(bus_env).unwrap_or(&0);
        if current_generation != generation {
            continue;
        }
        state.results.insert(
            bus_env.clone(),
            ScopeProbeResult {
                usable,
                checked_at: Instant::now(),
            },
        );
        return usable;
    }
}

fn scope_usable_cached(bus_env: &ScopeBusEnv, probe: impl Fn() -> bool) -> bool {
    scope_usable_cached_with(scope_probe_cache(), bus_env, probe)
}

fn scope_bus_env(
    runtime_dir: Option<&std::ffi::OsStr>,
    bus_address: Option<&std::ffi::OsStr>,
) -> Option<ScopeBusEnv> {
    let runtime_dir = match runtime_dir {
        Some(value) => {
            let value = value.to_str()?.to_owned();
            (!value.is_empty()).then_some(value)
        }
        None => None,
    };
    let bus_address = match bus_address {
        Some(value) => {
            let value = value.to_str()?.to_owned();
            (!value.is_empty()).then_some(value)
        }
        None => None,
    };
    if !user_manager_reachable(
        runtime_dir.as_deref().map(std::ffi::OsStr::new),
        bus_address.as_deref().map(std::ffi::OsStr::new),
        &|path| path.exists(),
    ) {
        return None;
    }
    Some(ScopeBusEnv {
        runtime_dir,
        bus_address,
    })
}

fn scope_bus_env_with_overlay(overlay: &[(String, String)]) -> Option<ScopeBusEnv> {
    let base_env = util::host_base_env();
    let mut runtime_dir = base_env
        .iter()
        .find(|(key, _)| key == "XDG_RUNTIME_DIR")
        .map(|(_, value)| std::ffi::OsString::from(value));
    let mut bus_address = base_env
        .iter()
        .find(|(key, _)| key == "DBUS_SESSION_BUS_ADDRESS")
        .map(|(_, value)| std::ffi::OsString::from(value));
    for (key, value) in overlay {
        match key.as_str() {
            "XDG_RUNTIME_DIR" => runtime_dir = Some(value.into()),
            "DBUS_SESSION_BUS_ADDRESS" => bus_address = Some(value.into()),
            _ => {}
        }
    }
    scope_bus_env(runtime_dir.as_deref(), bus_address.as_deref())
}

/// Resolve the user-manager identity for an outer launch environment. Values
/// supplied by the launch overlay take precedence over this process's env.
pub fn scope_probe_key_for_env(overlay: &[(String, String)]) -> Option<ScopeProbeKey> {
    scope_bus_env_with_overlay(overlay)
}

/// Resolve the manager key carried explicitly by a scoped argv, falling back
/// to the launch environment when the argv inherits its manager variables.
pub fn scope_probe_key_for_argv(
    argv: &[String],
    overlay: &[(String, String)],
) -> Option<ScopeProbeKey> {
    if argv.first().map(String::as_str) == Some("env") {
        let mut runtime_dir = None;
        let mut bus_address = None;
        for word in argv.iter().skip(1) {
            if word.rsplit('/').next() == Some("systemd-run") || word == "--" {
                break;
            }
            if let Some(value) = word.strip_prefix("XDG_RUNTIME_DIR=") {
                runtime_dir = Some(value.to_owned());
            } else if let Some(value) = word.strip_prefix("DBUS_SESSION_BUS_ADDRESS=") {
                bus_address = Some(value.to_owned());
            }
        }
        if runtime_dir.is_some() || bus_address.is_some() {
            return Some(ScopeProbeKey {
                runtime_dir,
                bus_address,
            });
        }
    }
    scope_bus_env_with_overlay(overlay)
}

fn current_scope_bus_env() -> Option<ScopeBusEnv> {
    scope_bus_env(
        std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
        std::env::var_os("DBUS_SESSION_BUS_ADDRESS").as_deref(),
    )
}

fn cpu_cap_for_scope_env(facts: CapFacts, bus_env: Option<&ScopeBusEnv>) -> CpuCap {
    choose_cpu_cap(
        facts.systemd_run,
        facts.cgroup_cpu_delegated,
        bus_env.is_some(),
        facts.nice,
    )
}

/// Prefix run inside the user scope so the inner command never sees the bus
/// variables the scope wrapper itself needed.
const SCOPE_INNER_UNSET: [&str; 5] = [
    "env",
    "-u",
    "XDG_RUNTIME_DIR",
    "-u",
    "DBUS_SESSION_BUS_ADDRESS",
];

fn keep_bus_for_scope_only(argv: Vec<String>, bus_env: &ScopeBusEnv) -> Vec<String> {
    let Some(separator) = argv.iter().position(|word| word == "--") else {
        return argv;
    };
    let mut wrapped = vec!["env".into()];
    if let Some(runtime_dir) = &bus_env.runtime_dir {
        wrapped.push(format!("XDG_RUNTIME_DIR={runtime_dir}"));
    }
    if let Some(bus_address) = &bus_env.bus_address {
        wrapped.push(format!("DBUS_SESSION_BUS_ADDRESS={bus_address}"));
    }
    if argv.first().map(String::as_str) == Some("env") {
        return argv;
    }
    wrapped.extend(argv[..separator].iter().cloned());
    wrapped.push("--expand-environment=no".into());
    wrapped.push("--".into());
    // `systemd-run --unsetenv` only exists from systemd 256 (Ubuntu 24.04
    // ships 255), so the bus variables are dropped inside the scope by `env`.
    wrapped.extend(SCOPE_INNER_UNSET.iter().map(|word| (*word).to_string()));
    wrapped.extend(argv[separator + 1..].iter().cloned());
    wrapped
}

fn already_has_scope_bus_wrapper(argv: &[String]) -> bool {
    argv.first().map(String::as_str) == Some("env")
        && argv
            .iter()
            .position(|word| word == "systemd-run")
            .is_some_and(|index| {
                (argv[..index]
                    .iter()
                    .any(|word| word.starts_with("XDG_RUNTIME_DIR="))
                    || argv[..index]
                        .iter()
                        .any(|word| word.starts_with("DBUS_SESSION_BUS_ADDRESS=")))
                    && argv[index..].iter().any(|word| word == "--scope")
            })
}

fn has_systemd_scope(argv: &[String]) -> bool {
    let Some(index) = argv.iter().position(|word| word == "systemd-run") else {
        return false;
    };
    argv[index..].iter().any(|word| word == "--scope")
}

/// The selected mechanism from the cached host facts.
pub fn detect_cpu_cap() -> CpuCap {
    detect_cap_facts().cap()
}

/// Whether systemd's user manager can be reached with the current environment.
/// `systemd-run --user` looks first for `$XDG_RUNTIME_DIR/systemd/private`,
/// then for the user bus at `DBUS_SESSION_BUS_ADDRESS` or
/// `$XDG_RUNTIME_DIR/bus`. Address transports other than a directly checkable
/// `unix:path=` are trusted, but missing unix socket paths fall through to the
/// runtime-directory checks below.
pub fn user_manager_reachable(
    runtime_dir: Option<&std::ffi::OsStr>,
    bus_address: Option<&std::ffi::OsStr>,
    exists: &dyn Fn(&std::path::Path) -> bool,
) -> bool {
    if let Some(address) = bus_address.filter(|address| !address.is_empty()) {
        let address = address.to_string_lossy();
        let mut saw_unix_path = false;
        for entry in address.split([',', ';']).map(str::trim) {
            if let Some(path) = entry.strip_prefix("unix:path=") {
                saw_unix_path = true;
                if exists(std::path::Path::new(path)) {
                    return true;
                }
            } else if entry.starts_with("unix:") || entry.contains(':') {
                // Abstract sockets, unix transports that cannot be checked
                // cheaply, and every other transport retain the old trusted
                // behavior.
                return true;
            }
        }
        if !saw_unix_path {
            return true;
        }
    }
    let Some(runtime_dir) = runtime_dir.filter(|dir| !dir.is_empty()) else {
        return false;
    };
    let runtime_dir = std::path::Path::new(runtime_dir);
    exists(&runtime_dir.join("systemd/private")) || exists(&runtime_dir.join("bus"))
}

/// Explain why a hard scope cap could not be used, when the user manager is
/// the only missing prerequisite.
pub fn scope_skipped_note(
    systemd_run: bool,
    cgroup_cpu_delegated: bool,
    user_manager: bool,
    nice: bool,
) -> Option<&'static str> {
    (systemd_run && cgroup_cpu_delegated && !user_manager).then_some(if nice {
        "hard cap skipped: no systemd user manager is reachable from this environment (no $XDG_RUNTIME_DIR/systemd/private, $XDG_RUNTIME_DIR/bus or DBUS_SESSION_BUS_ADDRESS); using the soft nice cap"
    } else {
        "hard cap skipped: no systemd user manager is reachable from this environment (no $XDG_RUNTIME_DIR/systemd/private, $XDG_RUNTIME_DIR/bus or DBUS_SESSION_BUS_ADDRESS); no cap is applied"
    })
}

/// Probe whether a hard scope cap was skipped because the user manager is
/// unreachable. Used by doctor to report the same host facts as the cap ladder.
pub fn detected_scope_skipped_note() -> Option<&'static str> {
    let facts = detect_cap_facts();
    scope_skipped_note(
        facts.systemd_run,
        facts.cgroup_cpu_delegated,
        facts.user_manager,
        facts.nice,
    )
}

/// How many CPUs the **machine** has, independent of any cgroup quota this
/// process happens to be running under.
///
/// This is deliberately NOT `std::thread::available_parallelism`, and the
/// difference was a live bug. `available_parallelism` is cgroup-quota- and
/// affinity-aware — which is exactly right for "how many threads should I
/// spawn" and exactly wrong for "what ceiling should the shared slice carry".
/// A thegn started *inside* a pane scope (`CPUQuota=800%`) sees 8 CPUs and
/// publishes `auto` ⇒ `max(1, 8-2)` = 600% onto the one shared `thegn.slice`;
/// a thegn started under a tighter scope sees 1–2 and publishes 100%. Each
/// nested instance therefore ratcheted the *shared* ceiling down for every pane,
/// terminal and gate build on the box, until the user had to raise it by hand.
/// The aggregate ceiling must be derived from the hardware, so it is idempotent
/// no matter where the process that computes it happens to live.
///
/// Linux answers from sysfs (`/sys/devices/system/cpu/online`, then
/// `…/possible`), then `/proc/cpuinfo`; anywhere else every read simply fails
/// and it falls back to `available_parallelism`, which is the best available
/// answer off Linux (and where there is no cgroup to skew it). No `#[cfg]` is
/// needed for that — a missing path is already the "not Linux" signal, and this
/// file's cgroup probe reads `/proc` the same way.
///
/// `online` comes first because `possible` counts CPU *hotplug slots*, not
/// CPUs: firmware and hypervisors routinely advertise far more than exist (a
/// 4-vCPU VM reporting `0-63`), and `auto` then published a slice ceiling of
/// dozens of cores that bounds nothing. When `online` is unavailable, cpuinfo is
/// a better count of present processors than the hotplug-slot mask.
pub fn physical_ncpu() -> usize {
    physical_ncpu_from(&|path| std::fs::read_to_string(path).ok())
}

/// [`physical_ncpu`] over an injected file reader, so the source ladder is
/// unit-testable without the host's own sysfs.
fn physical_ncpu_from(read: &dyn Fn(&str) -> Option<String>) -> usize {
    if let Some(n) = read("/sys/devices/system/cpu/online")
        .as_deref()
        .and_then(parse_cpu_possible)
    {
        return n;
    }
    if let Some(n) = read("/proc/cpuinfo")
        .as_deref()
        .and_then(parse_cpuinfo_processors)
    {
        return n;
    }
    if let Some(n) = read("/sys/devices/system/cpu/possible")
        .as_deref()
        .and_then(parse_cpu_possible)
    {
        return n;
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

/// Parse a Linux cpu-mask list (`/sys/devices/system/cpu/possible`) into a
/// count. The format is comma-separated inclusive ranges or singletons:
/// `"0-23"`, `"0"`, `"0-1,3-5"`. `None` on anything else, so a surprising
/// kernel falls through to the next source rather than inventing a number.
fn parse_cpu_possible(s: &str) -> Option<usize> {
    let mut total = 0usize;
    for part in s.trim().split(',') {
        let part = part.trim();
        if part.is_empty() {
            return None;
        }
        let n = match part.split_once('-') {
            Some((lo, hi)) => {
                let lo: usize = lo.trim().parse().ok()?;
                let hi: usize = hi.trim().parse().ok()?;
                hi.checked_sub(lo)?.checked_add(1)?
            }
            None => {
                part.trim().parse::<usize>().ok()?;
                1
            }
        };
        total = total.checked_add(n)?;
    }
    (total > 0).then_some(total)
}

/// Count `processor\t: N` lines in `/proc/cpuinfo` — the fallback when sysfs is
/// unavailable (a container with `/sys` masked). `None` when there are none.
fn parse_cpuinfo_processors(s: &str) -> Option<usize> {
    let n = s
        .lines()
        .filter(|l| l.split(':').next().is_some_and(|k| k.trim() == "processor"))
        .count();
    (n > 0).then_some(n)
}

/// True when this process is ALREADY inside the shared [`CPU_SLICE`] — i.e. it
/// was launched from a thegn pane, a `systemd-run --slice=thegn.slice` wrapper,
/// or any other nested instance.
///
/// Such an instance must never (re)publish the slice's properties: it inherits
/// the ceiling it is meant to be bounded by, and publishing from inside is how
/// the ratchet closed on itself. It is also the guard that keeps a `just start`
/// dev instance, `test/smoke.sh` and the e2e runs from rewriting the live
/// session's ceiling — XDG isolation isolates state, not systemd, and
/// `set-property` on a user-level slice is last-writer-wins across every process
/// on the login session.
pub fn inside_thegn_slice() -> bool {
    std::fs::read_to_string("/proc/self/cgroup")
        .map(|s| cgroup_in_thegn_slice(&s))
        .unwrap_or(false)
}

/// Pure half of [`inside_thegn_slice`]: does a `/proc/self/cgroup` body place
/// the process under [`CPU_SLICE`]? Matched on whole path *segments* so a
/// sibling named `thegn.slice-other.scope` is not mistaken for the slice.
fn cgroup_in_thegn_slice(cgroup: &str) -> bool {
    cgroup.lines().any(|line| {
        // v2: `0::/user.slice/…/thegn.slice/run-x.scope`; v1: `n:ctrl:/path`.
        // The path is everything after the SECOND colon: systemd unit names may
        // themselves contain `:`, so splitting on the last one would drop the
        // leading segments (and the slice with them).
        let path = line.splitn(3, ':').nth(2).unwrap_or("");
        path.split('/').any(|seg| seg == CPU_SLICE)
    })
}

/// Translate a "cores" value into a systemd `CPUQuota` percent. Systemd accepts
/// hundredths of a percent and its parser stores the value in a signed 32-bit
/// permyriad, so values below that precision or above that range are omitted.
fn cpu_cores_to_percent(cores: &str) -> Option<String> {
    let cores: f64 = cores.trim().parse().ok()?;
    if !cores.is_finite() || cores <= 0.0 {
        return None;
    }
    let hundredths = (cores * 10_000.0).round();
    if !(1.0..=i32::MAX as f64).contains(&hundredths) {
        return None;
    }
    format_cpu_quota_hundredths(hundredths as u32)
}

fn format_cpu_quota_hundredths(hundredths: u32) -> Option<String> {
    let whole = hundredths / 100;
    let fraction = hundredths % 100;
    if fraction == 0 {
        Some(format!("{whole}%"))
    } else if fraction.is_multiple_of(10) {
        Some(format!("{whole}.{}%", fraction / 10))
    } else {
        Some(format!("{whole}.{fraction:02}%"))
    }
}

/// Resolve `[sandbox.limits] cpu_total` into an aggregate `CPUQuota` percent for
/// [`CPU_SLICE`]. `"auto"` ⇒ leave 2 cores free (`max(1, ncpu-2)`); empty /
/// `"off"` / `"none"` ⇒ no aggregate cap; otherwise treated as cores. `ncpu` is
/// passed in so the mapping stays pure/testable. Callers pass `"auto"` for an
/// unset (`None`) config value — the aggregate cap is on by default.
pub fn resolve_cpu_total(value: &str, ncpu: usize) -> Option<String> {
    let v = value.trim();
    if v.is_empty() || v.eq_ignore_ascii_case("off") || v.eq_ignore_ascii_case("none") {
        return None;
    }
    if v.eq_ignore_ascii_case("auto") {
        let cores = ncpu.saturating_sub(2).max(1);
        return cpu_cores_to_percent(&cores.to_string());
    }
    cpu_cores_to_percent(v)
}

/// A systemd memory value (`"56G"`, `"512m"`, or the raw byte count
/// `systemctl show` reports back) as bytes.
///
/// Needed because the two spellings are the *same* value: config says `56g`,
/// the unit reports `60129542144`, and comparing them as strings makes every
/// correctly-applied memory cap look like drift. `None` for `infinity`,
/// percentages and junk — nothing to compare, which doctor reports as such.
pub fn mem_bytes(value: &str) -> Option<u64> {
    let v = value.trim();
    if v.is_empty() || v.eq_ignore_ascii_case("infinity") {
        return None;
    }
    if v.chars().all(|c| c.is_ascii_digit()) {
        // TWO GATES MEET HERE, and they want opposite things. Clippy's
        // `manual_ok_err` wants `v.parse().ok()`; the ignored-result ratchet
        // greps for that spelling followed by a semicolon and flags the file.
        // The expanded `match` satisfies the ratchet, so silence clippy on this
        // one statement rather than pinning a whole file for a false positive.
        #[allow(clippy::manual_ok_err)]
        return match v.parse() {
            Ok(bytes) => Some(bytes),
            // Doesn't fit a u64 — nothing meaningful to compare, so it lands in
            // the same bucket as `infinity`/percentages/junk above.
            Err(_) => None,
        };
    }
    let norm = systemd_bytes(v)?;
    let (num, unit) = norm.split_at(norm.len() - 1);
    let mult: u64 = match unit {
        "K" => 1 << 10,
        "M" => 1 << 20,
        "G" => 1 << 30,
        "T" => 1 << 40,
        _ => return None,
    };
    let num: f64 = num.parse().ok()?;
    Some((num * mult as f64).round() as u64)
}

/// Render a byte count the way `[sandbox.limits]` spells one, so doctor's
/// "live" line reads like the config it is being compared to (`56G`, not
/// `60129542144`). Falls back to the raw count when it isn't a whole unit.
pub fn format_mem_bytes(bytes: u64) -> String {
    for (unit, mult) in [
        ("T", 1u64 << 40),
        ("G", 1 << 30),
        ("M", 1 << 20),
        ("K", 1 << 10),
    ] {
        if bytes >= mult && bytes.is_multiple_of(mult) {
            return format!("{}{unit}", bytes / mult);
        }
    }
    bytes.to_string()
}

/// Turn a systemd `CPUQuotaPerSecUSec=` value — what `systemctl show` reports
/// for a slice's **live** `CPUQuota` — back into the percentage spelling
/// [`resolve_cpu_total`] produces, so `thegn doctor` can compare configured
/// against in-effect and flag drift.
///
/// systemd renders the property as a timespan (`"6s"`, `"1s 500ms"`,
/// `"400ms"`), or `"infinity"` when no quota is set. `None` for infinity and for
/// anything unparseable — doctor then reports "no live quota" rather than
/// inventing one. Pure so the round-trip is unit-tested.
pub fn quota_usec_to_percent(value: &str) -> Option<String> {
    let v = value.trim();
    if v.is_empty() || v.eq_ignore_ascii_case("infinity") {
        return None;
    }
    let usec = parse_systemd_timespan_usec(v)?;
    // 1 second of CPU per second == 100%. The unit property is in usec, so
    // each hundredth of a percent is 100 usec.
    let hundredths = u32::try_from(usec / 100).ok()?;
    format_cpu_quota_hundredths(hundredths)
}

/// Sum a systemd timespan (`"1s 500ms"`, `"6s"`, `"2min"`) into microseconds.
/// Only the units systemd uses for a sub-minute-scale quota are accepted; a
/// bare number is microseconds, as `usec_t` renders it.
fn parse_systemd_timespan_usec(v: &str) -> Option<u64> {
    let mut total: u64 = 0;
    let mut any = false;
    for tok in v.split_whitespace() {
        let split = tok.find(|c: char| !c.is_ascii_digit() && c != '.')?;
        let (num, unit) = tok.split_at(split);
        let num: f64 = num.parse().ok()?;
        if !num.is_finite() || num < 0.0 {
            return None;
        }
        // Longest-suffix-first: "ms" must not be read as "m", "min" not as "m".
        let per_unit: f64 = match unit {
            "us" | "usec" => 1.0,
            "ms" | "msec" => 1_000.0,
            "s" | "sec" | "seconds" => 1_000_000.0,
            "min" | "m" => 60_000_000.0,
            "h" | "hr" => 3_600_000_000.0,
            _ => return None,
        };
        total = total.checked_add((num * per_unit).round() as u64)?;
        any = true;
    }
    any.then_some(total)
}

/// Resolve `[sandbox.limits] memory_total` into an aggregate `MemoryHigh` value
/// for [`CPU_SLICE`]. Empty / `"off"` / `"none"` ⇒ no aggregate memory cap,
/// which is also the default (unlike `cpu_total`, there is no `"auto"` — there
/// is no defensible fraction of a machine's RAM to claim without being told).
/// Systemd accepts byte sizes, bare byte counts, and percentages of installed
/// memory. Sizes are normalized to uppercase units; percentages are preserved.
pub fn resolve_memory_total(value: &str) -> Option<String> {
    let v = value.trim();
    if v.is_empty() || v == "0" || v.eq_ignore_ascii_case("off") || v.eq_ignore_ascii_case("none") {
        return None;
    }
    if let Some(percent) = v.strip_suffix('%') {
        // systemd's parse_percent accepts canonical decimal integers only;
        // Rust's float parser also accepts exponent notation such as `5e1`.
        if percent.is_empty()
            || (percent.len() > 1 && percent.starts_with('0'))
            || !percent.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        let percent = percent.parse::<u32>().ok()?;
        if percent == 0 {
            return None;
        }
        return (percent <= 100).then(|| v.to_string());
    }
    systemd_mem_arg(v)
}

/// A `[sandbox.limits]` memory value as **systemd** spells it.
///
/// The two backends disagree about case and this is not cosmetic: OCI's
/// `--memory` takes `512m`/`2g`, which is also the style `config.toml.example`
/// documents — and systemd rejects it outright (`Failed to parse MemoryHigh=
/// value '56g': Invalid argument`). `systemctl set-property` applies its
/// properties as ONE transaction, so a single lowercase suffix does not merely
/// drop the memory cap: it voids the `CPUQuota` and the weights in the same
/// call, leaving a slice that looks configured and bounds nothing. That is
/// exactly how the aggregate cap silently sat at its stale value while
/// `thegn doctor` cheerfully reported the configured one.
///
/// So normalize rather than ask the user to know which backend they are on:
/// uppercase the unit, accept the `kb`/`mb`/`gb` spellings, and pass a bare
/// byte count through. `None` for anything that isn't a size, so junk config
/// omits one property instead of poisoning the whole transaction.
fn systemd_bytes(value: &str) -> Option<String> {
    let v = value.trim();
    if v.is_empty() {
        return None;
    }
    let digits_end = v.find(|c: char| !c.is_ascii_digit() && c != '.')?;
    let (num, unit) = v.split_at(digits_end);
    if num.is_empty() || num.parse::<f64>().is_err() {
        // No digits at all, or a malformed number — not a size.
        return None;
    }
    let unit = match unit.trim().to_ascii_uppercase().as_str() {
        "K" | "KB" => "K",
        "M" | "MB" => "M",
        "G" | "GB" => "G",
        "T" | "TB" => "T",
        _ => return None,
    };
    Some(format!("{num}{unit}"))
}

/// `systemd_bytes` with a passthrough for a bare byte count, for the argv
/// builders: `MemoryMax=1073741824` is as valid as `MemoryMax=1G`.
fn systemd_mem_arg(value: &str) -> Option<String> {
    let v = value.trim();
    if v.is_empty() {
        return None;
    }
    if v.chars().all(|c| c.is_ascii_digit()) {
        return v.parse::<u64>().ok().map(|_| v.to_string());
    }
    systemd_bytes(v)
}

/// Default per-pane `MemoryHigh`, as a share of the pane's `MemoryMax`.
const DEFAULT_MEMORY_HIGH: &str = "85%";
/// Default per-pane `MemorySwapMax` when a per-pane `memory` cap is set.
const DEFAULT_MEMORY_SWAP: &str = "4G";

fn is_off(v: &str) -> bool {
    v.is_empty() || v.eq_ignore_ascii_case("off") || v.eq_ignore_ascii_case("none")
}

/// Resolve `[sandbox.limits] memory_high` for a pane: a size (`"20g"`, passed
/// through normalized) or a percentage of the pane's `memory` (`"85%"`, rendered
/// as a byte count). Unset defaults to 85% when `memory` is set; `"off"`/`""`
/// disables. `None` for junk, a percentage with no resolvable `memory`, or a
/// percentage outside `(0, 100]`, so one bad value omits one property instead
/// of poisoning the whole `systemd-run` transaction.
pub fn resolve_memory_high(limits: &SandboxLimits) -> Option<String> {
    let memory = limits.memory.as_deref().and_then(systemd_mem_arg);
    let raw = match limits.memory_high.as_deref() {
        Some(v) => v.trim(),
        None => {
            memory.as_ref()?;
            DEFAULT_MEMORY_HIGH
        }
    };
    if is_off(raw) {
        return None;
    }
    if let Some(pct) = raw.strip_suffix('%') {
        let pct: f64 = pct.trim().parse().ok()?;
        if !(pct > 0.0 && pct <= 100.0) {
            return None;
        }
        let max = mem_bytes(&memory?)?;
        let high = (max as f64 * pct / 100.0).floor() as u64;
        return (high > 0).then(|| high.to_string());
    }
    systemd_mem_arg(raw)
}

/// Resolve `[sandbox.limits] memory_swap` for a pane. Unset defaults to `4G`
/// when `memory` is set (and to nothing otherwise); `"off"`/`""`/`"none"`
/// leaves swap unbounded; `"0"` forbids swap.
pub fn resolve_memory_swap(limits: &SandboxLimits) -> Option<String> {
    let raw = match limits.memory_swap.as_deref() {
        Some(v) => v.trim(),
        None => {
            limits.memory.as_deref().and_then(systemd_mem_arg)?;
            DEFAULT_MEMORY_SWAP
        }
    };
    if is_off(raw) {
        return None;
    }
    systemd_mem_arg(raw)
}

/// Resolve `[sandbox.limits] memory_swap_total` into an aggregate
/// `MemorySwapMax` for [`CPU_SLICE`]. Opt-in: unset/`"off"`/`""` means none.
pub fn resolve_memory_swap_total(value: &str) -> Option<String> {
    let v = value.trim();
    if is_off(v) {
        return None;
    }
    systemd_mem_arg(v)
}

/// The pane-only `-p` properties for the high-water mark and swap cap.
fn pane_memory_props(limits: &SandboxLimits) -> Vec<String> {
    let mut v = Vec::new();
    if let Some(h) = resolve_memory_high(limits) {
        v.extend(["-p".into(), format!("MemoryHigh={h}")]);
    }
    if let Some(s) = resolve_memory_swap(limits) {
        v.extend(["-p".into(), format!("MemorySwapMax={s}")]);
    }
    v
}

/// Whether a pane should join the aggregate [`CPU_SLICE`]. Unset (`None`) means
/// "auto" — on by default; only an explicit `"off"`/`"none"`/`""` disables it.
fn slice_enabled(limits: &SandboxLimits) -> bool {
    match limits.cpu_total.as_deref() {
        None => true,
        Some(v) => {
            let v = v.trim();
            !(v.is_empty() || v.eq_ignore_ascii_case("off") || v.eq_ignore_ascii_case("none"))
        }
    }
}

/// The extra `systemd-run` properties for the Systemd backend's own argv (it is
/// already a `systemd-run --user` line, so the cap rides inline — no scope wrap):
/// `--slice=<CPU_SLICE>` for the aggregate, plus per-pane `CPUQuota`/`MemoryMax`.
pub(crate) fn systemd_cap_args(limits: &SandboxLimits) -> Vec<String> {
    let mut v = Vec::new();
    if slice_enabled(limits) {
        v.push(format!("--slice={CPU_SLICE}"));
    }
    if let Some(q) = limits.cpu.as_deref().and_then(cpu_cores_to_percent) {
        v.extend(["-p".into(), format!("CPUQuota={q}")]);
    }
    if let Some(m) = limits.memory.as_deref().and_then(systemd_mem_arg) {
        v.extend(["-p".into(), format!("MemoryMax={m}")]);
        // Interactive pane: an OOM kill takes the offender, not the shell.
        v.extend(["-p".into(), "OOMPolicy=continue".into()]);
    }
    v.extend(pane_memory_props(limits));
    v
}

/// Entry point from `sandbox::enter_argv`: cap the composed pane argv using the
/// probed host mechanism. A no-op unless the backend is a local host-toolchain
/// shell with something to enforce.
pub(crate) fn wrap_pane_argv(spec: &SandboxSpec, argv: Vec<String>) -> Vec<String> {
    wrap_argv_role(spec, argv, false)
}

/// Like `wrap_pane_argv`, for a sandboxed background job (sealed gate, stage
/// executor, queue agent): background caps only, and any pane-only `-p`
/// properties the Systemd backend wrote inline are peeled back off.
pub(crate) fn wrap_background_entry_argv(spec: &SandboxSpec, argv: Vec<String>) -> Vec<String> {
    wrap_argv_role(spec, argv, true)
}

/// Remove the pane-only properties (`CPUQuota`, `OOMPolicy=continue`,
/// `MemoryHigh`, `MemorySwapMax`) from an inline `systemd-run` property list.
fn strip_pane_only_props(argv: Vec<String>) -> Vec<String> {
    if argv.first().map(String::as_str) != Some("systemd-run") {
        return argv;
    }
    let end = argv.iter().position(|w| w == "--").unwrap_or(argv.len());
    let pane_only = |w: &str| {
        ["CPUQuota=", "MemoryHigh=", "MemorySwapMax="]
            .iter()
            .any(|p| w.starts_with(p))
            || w == "OOMPolicy=continue"
    };
    let mut out = Vec::with_capacity(argv.len());
    let mut i = 0;
    while i < argv.len() {
        if i < end && argv[i] == "-p" && argv.get(i + 1).is_some_and(|w| pane_only(w)) {
            i += 2;
            continue;
        }
        out.push(argv[i].clone());
        i += 1;
    }
    out
}

fn wrap_argv_role(spec: &SandboxSpec, argv: Vec<String>, background: bool) -> Vec<String> {
    let role = if background {
        CapRole::Background
    } else {
        CapRole::Pane
    };
    let argv = if background {
        strip_pane_only_props(argv)
    } else {
        argv
    };
    let argv_original = argv.clone();
    let bus_env = scope_bus_env_with_overlay(&spec.env);
    let facts = detect_cap_facts();
    // The scope's explicit environment is the same environment used to decide
    // whether `systemd-run --user` can reach the user manager. In particular,
    // do not trust a cached positive probe after a caller has scrubbed env.
    let mut mechanism = cpu_cap_for_scope_env(facts, bus_env.as_ref());
    if background
        && mechanism == CpuCap::ScopeHard
        && !bus_env
            .as_ref()
            .is_some_and(background_scope_usable_with_env)
    {
        mechanism = if facts.nice {
            CpuCap::NiceSoft
        } else {
            CpuCap::None
        };
    }
    let wrapped = cap_prefix(
        spec.backend,
        spec.placement.is_local(),
        &spec.limits,
        argv,
        mechanism,
        role,
    );
    let wrapped = if has_systemd_scope(&wrapped) {
        bus_env
            .as_ref()
            .map(|env| keep_bus_for_scope_only(wrapped.clone(), env))
            .unwrap_or(wrapped)
    } else {
        wrapped
    };
    pane_wrap_or_plain(wrapped, argv_original, false)
}

fn pane_wrap_or_plain(
    wrapped: Vec<String>,
    original: Vec<String>,
    scope_unusable: bool,
) -> Vec<String> {
    if wrapped.first().map(String::as_str) == Some("systemd-run") && scope_unusable {
        original
    } else {
        wrapped
    }
}

/// Wrap a provider-backed pane argv with the same CPU/memory policy used by a
/// local host-toolchain pane. Provider implementations must use this narrow
/// pure adapter instead of inventing a second resource-limit path.
pub fn wrap_provider_pane_argv(
    argv: Vec<String>,
    limits: &SandboxLimits,
    mechanism: CpuCap,
) -> Vec<String> {
    cap_prefix(Backend::None, true, limits, argv, mechanism, CapRole::Pane)
}

/// Peel the [`CpuCap::ScopeHard`] prefix back off a capped argv, yielding the
/// argv that actually enters the sandbox. Returns `argv` unchanged when there
/// is no cap prefix.
///
/// A resource ceiling is not containment, and conflating the two broke both
/// directions of the containment label. `wrap_pane_argv` prepends
/// `systemd-run --scope …` to host-toolchain backends (bwrap has no cgroup
/// mechanism of its own), so the composed argv reads
/// `systemd-run … -- bwrap … -- <shell>`. `sandbox_truth::observed` returns on
/// the FIRST runtime word it recognizes, so it saw `systemd-run` and never
/// reached `bwrap`: every bwrap pane was reported as a degraded fallback to
/// `systemd` (and on the terminal path, `panes.rs` acts on that verdict by
/// discarding the sandbox wrap — a false report there costs real containment).
/// The same prefix on an UNCAPPED host shell produced the opposite lie:
/// `wrap_uncontained_pane_argv` caps a bare `bash -lc`, and that argv also read
/// as `systemd`, claiming a boundary that was never there.
///
/// `--scope` is the discriminator, and it is exact: the cap runs the pane in a
/// transient *scope*, while the Systemd *backend* runs it as a transient unit
/// (`--pty`, no `--scope`) — and `cap_prefix` refuses to stack on an argv that
/// already begins with `systemd-run`, so a `--scope` in this position can only
/// be ours. Stripping therefore can never erase a real systemd sandbox.
pub fn strip_pane_cap(argv: &[String]) -> &[String] {
    // `keep_bus_for_scope_only` hands the outer `systemd-run --user` client the
    // user-manager variables through an `env VAR=… systemd-run …` prefix and
    // unsets them again inside the scope (`env -u … -u … <inner>`). That is the
    // shape every scope-capped pane takes when a user manager is reachable, so
    // it must peel exactly like the bare form — otherwise `observed` stops at
    // `systemd-run` and a bwrap pane reads as a degraded `systemd` fallback.
    let bus_prefix = scope_bus_prefix_len(argv);
    let capped = &argv[bus_prefix..];
    if capped.first().map(String::as_str) != Some("systemd-run") {
        return argv;
    }
    let Some(sep) = capped.iter().position(|w| w == "--") else {
        return argv;
    };
    if !capped[..sep].iter().any(|w| w == "--scope") {
        return argv;
    }
    let mut inner = &capped[sep + 1..];
    if bus_prefix > 0
        && inner.len() > SCOPE_INNER_UNSET.len()
        && inner
            .iter()
            .zip(SCOPE_INNER_UNSET)
            .all(|(word, unset)| word == unset)
    {
        inner = &inner[SCOPE_INNER_UNSET.len()..];
    }
    // Defensive: a prefix with nothing after it is not something we produced,
    // and returning an empty argv would read as "no containment".
    if inner.is_empty() { argv } else { inner }
}

/// Length of the `env XDG_RUNTIME_DIR=… DBUS_SESSION_BUS_ADDRESS=…` prefix that
/// `keep_bus_for_scope_only` puts in front of `systemd-run`, or 0 when `argv`
/// does not start with exactly that shape.
fn scope_bus_prefix_len(argv: &[String]) -> usize {
    if argv.first().map(String::as_str) != Some("env") {
        return 0;
    }
    let assignments = argv[1..]
        .iter()
        .take_while(|word| {
            word.starts_with("XDG_RUNTIME_DIR=") || word.starts_with("DBUS_SESSION_BUS_ADDRESS=")
        })
        .count();
    if assignments == 0 || argv.get(1 + assignments).map(String::as_str) != Some("systemd-run") {
        return 0;
    }
    1 + assignments
}

/// Peel the [`CpuCap::NiceSoft`] prefix back off a capped argv, yielding the
/// argv that actually enters the sandbox. Returns `argv` unchanged when there
/// is no cap prefix.
///
/// A priority ceiling is not containment, so observation must see through the
/// prefix to the command it wraps. The match is exact because a user's own
/// `nice -n 5 …` (or any other nice level) is not a prefix thegn produced.
pub fn strip_soft_cap(argv: &[String]) -> &[String] {
    let nice_start = if argv.first().map(String::as_str) == Some("ionice")
        && argv.get(1).map(String::as_str) == Some("-c3")
    {
        2
    } else {
        0
    };
    let nice_level = CPU_NICE.to_string();
    if argv.get(nice_start).map(String::as_str) != Some("nice")
        || argv.get(nice_start + 1).map(String::as_str) != Some("-n")
        || argv.get(nice_start + 2).map(String::as_str) != Some(nice_level.as_str())
        || nice_start + 3 >= argv.len()
    {
        return argv;
    }
    &argv[nice_start + 3..]
}

/// Peel whichever exclusive CPU-cap prefix the pane wrapper emitted.
///
/// When it adds a cap, `cap_prefix` emits either the hard `systemd-run` prefix
/// or the soft `nice` prefix (optionally preceded by `ionice`), never both, and
/// does not add a prefix to an argv that already starts with `systemd-run`.
/// Since `nice` and `ionice` exec their argument, peeling a soft prefix only
/// reveals the real program and cannot erase a sandbox boundary.
pub fn strip_cap(argv: &[String]) -> &[String] {
    strip_soft_cap(strip_pane_cap(argv))
}

/// How many parallel build jobs a pane should ask for, from its own CPU ceiling.
///
/// `CARGO_BUILD_JOBS` is per-INVOCATION, so N worktrees each claim the whole
/// machine independently — the amplification behind ~67 concurrent compilers on
/// a 24-core box. A pane that is capped at 8 cores has no use for more than 8
/// build jobs: past that it is only paying context-switch and peak-RSS cost for
/// work the cgroup will throttle anyway.
///
/// Driven by `[sandbox.limits] cpu` rather than a new toggle, because that key
/// already *is* the per-pane ceiling — one number, one meaning. `None` when it
/// is unset (nothing to derive from) so the pane's own environment decides, as
/// it does today.
///
/// Advisory: the dev shell yields to an existing value, so an explicit
/// `CARGO_BUILD_JOBS=20 just build` still wins.
pub fn cargo_jobs_for(limits: &SandboxLimits) -> Option<usize> {
    let cores: f64 = limits.cpu.as_deref()?.trim().parse().ok()?;
    if !cores.is_finite() || cores <= 0.0 {
        return None;
    }
    // Floor, but never below 1: half a core still has to be able to build.
    Some((cores.floor() as usize).max(1))
}

/// Cap an **uncontained** local pane — one with no sandbox spec at all.
///
/// The ceiling used to ride the sandbox path exclusively, and that conflated two
/// separate things: **capping is not sandboxing.** A pane whose backend resolved
/// to `host`/`none` — no container runtime installed, or one configured off — has
/// no kernel boundary, but it still runs builds and still needs a resource
/// ceiling. It got none, so `thegn.slice` sat correctly configured and empty
/// while every pane and its compilers ran uncapped beside it.
///
/// This is also why `cap_prefix`'s `Backend::None` arm looked like dead code:
/// `sandbox::resolve_placed` returns `None` for `none + local` (that combination
/// *means* "the caller's plain host shell"), so `enter_argv` never runs for it
/// and the arm was never reached. The arm was not dead — it simply had no
/// caller. This is that caller.
///
/// Fail-safe, like [`wrap_background_argv`]: an unpublished policy or a
/// `systemd-run` that cannot create a scope here means the pane runs exactly as
/// it did before. A pane that fails to spawn is far worse than an uncapped one.
///
/// Callers must be off the event loop — the usability probe spawns.
pub fn wrap_uncontained_pane_argv(argv: Vec<String>) -> Vec<String> {
    let Some(limits) = BACKGROUND_LIMITS.get() else {
        return argv;
    };
    let bus_env = current_scope_bus_env();
    let mech = cpu_cap_for_scope_env(detect_cap_facts(), bus_env.as_ref());
    let wrapped = cap_prefix(
        Backend::None,
        true,
        limits,
        argv.clone(),
        mech,
        CapRole::Pane,
    );
    if wrapped.first().map(String::as_str) == Some("systemd-run") {
        let Some(bus_env) = bus_env else {
            return argv;
        };
        if !background_scope_usable_with_env(&bus_env) {
            return argv;
        }
        return keep_bus_for_scope_only(wrapped, &bus_env);
    }
    wrapped
}

/// The resolved `[sandbox.limits]`, published once by whichever entry point
/// loaded the config (`main`, for both the compositor and every CLI verb).
///
/// Background jobs are wrapped deep inside the merge/agent call graph, whose
/// functions carry only `[merge_queue]` config — and threading the whole
/// resource policy through `run_fold`/`attempt_land`/`bisect_offender` and their
/// eighteen call sites to reach two spawns is not a trade worth making. Unset is
/// meaningful: a process that never published (a unit test) gets NO wrapping, so
/// the gate tests stay hermetic instead of picking up the developer's own
/// `~/.config/thegn/config.toml` and spawning real scopes.
static BACKGROUND_LIMITS: OnceLock<SandboxLimits> = OnceLock::new();

/// Publish the resource policy for background-job wrapping. Idempotent; the
/// first call wins.
pub fn publish_background_limits(limits: SandboxLimits) {
    // `get_or_init` rather than `set`: same first-publish-wins semantics without
    // a Result to discard.
    BACKGROUND_LIMITS.get_or_init(|| limits);
}

/// Does `systemd-run --user --scope` actually work here? Cap detection
/// establishes that the binary exists and that cgroup `cpu` is delegated, which
/// is necessary but not sufficient — the user manager still has to accept the
/// transient unit.
///
/// This matters more for a background job than for a pane. If the wrapper fails,
/// the inner command never runs and `cmd.output()` reports the *wrapper's*
/// non-zero exit, which the fold gate cannot tell apart from "the test suite
/// failed" — so a broken cap would silently blame a perfectly good branch. That
/// is a worse bug than the one capping exists to fix, so pay one `true` spawn per
/// bus environment (cached for `SCOPE_PROBE_TTL`) to be sure. Blocking callers
/// probe; the control API path only reads a fresh verdict and falls back
/// promptly while the probe is cold or in flight.
fn background_scope_usable() -> bool {
    current_scope_bus_env().is_some_and(|bus_env| background_scope_usable_with_env(&bus_env))
}

fn background_scope_usable_with_env(bus_env: &ScopeBusEnv) -> bool {
    scope_usable_cached(bus_env, || {
        probe_scope_with_command(bus_env, "systemd-run", SCOPE_PROBE_TIMEOUT)
    })
}

/// A control request never probes: it uses a fresh cached verdict for this bus
/// environment, or reports the scope unusable so the caller falls back promptly.
/// The cache lock is never held across a probe, so this never waits on one.
fn scope_probe_for_control_request(bus_env: &ScopeBusEnv) -> bool {
    scope_probe_for_control_request_with(scope_probe_cache(), bus_env)
}

fn scope_probe_for_control_request_with(cache: &ScopeProbeCache, bus_env: &ScopeBusEnv) -> bool {
    cached_scope_probe(cache, bus_env, Instant::now()).unwrap_or(false)
}

fn probe_scope_with_command(bus_env: &ScopeBusEnv, systemd_run: &str, timeout: Duration) -> bool {
    let mut argv = vec!["env".to_string()];
    if let Some(runtime_dir) = &bus_env.runtime_dir {
        argv.push(format!("XDG_RUNTIME_DIR={runtime_dir}"));
    }
    if let Some(bus_address) = &bus_env.bus_address {
        argv.push(format!("DBUS_SESSION_BUS_ADDRESS={bus_address}"));
    }
    argv.extend(
        [
            systemd_run,
            "--user",
            "--scope",
            "--quiet",
            "--collect",
            "--expand-environment=no",
            "--",
            "env",
            "-u",
            "XDG_RUNTIME_DIR",
            "-u",
            "DBUS_SESSION_BUS_ADDRESS",
            "true",
        ]
        .into_iter()
        .map(str::to_string),
    );
    crate::sandbox::status_with_timeout(&argv, timeout).unwrap_or(false)
}

/// Forget a cached user-manager scope check for the manager that was used to
/// compose a launch. The key is carried with the launch so later environment
/// changes cannot invalidate a different manager's result.
pub fn invalidate_scope_probe_for(key: &ScopeProbeKey) {
    forget_scope_probe(scope_probe_cache(), key);
}

fn scope_launch_attempt_with<T, E>(
    cache: &ScopeProbeCache,
    key: Option<&ScopeProbeKey>,
    launch: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    let result = launch();
    if result.is_err()
        && let Some(key) = key
    {
        forget_scope_probe(cache, key);
    }
    result
}

/// Run a scope-backed launch and invalidate its manager's probe if launch
/// setup fails. The key must be the manager used to compose the launch.
pub fn scope_launch_attempt<T, E>(
    key: Option<&ScopeProbeKey>,
    launch: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    scope_launch_attempt_with(scope_probe_cache(), key, launch)
}

/// Forget the cached user-manager scope check after a scope could not be
/// launched. The next open will check the current manager again.
pub fn invalidate_scope_probe() {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .and_then(|value| value.into_string().ok())
        .filter(|value| !value.is_empty());
    let bus_address = std::env::var_os("DBUS_SESSION_BUS_ADDRESS")
        .and_then(|value| value.into_string().ok())
        .filter(|value| !value.is_empty());
    let bus_env = ScopeBusEnv {
        runtime_dir,
        bus_address,
    };
    forget_scope_probe(scope_probe_cache(), &bus_env);
}

/// Wrap a thegn-spawned **background job** — the merge-queue gate, an agent
/// handoff — so it joins the same aggregate [`CPU_SLICE`] an interactive pane
/// does.
///
/// These are the heaviest things thegn starts (`gate_command` is typically a
/// full test suite) and they used to escape every ceiling: they are spawned
/// straight from the thegn process, which lives in whatever cgroup thegn was
/// launched into, so the aggregate cap bounded the panes and then this ran on
/// top of it. Same mechanism ladder as an interactive pane.
///
/// **It gets the slice and `MemoryMax`, but NOT the per-pane `CPUQuota`** — see
/// `CapRole`. The aggregate slice is already the ceiling for everything thegn
/// runs; `[sandbox.limits] cpu` is a tab's share of the machine, and applying it
/// here quietly ran full gate builds on a fraction of the cores on a box that
/// had already reserved the rest for exactly this.
///
/// Fail-safe in both directions: no published policy, or a scope wrapper that
/// doesn't work here, means the job runs exactly as it did before. Capping is an
/// optimization; running the command is the contract.
///
/// Callers must be off the event loop — the probe spawns.
pub fn wrap_background_argv(argv: Vec<String>) -> Vec<String> {
    wrap_background_argv_reporting(argv).0
}

/// How a background/control argv was wrapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundWrap {
    /// Joined the aggregate systemd slice.
    Wrapped,
    /// The process did not join the aggregate systemd slice.
    NotInSlice,
    /// The caller declared the argv already capped.
    AlreadyCapped,
    /// No resource policy was published.
    NoPolicy,
    /// A policy is published but `systemd-run --user --scope` does not work here.
    ScopeUnusable,
}

fn background_wrap_outcome(
    already_capped: bool,
    has_policy: bool,
    wraps_with_scope: bool,
    scope_usable: bool,
    joins_shared_slice: bool,
) -> BackgroundWrap {
    if already_capped {
        BackgroundWrap::AlreadyCapped
    } else if !has_policy {
        BackgroundWrap::NoPolicy
    } else if wraps_with_scope && !scope_usable {
        BackgroundWrap::ScopeUnusable
    } else if !wraps_with_scope || !joins_shared_slice {
        BackgroundWrap::NotInSlice
    } else {
        BackgroundWrap::Wrapped
    }
}

fn background_wrap_outcome_for_argv(
    already_capped: bool,
    has_policy: bool,
    argv: &[String],
    scope_usable: bool,
) -> BackgroundWrap {
    let wraps_with_scope = has_systemd_scope(argv);
    let joins_shared_slice = argv
        .iter()
        .any(|arg| arg.strip_prefix("--slice=") == Some(CPU_SLICE));
    background_wrap_outcome(
        already_capped,
        has_policy,
        wraps_with_scope,
        scope_usable,
        joins_shared_slice,
    )
}

/// Like [`wrap_background_argv`], and report whether the aggregate cap applied.
///
/// Callers must be off the event loop — the scope usability probe can spawn.
pub fn wrap_background_argv_reporting(argv: Vec<String>) -> (Vec<String>, BackgroundWrap) {
    wrap_reporting_inner(argv, false, None, false, None, true, true)
}

/// Wrap an argv the **control plane** is about to spawn (the pane daemon's
/// `sessions.open`), so an API-opened session joins the same aggregate ceiling
/// as everything else thegn starts.
///
/// This closes a real escape. A compositor-opened pane is capped because its
/// argv was already wrapped by `sandbox::enter_argv` before the `OpenSpec` was
/// built; a session opened *directly* against the control API — by the CLI, a
/// thin client, or a supervising agent — went straight to the PTY with nothing
/// in front of it. A fleet spawned that way was the one thing on the box with
/// no limit at all.
///
/// Like the background path it takes the slice and `MemoryMax` but not the
/// per-pane `CPUQuota` (`CapRole::Background`): a control-API session is
/// thegn's own work inside the aggregate ceiling, not a tab competing with the
/// other tabs for the machine.
///
/// `already_capped` is the caller's explicit declaration, never a guess.
/// Sniffing the argv would be unreliable in both directions: a user's
/// `[[agents]]` entry of `nice -n 5 claude` reads as already-capped, while a
/// genuinely `systemd-run`-wrapped argv is handled inside `cap_prefix` anyway.
///
/// Fail-safe like the background path: with no published policy, or a scope
/// wrapper that does not work here, the argv runs exactly as it would have.
///
/// Reads a recent scope verdict without probing; cold or expired verdicts use
/// the soft/no-cap fallback so a daemon request never waits on the probe.
pub fn wrap_control_argv(argv: Vec<String>, already_capped: bool) -> Vec<String> {
    wrap_control_argv_reporting(argv, already_capped).0
}

/// Like [`wrap_control_argv`], and report whether the aggregate cap applied.
///
/// Reads a recent scope verdict without probing; cold or expired verdicts use
/// the soft/no-cap fallback so a daemon request never waits on the probe.
pub fn wrap_control_argv_reporting(
    argv: Vec<String>,
    already_capped: bool,
) -> (Vec<String>, BackgroundWrap) {
    // Control API calls can arrive before startup finishes warming the probe.
    // They must never spend the probe deadline on a daemon async worker.
    wrap_reporting_inner(argv, already_capped, None, false, None, false, true)
}

/// Like [`wrap_control_argv_reporting`], using the launch environment overlay
/// and returning the manager key associated with a scope wrapper.
pub fn wrap_control_argv_reporting_for_env(
    argv: Vec<String>,
    already_capped: bool,
    env: &[(String, String)],
) -> (Vec<String>, BackgroundWrap, Option<ScopeProbeKey>) {
    let bus_env = scope_bus_env_with_overlay(env);
    let (wrapped, outcome) = wrap_reporting_inner(
        argv,
        already_capped,
        None,
        false,
        Some(bus_env.clone()),
        false,
        true,
    );
    let wrapped = match (has_systemd_scope(&wrapped), bus_env.as_ref()) {
        (true, Some(bus_env)) => keep_bus_for_scope_only(wrapped, bus_env),
        _ => wrapped,
    };
    let key = has_systemd_scope(&wrapped)
        .then(|| scope_probe_key_for_argv(&wrapped, env))
        .flatten();
    (wrapped, outcome, key)
}

/// Like [`wrap_control_argv`], for an argv written by a caller on another
/// machine.
///
/// An argv that already looks like thegn's own scope wrapper is wrapped anyway:
/// thegn did not compose it, so it proves nothing about a cap. The scope is
/// asked of this process's own user manager, never of one named in the caller's
/// environment. As for every control launch, the argv comes back unchanged when
/// no policy is published or this host has no way to apply one.
pub fn wrap_remote_control_argv(argv: Vec<String>) -> Vec<String> {
    let bus_env = current_scope_bus_env();
    let given = argv.len();
    let (wrapped, _) = wrap_reporting_inner(
        argv,
        false,
        None,
        false,
        Some(bus_env.clone()),
        false,
        false,
    );
    // Only a scope added here gets the bus variables; `systemd-run` words the
    // caller wrote are not rewritten.
    let scope_added =
        wrapped.len() > given && wrapped.first().map(String::as_str) == Some("systemd-run");
    match bus_env {
        Some(bus_env) if scope_added => keep_bus_for_scope_only(wrapped, &bus_env),
        _ => wrapped,
    }
}

/// What a named background scope runs — the attribution popup groups the
/// slice's CPU by this. Only the two heaviest jobs are named; everything else
/// thegn wraps stays an anonymous `run-*.scope`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ScopeKind {
    /// A merge-queue / land gate run.
    Gate,
    /// A queued agent handoff.
    Agent,
}

impl ScopeKind {
    /// The word used in the unit name and as the attribution row label.
    pub fn as_str(self) -> &'static str {
        match self {
            ScopeKind::Gate => "gate",
            ScopeKind::Agent => "agent",
        }
    }

    fn parse(word: &str) -> Option<Self> {
        match word {
            "gate" => Some(ScopeKind::Gate),
            "agent" => Some(ScopeKind::Agent),
            _ => None,
        }
    }
}

/// Names a background job's transient scope so its CPU can be attributed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeTag {
    pub kind: ScopeKind,
    /// The worktree the job belongs to (a path; only its basename is used).
    pub worktree: String,
}

/// Every named scope starts with this; the metrics reader filters on it.
pub const SCOPE_UNIT_PREFIX: &str = "thegn-";

/// Longest slug carried in a unit name (bytes; the slug is ASCII).
pub const SCOPE_SLUG_MAX: usize = 40;

/// The unit-name slug for a worktree: its basename, lowercased, every byte
/// outside `[a-z0-9-]` mapped to `-`, edge dashes trimmed, at most
/// [`SCOPE_SLUG_MAX`] bytes, and never empty (`wt`). Attribution matches a
/// scope back to a worktree by comparing this slug, so both sides use it.
pub fn scope_slug(worktree: &str) -> String {
    let trimmed = worktree.trim_end_matches(['/', '\\']);
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    let mapped: String = base
        .chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let mut slug = mapped.trim_matches('-').to_string();
    slug.truncate(SCOPE_SLUG_MAX);
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        "wt".to_string()
    } else {
        slug.to_string()
    }
}

/// The transient unit name for a tagged background job:
/// `thegn-<kind>-<slug>-<pid>-<seq>`. `pid` + a process-local `seq` make it
/// unique — `systemd-run --unit` refuses a name that is already loaded, and a
/// refused wrapper would read as the job failing.
pub fn scope_unit_name(tag: &ScopeTag, pid: u32, seq: u64) -> String {
    format!(
        "{SCOPE_UNIT_PREFIX}{}-{}-{pid}-{seq}",
        tag.kind.as_str(),
        scope_slug(&tag.worktree)
    )
}

/// Inverse of [`scope_unit_name`]: the kind and slug of a named scope (with or
/// without the `.scope` suffix). `None` for anything thegn did not name.
pub fn parse_scope_unit(name: &str) -> Option<(ScopeKind, String)> {
    let name = name.strip_suffix(".scope").unwrap_or(name);
    let rest = name.strip_prefix(SCOPE_UNIT_PREFIX)?;
    let (kind, rest) = rest.split_once('-')?;
    let kind = ScopeKind::parse(kind)?;
    let (rest, seq) = rest.rsplit_once('-')?;
    let (slug, pid) = rest.rsplit_once('-')?;
    let numeric = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !numeric(seq) || !numeric(pid) || slug.is_empty() {
        return None;
    }
    Some((kind, slug.to_string()))
}

static SCOPE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn next_scope_unit(tag: &ScopeTag) -> String {
    let seq = SCOPE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    scope_unit_name(tag, std::process::id(), seq)
}

/// Like [`wrap_background_argv`], and name the hard-cap scope after `tag` so
/// the attribution popup can say which worktree's gate or agent is burning the
/// slice. The soft `nice` path and the no-policy path are unchanged.
///
/// Callers must be off the event loop — the probe spawns.
pub fn wrap_background_argv_tagged(argv: Vec<String>, tag: &ScopeTag) -> Vec<String> {
    wrap_background_argv_tagged_reporting(argv, tag).0
}

/// Like [`wrap_background_argv_tagged`], and report whether the cap applied.
pub fn wrap_background_argv_tagged_reporting(
    argv: Vec<String>,
    tag: &ScopeTag,
) -> (Vec<String>, BackgroundWrap) {
    wrap_reporting_inner(argv, false, Some(tag), false, None, true, true)
}

/// Like [`wrap_background_argv_tagged_reporting`], for entries whose child
/// environment deliberately removes the session bus variables. The outer
/// systemd client gets the validated host values, while systemd removes them
/// from the inner service environment.
pub fn wrap_background_argv_tagged_scrubbed(argv: Vec<String>, tag: &ScopeTag) -> Vec<String> {
    wrap_reporting_inner(argv, false, Some(tag), true, None, true, true).0
}

fn wrap_reporting_inner(
    argv: Vec<String>,
    already_capped: bool,
    tag: Option<&ScopeTag>,
    scrubbed: bool,
    bus_env_override: Option<Option<ScopeBusEnv>>,
    probe_scope: bool,
    trust_wrapper: bool,
) -> (Vec<String>, BackgroundWrap) {
    if already_capped {
        return (
            argv,
            background_wrap_outcome(true, false, false, false, false),
        );
    }
    let Some(limits) = BACKGROUND_LIMITS.get() else {
        return (
            argv,
            background_wrap_outcome(false, false, false, false, false),
        );
    };
    let host_os = crate::sandbox_backend::host_os();
    if host_os == HostOs::MacOs {
        // There is no cgroup slice on macOS. Keep the nice path as the
        // deterministic fallback, and use taskpolicy only after its real
        // utility-class invocation succeeds on this host.
        let has_policy =
            slice_enabled(limits) || limits.memory.as_deref().and_then(systemd_mem_arg).is_some();
        if !has_policy {
            return (
                argv,
                background_wrap_outcome(false, true, false, false, false),
            );
        }
        if taskpolicy_usable() {
            return (
                macos_background_argv(argv.clone(), true, Vec::new()),
                background_wrap_outcome(false, true, false, false, false),
            );
        }
        if !detect_cap_facts().nice {
            return (
                argv,
                background_wrap_outcome(false, true, false, false, false),
            );
        }
        let nice_wrapped = background_cap(
            limits,
            argv.clone(),
            CpuCap::NiceSoft,
            None,
            trust_wrapper,
        );
        return (
            nice_wrapped,
            background_wrap_outcome(false, true, false, false, false),
        );
    }
    let bus_env = bus_env_override.unwrap_or_else(current_scope_bus_env);
    let facts = detect_cap_facts();
    let mut mech = cpu_cap_for_scope_env(facts, bus_env.as_ref());
    let scope_ready = mech != CpuCap::ScopeHard
        || bus_env.as_ref().is_some_and(|env| {
            if probe_scope {
                background_scope_usable_with_env(env)
            } else {
                scope_probe_for_control_request(env)
            }
        });
    if !scope_ready {
        mech = if facts.nice {
            CpuCap::NiceSoft
        } else {
            return (argv, BackgroundWrap::ScopeUnusable);
        };
    }
    // Only spend a sequence number when the name can actually be used.
    let unit = tag
        .filter(|_| mech == CpuCap::ScopeHard)
        .map(next_scope_unit);
    let wrapped = background_cap(limits, argv.clone(), mech, unit.as_deref(), trust_wrapper);
    let wraps_with_scope = has_systemd_scope(&wrapped);
    // Only the scope path can break the inner command; `nice` cannot.
    let outcome = background_wrap_outcome_for_argv(false, true, &wrapped, scope_ready);
    let wrapped = if wraps_with_scope && scrubbed {
        bus_env
            .as_ref()
            .map(|env| keep_bus_for_scope_only(wrapped.clone(), env))
            .unwrap_or(wrapped)
    } else {
        wrapped
    };
    (wrapped, outcome)
}

/// The background cap for a local host argv. With `trust_wrapper` an argv that
/// already starts with a scope wrapper stays as it is, so thegn's own wrapper is
/// not doubled. An argv thegn did not compose is always wrapped.
fn background_cap(
    limits: &SandboxLimits,
    argv: Vec<String>,
    mech: CpuCap,
    unit: Option<&str>,
    trust_wrapper: bool,
) -> Vec<String> {
    let role = CapRole::Background;
    if trust_wrapper {
        cap_prefix_named(Backend::None, true, limits, argv, mech, role, unit)
    } else {
        cap_prefix_always(limits, argv, mech, role, unit)
    }
}

fn macos_background_argv(argv: Vec<String>, proven: bool, fallback: Vec<String>) -> Vec<String> {
    if proven {
        [
            vec![
                "/usr/sbin/taskpolicy".to_string(),
                "-c".to_string(),
                "utility".to_string(),
            ],
            argv,
        ]
        .concat()
    } else {
        fallback
    }
}

fn taskpolicy_usable() -> bool {
    static USABLE: OnceLock<bool> = OnceLock::new();
    *USABLE.get_or_init(|| {
        let argv = vec![
            "/usr/sbin/taskpolicy".to_string(),
            "-c".to_string(),
            "utility".to_string(),
            "/usr/bin/true".to_string(),
        ];
        crate::sandbox::status_with_timeout(&argv, std::time::Duration::from_secs(2))
            .unwrap_or(false)
    })
}

/// Force the memoized scope probe now, and report whether scopes are usable.
///
/// The probe spawns a real `systemd-run … true`, which has no business
/// happening on a control-API request path. A daemon calls this once at startup
/// away from runtime workers. The result is reused for 15 seconds; later cold
/// or expired probes also need to run away from async request workers.
///
/// Returns the verdict rather than discarding it, so the caller can log what it
/// found — a ceiling that silently isn't there is worth a line in the log.
pub fn warm_scope_probe() -> bool {
    background_scope_usable()
}

/// What kind of thing is being wrapped — which decides whether the **per-pane**
/// `CPUQuota` applies.
///
/// The two are not interchangeable, and treating them as one was a bug.
/// `[sandbox.limits] cpu` is *pane ergonomics*: one tab's `cargo build` should
/// not starve the other tabs, so a pane gets a slice of the machine. A
/// background job — the merge-queue fold gate, an agent handoff, an LSP server,
/// a control-API session — is not competing for a tab; it is thegn's own work,
/// already bounded in aggregate by [`CPU_SLICE`]. Applying the per-pane quota to
/// it silently capped a full gate build at (say) 8 of 24 cores, on top of the
/// aggregate ceiling it was already inside, and the fold gate is the single
/// longest thing thegn runs.
///
/// So: panes get slice + per-pane `CPUQuota`; background jobs get the slice
/// only. **Memory is not split** — `[sandbox.limits] memory` stays on both,
/// because `MemoryMax` is per-process-tree protection against one runaway
/// build eating the box, and that argument applies to a gate build at least as
/// strongly as to a pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CapRole {
    /// An interactive worktree pane: slice + per-pane `CPUQuota` + `MemoryMax`.
    Pane,
    /// A thegn-spawned background/control job: slice + `MemoryMax`, no per-pane
    /// `CPUQuota` (the slice already bounds the aggregate).
    Background,
}

/// Wrap a host-toolchain argv (bwrap / bare shell) so its whole process tree is
/// CPU-capped. Pure over `mech` for testability. Attaches it to the shared
/// [`CPU_SLICE`] (aggregate ceiling) and — for `CapRole::Pane` only, see that
/// type — adds the per-pane `CPUQuota` from `[sandbox.limits] cpu`. Returns
/// `argv` unchanged when there is nothing to enforce, the backend isn't a local
/// host-toolchain shell, or the argv already starts with `systemd-run` (the
/// Systemd backend caps inline).
fn cap_prefix(
    backend: Backend,
    is_local: bool,
    limits: &SandboxLimits,
    argv: Vec<String>,
    mech: CpuCap,
    role: CapRole,
) -> Vec<String> {
    cap_prefix_named(backend, is_local, limits, argv, mech, role, None)
}

/// `cap_prefix` with an optional transient unit name. The name lands only on
/// the [`CpuCap::ScopeHard`] prefix (`--unit=<name>`); `nice` has no unit.
fn cap_prefix_named(
    backend: Backend,
    is_local: bool,
    limits: &SandboxLimits,
    argv: Vec<String>,
    mech: CpuCap,
    role: CapRole,
    unit: Option<&str>,
) -> Vec<String> {
    // OCI carries `--cpus`; Systemd caps inline; remote host-toolchain capping is
    // deferred (needs a remote cgroup probe).
    if !matches!(backend, Backend::Bwrap | Backend::None)
        || !is_local
        || already_has_scope_bus_wrapper(&argv)
        || argv.first().map(String::as_str) == Some("systemd-run")
    {
        return argv;
    }
    cap_prefix_always(limits, argv, mech, role, unit)
}

/// The wrapping half of [`cap_prefix_named`]: it does not look at what `argv`
/// already starts with.
fn cap_prefix_always(
    limits: &SandboxLimits,
    argv: Vec<String>,
    mech: CpuCap,
    role: CapRole,
    unit: Option<&str>,
) -> Vec<String> {
    let per_pane = match role {
        CapRole::Pane => limits.cpu.as_deref().and_then(cpu_cores_to_percent),
        // The slice is the background job's ceiling; the pane quota is not.
        CapRole::Background => None,
    };
    let use_slice = slice_enabled(limits);
    let mem = limits.memory.as_deref().and_then(systemd_mem_arg);
    let pane_mem = role == CapRole::Pane && !pane_memory_props(limits).is_empty();
    if per_pane.is_none() && !use_slice && mem.is_none() && !pane_mem {
        return argv; // nothing configured to enforce
    }
    match mech {
        CpuCap::ScopeHard => {
            let mut v = vec![
                "systemd-run".to_string(),
                "--user".into(),
                "--scope".into(),
                "--quiet".into(),
                "--collect".into(),
            ];
            if let Some(unit) = unit {
                v.push(format!("--unit={unit}"));
            }
            if use_slice {
                v.push(format!("--slice={CPU_SLICE}"));
            }
            if let Some(q) = per_pane {
                v.extend(["-p".into(), format!("CPUQuota={q}")]);
            }
            if let Some(m) = mem {
                v.extend(["-p".into(), format!("MemoryMax={m}")]);
                // Panes keep their shell when one process is OOM-killed;
                // background/gate jobs keep systemd's default (stop the unit).
                if role == CapRole::Pane {
                    v.extend(["-p".into(), "OOMPolicy=continue".into()]);
                }
            }
            // High-water mark and swap cap are pane ergonomics: background/gate
            // jobs keep only MemoryMax (build workloads there want the hard
            // ceiling, not early throttling, and they share the slice's swap cap).
            if role == CapRole::Pane {
                v.extend(pane_memory_props(limits));
            }
            v.push("--".into());
            v.extend(argv);
            v
        }
        CpuCap::NiceSoft => {
            // No cgroup delegation: a hard quota/slice can't be honored, so fall
            // back to priority-only — the machine stays responsive even though
            // the pane isn't hard-capped.
            let mut v = Vec::new();
            if util::have("ionice") {
                v.extend(["ionice".into(), "-c3".into()]);
            }
            v.extend(["nice".into(), "-n".into(), CPU_NICE.to_string()]);
            v.extend(argv);
            v
        }
        CpuCap::None => argv,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(cpu: Option<&str>, mem: Option<&str>, total: Option<&str>) -> SandboxLimits {
        SandboxLimits {
            cpu: cpu.map(str::to_string),
            memory: mem.map(str::to_string),
            cpu_total: total.map(str::to_string),
            memory_total: None,
            memory_high: None,
            memory_swap: None,
            memory_swap_total: None,
        }
    }

    #[test]
    fn scope_wrapper_gets_bus_environment_but_inner_command_does_not() {
        let bus_env = ScopeBusEnv {
            runtime_dir: Some("/runtime/test".into()),
            bus_address: Some("unix:path=/runtime/test/bus".into()),
        };
        let argv = vec![
            "systemd-run".into(),
            "--user".into(),
            "--scope".into(),
            "--".into(),
            "bwrap".into(),
            "${XDG_RUNTIME_DIR}".into(),
            "${DBUS_SESSION_BUS_ADDRESS}".into(),
            "--".into(),
            "agent".into(),
        ];
        let wrapped = keep_bus_for_scope_only(argv, &bus_env);
        assert_eq!(
            wrapped[..5].iter().map(String::as_str).collect::<Vec<_>>(),
            vec![
                "env",
                "XDG_RUNTIME_DIR=/runtime/test",
                "DBUS_SESSION_BUS_ADDRESS=unix:path=/runtime/test/bus",
                "systemd-run",
                "--user"
            ]
        );
        let separator = wrapped.iter().position(|word| word == "--").unwrap();
        assert_eq!(
            wrapped[separator + 1..separator + 6]
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            SCOPE_INNER_UNSET.to_vec()
        );
        let separator = separator + SCOPE_INNER_UNSET.len();
        assert_eq!(
            wrapped[separator + 1..separator + 4]
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["bwrap", "${XDG_RUNTIME_DIR}", "${DBUS_SESSION_BUS_ADDRESS}"]
        );
        assert_eq!(
            wrapped[separator + 4..]
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["--", "agent"]
        );
        assert!(wrapped.iter().any(|word| word == "--expand-environment=no"));
        assert!(
            !wrapped.iter().any(|word| word.starts_with("--unsetenv")),
            "systemd-run --unsetenv needs systemd 256+"
        );
    }

    #[test]
    fn missing_spawn_bus_selects_the_soft_cap() {
        let bus_env = scope_bus_env(None, None);
        let facts = CapFacts {
            systemd_run: true,
            cgroup_cpu_delegated: true,
            user_manager: true,
            nice: true,
        };
        assert_eq!(
            cpu_cap_for_scope_env(facts, bus_env.as_ref()),
            CpuCap::NiceSoft
        );
    }

    #[test]
    fn cpu_cores_to_percent_maps_cores() {
        assert_eq!(cpu_cores_to_percent("2").as_deref(), Some("200%"));
        assert_eq!(cpu_cores_to_percent("1.5").as_deref(), Some("150%"));
        assert_eq!(cpu_cores_to_percent("0.5").as_deref(), Some("50%"));
        assert_eq!(cpu_cores_to_percent(" 2 ").as_deref(), Some("200%"));
        assert_eq!(cpu_cores_to_percent("0"), None);
        assert_eq!(cpu_cores_to_percent("-1"), None);
        assert_eq!(cpu_cores_to_percent("junk"), None);
        assert_eq!(cpu_cores_to_percent(""), None);
    }

    #[test]
    fn resolve_cpu_total_auto_leaves_two_free() {
        assert_eq!(resolve_cpu_total("auto", 8).as_deref(), Some("600%"));
        assert_eq!(resolve_cpu_total("AUTO", 4).as_deref(), Some("200%"));
        // Never resolves below one core, even on tiny hosts.
        assert_eq!(resolve_cpu_total("auto", 2).as_deref(), Some("100%"));
        assert_eq!(resolve_cpu_total("auto", 1).as_deref(), Some("100%"));
        // Explicit cores + disabling values.
        assert_eq!(resolve_cpu_total("6", 8).as_deref(), Some("600%"));
        assert_eq!(resolve_cpu_total("off", 8), None);
        assert_eq!(resolve_cpu_total("none", 8), None);
        assert_eq!(resolve_cpu_total("", 8), None);
    }

    #[test]
    fn memory_spellings_compare_by_value_not_by_string() {
        // The config says "56g"; the unit reports back 60129542144. Comparing
        // the strings made every correctly-applied memory cap read as DRIFT.
        assert_eq!(mem_bytes("56g"), Some(60_129_542_144));
        assert_eq!(mem_bytes("60129542144"), mem_bytes("56G"));
        assert_eq!(mem_bytes("512m"), Some(536_870_912));
        assert_eq!(mem_bytes("infinity"), None);
        assert_eq!(mem_bytes("60%"), None);
        assert_eq!(mem_bytes(""), None);
        // …and the live value is printed in the config's own spelling.
        assert_eq!(format_mem_bytes(60_129_542_144), "56G");
        assert_eq!(format_mem_bytes(536_870_912), "512M");
        assert_eq!(format_mem_bytes(1023), "1023");
    }

    #[test]
    fn live_quota_round_trips_back_to_the_configured_spelling() {
        // What `systemctl show -p CPUQuotaPerSecUSec` reports for a slice that
        // `resolve_cpu_total` set — doctor compares the two spellings, so they
        // have to meet.
        assert_eq!(resolve_cpu_total("auto", 24).as_deref(), Some("2200%"));
        assert_eq!(quota_usec_to_percent("22s").as_deref(), Some("2200%"));
        assert_eq!(quota_usec_to_percent("6s").as_deref(), Some("600%"));
        assert_eq!(quota_usec_to_percent("1s 500ms").as_deref(), Some("150%"));
        assert_eq!(quota_usec_to_percent("400ms").as_deref(), Some("40%"));
        assert_eq!(quota_usec_to_percent("500000us").as_deref(), Some("50%"));
        // No quota in effect, or junk ⇒ nothing to compare against.
        assert_eq!(quota_usec_to_percent("infinity"), None);
        assert_eq!(quota_usec_to_percent("[not set]"), None);
        assert_eq!(quota_usec_to_percent(""), None);
    }

    #[test]
    fn resolve_memory_total_normalizes_for_systemd_and_disables() {
        // THE bug this normalizer exists for: systemd rejects a lowercase unit
        // outright, and `systemctl set-property` is one transaction — so a
        // single "56g" voided the CPUQuota and the weights alongside it and
        // left a slice that looked configured and bounded nothing.
        assert_eq!(resolve_memory_total("56g").as_deref(), Some("56G"));
        assert_eq!(resolve_memory_total("24gb").as_deref(), Some("24G"));
        assert_eq!(resolve_memory_total(" 512m ").as_deref(), Some("512M"));
        assert_eq!(resolve_memory_total("2T").as_deref(), Some("2T"));
        // Already-correct input is untouched.
        assert_eq!(resolve_memory_total("8G").as_deref(), Some("8G"));
        // The disable vocabulary matches cpu_total's; there is NO "auto".
        assert_eq!(resolve_memory_total(""), None);
        assert_eq!(resolve_memory_total("off"), None);
        assert_eq!(resolve_memory_total("NONE"), None);
        assert_eq!(resolve_memory_total("0"), None);
        assert_eq!(
            resolve_memory_total("1073741824").as_deref(),
            Some("1073741824")
        );
        assert_eq!(resolve_memory_total("50%").as_deref(), Some("50%"));
        assert_eq!(resolve_memory_total("100%").as_deref(), Some("100%"));
        assert_eq!(resolve_memory_total("0%"), None);
        assert_eq!(resolve_memory_total("5e1%"), None);
        assert_eq!(resolve_memory_total("50.0%"), None);
        assert_eq!(resolve_memory_total("050%"), None);
        // Junk omits ONE property rather than poisoning the transaction.
        assert_eq!(resolve_memory_total("lots"), None);
        assert_eq!(resolve_memory_total("101%"), None);
        assert_eq!(resolve_memory_total("-1%"), None);
        assert_eq!(resolve_memory_total("twelve%"), None);
    }

    #[test]
    fn systemd_mem_arg_passes_a_bare_byte_count() {
        // `MemoryMax=1073741824` is as valid as `MemoryMax=1G`.
        assert_eq!(systemd_mem_arg("1073741824").as_deref(), Some("1073741824"));
        assert_eq!(
            systemd_mem_arg("18446744073709551615").as_deref(),
            Some("18446744073709551615")
        );
        assert_eq!(systemd_mem_arg("18446744073709551616"), None);
        assert_eq!(systemd_mem_arg("4g").as_deref(), Some("4G"));
        assert_eq!(systemd_mem_arg(""), None);
        assert_eq!(systemd_mem_arg("junk"), None);
    }

    #[test]
    fn cargo_jobs_follow_the_per_pane_ceiling() {
        // A pane capped at N cores asks for N jobs — not the machine's core
        // count, which is what let N worktrees each spawn a full build.
        assert_eq!(cargo_jobs_for(&limits(Some("8"), None, None)), Some(8));
        assert_eq!(cargo_jobs_for(&limits(Some("1"), None, None)), Some(1));
        // Fractional floors, but never to zero — half a core must still build.
        assert_eq!(cargo_jobs_for(&limits(Some("1.5"), None, None)), Some(1));
        assert_eq!(cargo_jobs_for(&limits(Some("0.5"), None, None)), Some(1));
        // No ceiling configured ⇒ nothing to derive; the pane's own env decides.
        assert_eq!(cargo_jobs_for(&limits(None, None, None)), None);
        assert_eq!(cargo_jobs_for(&limits(Some(""), None, None)), None);
        assert_eq!(cargo_jobs_for(&limits(Some("junk"), None, None)), None);
        assert_eq!(cargo_jobs_for(&limits(Some("0"), None, None)), None);
    }

    #[test]
    fn uncontained_pane_is_capped_like_a_contained_one() {
        // The gap this closes: a pane whose backend resolved to host/none has no
        // sandbox spec, so it never reached `enter_argv` and never got a ceiling
        // — `thegn.slice` stayed correctly configured and EMPTY. Capping is not
        // sandboxing; an uncontained pane runs the same builds.
        let l = limits(Some("8"), Some("24g"), Some("16"));
        let argv = vec!["/bin/zsh".to_string(), "-lc".into(), "exec zsh".into()];
        let out = cap_prefix(
            Backend::None,
            true,
            &l,
            argv.clone(),
            CpuCap::ScopeHard,
            CapRole::Pane,
        );
        assert_eq!(out[0], "systemd-run");
        let joined = out.join(" ");
        assert!(
            joined.contains("--slice=thegn.slice"),
            "must join the slice"
        );
        assert!(joined.contains("CPUQuota=800%"));
        assert!(joined.contains("MemoryMax=24G"), "lowercase is normalized");
        let sep = out.iter().position(|a| a == "--").unwrap();
        assert_eq!(
            &out[sep + 1..],
            argv.as_slice(),
            "the shell survives intact"
        );
    }

    #[test]
    fn scope_unit_name_round_trips_through_parse() {
        let tag = ScopeTag {
            kind: ScopeKind::Gate,
            worktree: "/home/u/wt/tg-b141-cpu".into(),
        };
        let name = scope_unit_name(&tag, 4242, 7);
        assert_eq!(name, "thegn-gate-tg-b141-cpu-4242-7");
        assert_eq!(
            parse_scope_unit(&name),
            Some((ScopeKind::Gate, "tg-b141-cpu".to_string()))
        );
        assert_eq!(
            parse_scope_unit(&format!("{name}.scope")),
            Some((ScopeKind::Gate, "tg-b141-cpu".to_string()))
        );
        let agent = ScopeTag {
            kind: ScopeKind::Agent,
            worktree: "feature".into(),
        };
        assert_eq!(
            parse_scope_unit(&scope_unit_name(&agent, 1, 0)),
            Some((ScopeKind::Agent, "feature".to_string()))
        );
        assert_eq!(ScopeKind::Agent.as_str(), "agent");
        // Anything thegn did not name is not a tagged scope.
        for junk in [
            "run-u123.scope",
            "thegn-lsp-x-1-2.scope",
            "thegn-gate-x-1.scope",
            "thegn-gate-x-a-2",
            "thegn-gate--1-2",
            "thegn-gate-x-1-",
            "thegn-gate",
            "thegn.slice",
        ] {
            assert_eq!(parse_scope_unit(junk), None, "{junk}");
        }
    }

    #[test]
    fn scope_slug_sanitises_bounds_and_never_empties() {
        assert_eq!(scope_slug("/a/b/My_Tree.v2/"), "my-tree-v2");
        assert_eq!(scope_slug("C:\\x\\Work Tree"), "work-tree");
        assert_eq!(scope_slug("--odd--"), "odd");
        assert_eq!(scope_slug(""), "wt");
        assert_eq!(scope_slug("/"), "wt");
        assert_eq!(scope_slug("ünï"), "n");
        let mut long = "a".repeat(39);
        long.push('-');
        long.push_str(&"b".repeat(30));
        let slug = scope_slug(&long);
        assert!(slug.len() <= SCOPE_SLUG_MAX);
        // Truncation never leaves a trailing dash.
        assert_eq!(slug, "a".repeat(39));
        let hashy = "tg-b141-cpu-scope-attrib--21717623bfd89be42b208cee4e40b9aa05905a85e6";
        assert_eq!(scope_slug(hashy).len(), SCOPE_SLUG_MAX);
        // A slug full of dashes still parses back out of the unit name.
        let tag = ScopeTag {
            kind: ScopeKind::Agent,
            worktree: hashy.into(),
        };
        assert_eq!(
            parse_scope_unit(&scope_unit_name(&tag, 9, 99)).map(|(_, s)| s),
            Some(scope_slug(hashy))
        );
    }

    #[test]
    fn scope_unit_names_are_never_reused() {
        let tag = ScopeTag {
            kind: ScopeKind::Gate,
            worktree: "w".into(),
        };
        let a = next_scope_unit(&tag);
        let b = next_scope_unit(&tag);
        assert_ne!(a, b);
        assert!(a.starts_with(&format!("thegn-gate-w-{}-", std::process::id())));
    }

    #[test]
    fn only_the_hard_scope_carries_the_unit_name() {
        let l = limits(None, Some("4g"), Some("16"));
        let argv = vec!["cargo".to_string(), "test".into()];
        let hard = cap_prefix_named(
            Backend::None,
            true,
            &l,
            argv.clone(),
            CpuCap::ScopeHard,
            CapRole::Background,
            Some("thegn-gate-w-1-0"),
        );
        assert_eq!(hard[0], "systemd-run");
        let sep = hard.iter().position(|a| a == "--").unwrap();
        assert!(hard[..sep].iter().any(|a| a == "--unit=thegn-gate-w-1-0"));
        assert_eq!(&hard[sep + 1..], argv.as_slice());
        // The pane-cap stripper still sees through a named scope.
        assert_eq!(strip_cap(&hard), argv.as_slice());

        let soft = cap_prefix_named(
            Backend::None,
            true,
            &l,
            argv.clone(),
            CpuCap::NiceSoft,
            CapRole::Background,
            Some("thegn-gate-w-1-0"),
        );
        assert!(!soft.iter().any(|a| a.starts_with("--unit")));
        assert_eq!(strip_cap(&soft), argv.as_slice());

        // Unnamed callers are unchanged.
        let plain = cap_prefix(
            Backend::None,
            true,
            &l,
            argv.clone(),
            CpuCap::ScopeHard,
            CapRole::Background,
        );
        assert!(!plain.iter().any(|a| a.starts_with("--unit")));
    }

    #[test]
    fn local_host_pane_gets_nice_prefix() {
        let l = limits(Some("2"), None, None);
        let argv = vec!["/bin/sh".to_string(), "-l".into()];
        let wrapped = cap_prefix_named(
            Backend::None,
            true,
            &l,
            argv.clone(),
            CpuCap::NiceSoft,
            CapRole::Pane,
            None,
        );
        assert_eq!(strip_soft_cap(&wrapped), argv.as_slice());
        let nice = wrapped
            .iter()
            .position(|part| part == "nice")
            .expect("soft CPU wrapper includes nice");
        assert_eq!(&wrapped[nice..nice + 3], ["nice", "-n", "10"]);
    }

    #[test]
    fn proven_macos_background_uses_taskpolicy_utility_prefix() {
        let argv = vec!["/usr/bin/true".to_string()];
        let limits = limits(Some("2"), None, None);
        let fallback = cap_prefix(
            Backend::None,
            true,
            &limits,
            argv.clone(),
            CpuCap::NiceSoft,
            CapRole::Background,
        );
        let wrapped = macos_background_argv(argv.clone(), true, fallback.clone());
        assert_eq!(&wrapped[..3], ["/usr/sbin/taskpolicy", "-c", "utility"]);
        assert_eq!(&wrapped[3..], argv.as_slice());
        assert_eq!(
            macos_background_argv(argv.clone(), false, fallback.clone()),
            fallback
        );

        // The evidence-gated macOS path is background-only; pane launches
        // retain the nice fallback even when taskpolicy is proven.
        let pane = cap_prefix(
            Backend::None,
            true,
            &limits,
            argv.clone(),
            CpuCap::NiceSoft,
            CapRole::Pane,
        );
        assert_eq!(strip_soft_cap(&pane), argv.as_slice());
        let no_evidence = macos_background_argv(argv.clone(), false, fallback);
        assert_eq!(strip_soft_cap(&no_evidence), argv.as_slice());
    }

    #[test]
    fn tagged_wrap_without_a_published_policy_is_a_no_op() {
        // Unit tests never publish background limits, so the tagged path must
        // leave the argv exactly as the untagged one does.
        let argv = vec!["true".to_string()];
        let tag = ScopeTag {
            kind: ScopeKind::Agent,
            worktree: "w".into(),
        };
        if BACKGROUND_LIMITS.get().is_none() {
            let (out, wrap) = wrap_background_argv_tagged_reporting(argv.clone(), &tag);
            assert_eq!(out, argv);
            assert_eq!(wrap, BackgroundWrap::NoPolicy);
            assert_eq!(wrap_background_argv_tagged(argv.clone(), &tag), argv);
        }
    }

    #[test]
    fn background_argv_joins_the_shared_slice() {
        // A background job (the fold gate, an agent handoff) must land in the
        // SAME slice as the panes, so the aggregate ceiling covers the whole of
        // thegn's work rather than the visible half of it.
        let l = limits(None, None, None); // all defaults ⇒ slice on
        let argv = vec!["sh".to_string(), "-c".into(), "just test".into()];
        let out = cap_prefix(
            Backend::None,
            true,
            &l,
            argv.clone(),
            CpuCap::ScopeHard,
            CapRole::Background,
        );
        assert_eq!(out[0], "systemd-run");
        assert!(out.iter().any(|a| a == "--slice=thegn.slice"));
        let sep = out.iter().position(|a| a == "--").unwrap();
        assert_eq!(&out[sep + 1..], argv.as_slice(), "the job itself is intact");

        // Explicitly disabled aggregate ⇒ the job is left alone, same as a pane.
        let off = limits(None, None, Some("off"));
        assert_eq!(
            cap_prefix(
                Backend::None,
                true,
                &off,
                argv.clone(),
                CpuCap::ScopeHard,
                CapRole::Background
            ),
            argv
        );
    }

    #[test]
    fn slice_on_by_default_off_when_disabled() {
        assert!(slice_enabled(&limits(None, None, None))); // unset ⇒ auto ⇒ on
        assert!(slice_enabled(&limits(None, None, Some("6"))));
        assert!(!slice_enabled(&limits(None, None, Some("off"))));
        assert!(!slice_enabled(&limits(None, None, Some(""))));
    }

    #[test]
    fn a_detected_mechanism_now_reaches_a_pane_on_every_os() {
        use CpuCap::*;
        // This assertion INVERTED when `wrap_uncontained_pane_argv` landed, and
        // the inversion is the point. It used to hold that no mechanism could
        // reach a pane off Linux, because `cap_prefix` needed a spec and a local
        // `Backend::None` never produces one. True — and it meant an uncontained
        // pane got no ceiling ANYWHERE, which is how the aggregate slice ended up
        // configured and empty. The uncontained path caps that pane directly,
        // from platform-neutral code, so a detected mechanism now applies.
        for mech in [ScopeHard, NiceSoft] {
            for os in [HostOs::Linux, HostOs::MacOs, HostOs::Windows, HostOs::Other] {
                assert!(mech.reachable_on(os), "{mech:?} on {os:?}");
            }
        }
        // `None` still reaches nothing, by definition — there is no wrapper.
        for os in [HostOs::Linux, HostOs::MacOs, HostOs::Windows] {
            assert!(!CpuCap::None.reachable_on(os));
        }

        // So the label no longer needs an OS qualifier: `doctor` reports the
        // mechanism plainly, because it genuinely applies.
        assert_eq!(NiceSoft.label_on(HostOs::Linux), NiceSoft.label());
        assert_eq!(NiceSoft.label_on(HostOs::MacOs), NiceSoft.label());
        assert_eq!(ScopeHard.label_on(HostOs::MacOs), ScopeHard.label());
        // `None` needs no qualification — it already says nothing applies.
        assert_eq!(CpuCap::None.label_on(HostOs::MacOs), "none");
    }

    #[test]
    fn choose_cpu_cap_ladder() {
        use CpuCap::*;
        // Existing rows retain their expectations with a reachable manager.
        // Hard cap requires systemd-run, cgroup cpu delegation and a user manager.
        assert_eq!(choose_cpu_cap(true, true, true, true), ScopeHard);
        assert_eq!(choose_cpu_cap(true, true, true, false), ScopeHard);
        // systemd present but no delegation ⇒ soft nice (if available).
        assert_eq!(choose_cpu_cap(true, false, true, true), NiceSoft);
        assert_eq!(choose_cpu_cap(false, true, true, true), NiceSoft);
        assert_eq!(choose_cpu_cap(false, false, true, true), NiceSoft);
        // Nothing available ⇒ no cap.
        assert_eq!(choose_cpu_cap(true, false, true, false), None);
        assert_eq!(choose_cpu_cap(false, true, true, false), None);
        assert_eq!(choose_cpu_cap(false, false, true, false), None);
        // A missing user manager also falls back to nice, or no cap if nice is absent.
        assert_eq!(choose_cpu_cap(true, true, false, true), NiceSoft);
        assert_eq!(choose_cpu_cap(true, true, false, false), None);
    }

    #[test]
    fn cap_facts_soft_reason_names_every_missing_prerequisite() {
        let cases = [
            (true, true, true, true, None),
            (true, true, true, false, None),
            (
                true,
                true,
                false,
                true,
                Some("no reachable systemd user manager"),
            ),
            (true, true, false, false, None),
            (true, false, true, true, Some("no cgroup v2 cpu delegation")),
            (true, false, true, false, None),
            (
                true,
                false,
                false,
                true,
                Some("no cgroup v2 cpu delegation, no reachable systemd user manager"),
            ),
            (true, false, false, false, None),
            (false, true, true, true, Some("systemd-run not found")),
            (false, true, true, false, None),
            (
                false,
                true,
                false,
                true,
                Some("systemd-run not found, no reachable systemd user manager"),
            ),
            (false, true, false, false, None),
            (
                false,
                false,
                true,
                true,
                Some("systemd-run not found, no cgroup v2 cpu delegation"),
            ),
            (false, false, true, false, None),
            (
                false,
                false,
                false,
                true,
                Some(
                    "systemd-run not found, no cgroup v2 cpu delegation, no reachable systemd user manager",
                ),
            ),
            (false, false, false, false, None),
        ];

        for (systemd_run, cgroup_cpu_delegated, user_manager, nice, reason) in cases {
            let facts = CapFacts {
                systemd_run,
                cgroup_cpu_delegated,
                user_manager,
                nice,
            };
            let selected = choose_cpu_cap(systemd_run, cgroup_cpu_delegated, user_manager, nice);
            assert_eq!(facts.cap(), selected, "{facts:?}");
            assert_eq!(facts.soft_reason().as_deref(), reason, "{facts:?}");
        }
    }

    #[test]
    fn cap_facts_label_on_carries_the_reason() {
        let soft = CapFacts {
            systemd_run: true,
            cgroup_cpu_delegated: true,
            user_manager: false,
            nice: true,
        };
        assert!(
            soft.label_on(HostOs::Linux)
                .contains("no reachable systemd user manager")
        );

        let hard = CapFacts {
            user_manager: true,
            ..soft
        };
        assert_eq!(
            hard.label_on(HostOs::Linux),
            CpuCap::ScopeHard.label().to_string()
        );
    }

    #[test]
    fn user_manager_reachable_follows_the_systemd_lookup() {
        use std::collections::HashSet;
        use std::ffi::OsStr;
        use std::path::PathBuf;

        let runtime = PathBuf::from("/runtime/test");
        let cases = [
            (
                "private socket only",
                Some("/runtime/test"),
                None,
                HashSet::from([runtime.join("systemd/private")]),
                true,
            ),
            (
                "bus socket only",
                Some("/runtime/test"),
                None,
                HashSet::from([runtime.join("bus")]),
                true,
            ),
            (
                "bus address path exists",
                None,
                Some("unix:path=/bus"),
                HashSet::from([PathBuf::from("/bus")]),
                true,
            ),
            (
                "bus address path missing",
                None,
                Some("unix:path=/bus"),
                HashSet::new(),
                false,
            ),
            (
                "bus address path missing but runtime bus exists",
                Some("/runtime/test"),
                Some("unix:path=/bus"),
                HashSet::from([runtime.join("bus")]),
                true,
            ),
            (
                "abstract bus address",
                None,
                Some("unix:abstract=x"),
                HashSet::new(),
                true,
            ),
            (
                "path and abstract bus addresses",
                None,
                Some("unix:path=/a,unix:abstract=b"),
                HashSet::new(),
                true,
            ),
            (
                "runtime without sockets",
                Some("/runtime/test"),
                None,
                HashSet::new(),
                false,
            ),
            (
                "empty runtime and address",
                Some(""),
                Some(""),
                HashSet::new(),
                false,
            ),
            ("both unset", None, None, HashSet::new(), false),
        ];

        for (name, runtime_dir, bus_address, present, expected) in cases {
            let reachable = user_manager_reachable(
                runtime_dir.map(OsStr::new),
                bus_address.map(OsStr::new),
                &|path| present.iter().any(|candidate| candidate.as_path() == path),
            );
            assert_eq!(reachable, expected, "{name}");
        }
    }

    #[test]
    fn scope_skipped_note_only_when_the_user_manager_is_the_missing_piece() {
        assert!(
            scope_skipped_note(true, true, false, true)
                .is_some_and(|note| note.ends_with("using the soft nice cap"))
        );
        assert!(
            scope_skipped_note(true, true, false, false)
                .is_some_and(|note| note.ends_with("no cap is applied"))
        );
        assert_eq!(scope_skipped_note(true, true, true, true), None);
        assert_eq!(scope_skipped_note(false, true, false, true), None);
        assert_eq!(scope_skipped_note(true, false, false, true), None);
    }

    #[test]
    fn scope_probe_cache_is_keyed_by_manager_and_expires() {
        let cache = ScopeProbeCache::default();
        let now = Instant::now();
        let first = ScopeBusEnv {
            runtime_dir: Some("/runtime/build-host-1".into()),
            bus_address: Some("unix:path=/runtime/build-host-1/bus".into()),
        };
        let moved = ScopeBusEnv {
            runtime_dir: Some("/runtime/build-host-1".into()),
            bus_address: Some("unix:path=/runtime/build-host-1/alternate-bus".into()),
        };
        remember_scope_probe(&cache, first.clone(), true, now);
        assert_eq!(cached_scope_probe(&cache, &first, now), Some(true));
        assert_eq!(cached_scope_probe(&cache, &moved, now), None);
        assert_eq!(
            cached_scope_probe(&cache, &first, now + SCOPE_PROBE_TTL),
            None
        );
        forget_scope_probe(&cache, &first);
    }

    #[test]
    fn scope_probe_is_reused_for_the_same_manager_and_repeated_after_a_bus_move() {
        let cache = ScopeProbeCache::default();
        let first = ScopeBusEnv {
            runtime_dir: Some("/runtime/example-host".into()),
            bus_address: Some("unix:path=/runtime/example-host/bus".into()),
        };
        let moved = ScopeBusEnv {
            runtime_dir: first.runtime_dir.clone(),
            bus_address: Some("unix:path=/runtime/example-host/moved-bus".into()),
        };
        let first_calls = std::cell::Cell::new(0);
        assert!(scope_usable_cached_with(&cache, &first, || {
            first_calls.set(first_calls.get() + 1);
            true
        }));
        assert!(scope_usable_cached_with(&cache, &first, || {
            first_calls.set(first_calls.get() + 1);
            false
        }));
        assert_eq!(first_calls.get(), 1);
        let moved_calls = std::cell::Cell::new(0);
        assert!(!scope_usable_cached_with(&cache, &moved, || {
            moved_calls.set(moved_calls.get() + 1);
            false
        }));
        assert_eq!(moved_calls.get(), 1);
        forget_scope_probe(&cache, &first);
        forget_scope_probe(&cache, &moved);
    }

    #[test]
    fn scoped_argv_carries_the_manager_environment_used_for_its_probe() {
        let argv = vec![
            "env".into(),
            "XDG_RUNTIME_DIR=/runtime/build-host-1".into(),
            "DBUS_SESSION_BUS_ADDRESS=unix:path=/runtime/build-host-1/bus".into(),
            "systemd-run".into(),
            "--user".into(),
            "--scope".into(),
            "--".into(),
            "sh".into(),
        ];
        assert_eq!(
            scope_probe_key_for_argv(&argv, &[]),
            Some(ScopeProbeKey {
                runtime_dir: Some("/runtime/build-host-1".into()),
                bus_address: Some("unix:path=/runtime/build-host-1/bus".into()),
            })
        );
    }

    #[test]
    fn stopped_manager_probe_is_cached_as_unusable_until_expiry() {
        let cache = ScopeProbeCache::default();
        let now = Instant::now();
        let stopped = ScopeBusEnv {
            runtime_dir: Some("/runtime/stopped-manager".into()),
            bus_address: Some("unix:path=/runtime/stopped-manager/bus".into()),
        };
        remember_scope_probe(&cache, stopped.clone(), false, now);
        assert_eq!(cached_scope_probe(&cache, &stopped, now), Some(false));
        assert_eq!(
            cached_scope_probe(&cache, &stopped, now + SCOPE_PROBE_TTL),
            None
        );
        forget_scope_probe(&cache, &stopped);
    }

    #[test]
    fn rejected_scope_launch_invalidates_the_manager_probe() {
        let cache = ScopeProbeCache::default();
        let now = Instant::now();
        let rejected = ScopeBusEnv {
            runtime_dir: Some("/runtime/rejected-manager".into()),
            bus_address: Some("unix:path=/runtime/rejected-manager/bus".into()),
        };
        remember_scope_probe(&cache, rejected.clone(), true, now);
        assert_eq!(cached_scope_probe(&cache, &rejected, now), Some(true));
        let launch: Result<(), &str> =
            scope_launch_attempt_with(&cache, Some(&rejected), || Err("scope rejected"));
        assert_eq!(launch, Err("scope rejected"));
        assert_eq!(cached_scope_probe(&cache, &rejected, now), None);
        let calls = std::cell::Cell::new(0);
        assert!(!scope_usable_cached_with(&cache, &rejected, || {
            calls.set(calls.get() + 1);
            false
        }));
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn successful_scope_launch_keeps_probe_after_a_nonzero_shell_exit() {
        let cache = ScopeProbeCache::default();
        let key = ScopeBusEnv {
            runtime_dir: Some("/runtime/example-host".into()),
            bus_address: Some("unix:path=/runtime/example-host/bus".into()),
        };
        let probe_calls = std::cell::Cell::new(0);
        assert!(scope_usable_cached_with(&cache, &key, || {
            probe_calls.set(probe_calls.get() + 1);
            true
        }));
        let launch: Result<u32, &str> = scope_launch_attempt_with(&cache, Some(&key), || Ok(42));
        assert_eq!(launch, Ok(42));
        let shell_exit = Some(23);
        assert_ne!(shell_exit, Some(0));
        assert!(scope_usable_cached_with(&cache, &key, || {
            probe_calls.set(probe_calls.get() + 1);
            false
        }));
        assert_eq!(probe_calls.get(), 1);
    }

    #[test]
    fn invalidation_during_an_in_flight_probe_discards_its_result() {
        let cache = std::sync::Arc::new(ScopeProbeCache::default());
        let key = ScopeBusEnv {
            runtime_dir: Some("/runtime/build-host-1".into()),
            bus_address: Some("unix:path=/runtime/build-host-1/bus".into()),
        };
        let started = std::sync::Arc::new(std::sync::Barrier::new(2));
        let finish = std::sync::Arc::new(std::sync::Barrier::new(2));
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let worker_cache = cache.clone();
        let worker_key = key.clone();
        let worker_started = started.clone();
        let worker_finish = finish.clone();
        let worker_calls = calls.clone();
        let worker = std::thread::spawn(move || {
            scope_usable_cached_with(&worker_cache, &worker_key, || {
                if worker_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    worker_started.wait();
                    worker_finish.wait();
                    true
                } else {
                    false
                }
            })
        });
        started.wait();
        forget_scope_probe(&cache, &key);
        finish.wait();
        assert!(!worker.join().expect("probe worker"));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(
            cached_scope_probe(&cache, &key, Instant::now()),
            Some(false)
        );
    }

    #[cfg(unix)]
    #[test]
    fn unresponsive_scope_probe_times_out_and_keeps_the_plain_shell_argv() {
        let shell = crate::util::which_path("sh").expect("test shell");
        let argv = vec![shell, "-c".into(), "sleep 30".into()];
        let started = Instant::now();
        let usable =
            crate::sandbox::status_with_timeout(&argv, Duration::from_millis(50)).unwrap_or(false);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!usable);
        let plain = vec!["sh".into(), "-i".into()];
        assert_eq!(
            pane_wrap_or_plain(vec!["systemd-run".into()], plain.clone(), !usable),
            plain
        );
    }

    #[test]
    fn pane_scope_fallback_returns_plain_argv_when_scope_is_known_unusable() {
        let wrapped = vec![
            "systemd-run".into(),
            "--scope".into(),
            "--".into(),
            "sh".into(),
        ];
        let original = vec!["sh".into(), "-lc".into(), "echo pane".into()];
        assert_eq!(
            pane_wrap_or_plain(wrapped.clone(), original.clone(), true),
            original
        );
        assert_eq!(
            pane_wrap_or_plain(wrapped.clone(), original, false),
            wrapped
        );
        assert_eq!(
            pane_wrap_or_plain(vec!["sh".into()], vec!["plain".into()], true),
            vec!["sh".to_string()]
        );
    }

    #[test]
    fn scope_wraps_bwrap_with_slice_and_per_pane() {
        let l = limits(Some("1.5"), Some("4g"), None); // total None ⇒ slice on
        let argv = vec!["bwrap".to_string(), "--".into(), "/bin/sh".into()];
        let out = cap_prefix(
            Backend::Bwrap,
            true,
            &l,
            argv,
            CpuCap::ScopeHard,
            CapRole::Pane,
        );
        assert_eq!(out[0], "systemd-run");
        let joined = out.join(" ");
        assert!(joined.contains("--user --scope --quiet --collect"));
        assert!(joined.contains("--slice=thegn.slice"));
        assert!(joined.contains("CPUQuota=150%"));
        assert!(
            joined.contains("MemoryMax=4G"),
            "lowercase is normalized for systemd"
        );
        assert!(
            joined.contains("OOMPolicy=continue"),
            "pane keeps its shell"
        );
        // The original argv survives, after the `--` separator.
        let sep = out.iter().position(|a| a == "--").unwrap();
        assert_eq!(&out[sep + 1..], ["bwrap", "--", "/bin/sh"]);
    }

    #[test]
    fn scope_slice_only_when_no_per_pane() {
        // Aggregate auto (default), per-pane unset: join the slice, no CPUQuota.
        let l = limits(None, None, None);
        let argv = vec!["/bin/sh".into(), "-lc".into(), "exec zsh".into()];
        let out = cap_prefix(
            Backend::None,
            true,
            &l,
            argv,
            CpuCap::ScopeHard,
            CapRole::Pane,
        );
        assert_eq!(out[0], "systemd-run");
        assert!(out.iter().any(|a| a == "--slice=thegn.slice"));
        assert!(!out.join(" ").contains("CPUQuota="));
    }

    #[test]
    fn nice_soft_fallback() {
        let l = limits(Some("2"), None, None);
        let argv = vec!["bwrap".to_string(), "true".into()];
        let out = cap_prefix(
            Backend::Bwrap,
            true,
            &l,
            argv,
            CpuCap::NiceSoft,
            CapRole::Pane,
        );
        let nice = out.iter().position(|a| a == "nice").unwrap();
        assert_eq!(&out[nice..nice + 3], ["nice", "-n", "10"]);
        assert!(!out.iter().any(|a| a == "systemd-run"));
        assert!(out.contains(&"bwrap".to_string()));
    }

    #[test]
    fn unchanged_when_nothing_to_enforce() {
        // Everything disabled ⇒ argv untouched even on a hard-cap host.
        let l = limits(None, None, Some("off"));
        let argv = vec!["bwrap".to_string(), "true".into()];
        assert_eq!(
            cap_prefix(
                Backend::Bwrap,
                true,
                &l,
                argv.clone(),
                CpuCap::ScopeHard,
                CapRole::Pane
            ),
            argv
        );
        // Mechanism None ⇒ never wrap, even with caps set.
        let l2 = limits(Some("2"), None, None);
        assert_eq!(
            cap_prefix(
                Backend::Bwrap,
                true,
                &l2,
                argv.clone(),
                CpuCap::None,
                CapRole::Pane
            ),
            argv
        );
    }

    #[test]
    fn skips_oci_remote_and_double_wrap() {
        let l = limits(Some("2"), None, None);
        // OCI backend: not scope-wrapped (it has --cpus).
        let argv = vec!["podman".to_string(), "exec".into()];
        assert_eq!(
            cap_prefix(
                Backend::Podman,
                true,
                &l,
                argv.clone(),
                CpuCap::ScopeHard,
                CapRole::Pane
            ),
            argv
        );
        // Remote placement: deferred.
        let bw = vec!["bwrap".to_string(), "true".into()];
        assert_eq!(
            cap_prefix(
                Backend::Bwrap,
                false,
                &l,
                bw.clone(),
                CpuCap::ScopeHard,
                CapRole::Pane
            ),
            bw
        );
        // Already a systemd-run line: no double-wrap.
        let sd = vec!["systemd-run".to_string(), "--user".into()];
        assert_eq!(
            cap_prefix(
                Backend::None,
                true,
                &l,
                sd.clone(),
                CpuCap::ScopeHard,
                CapRole::Pane
            ),
            sd
        );
    }

    #[test]
    fn pane_memory_high_and_swap_defaults_and_overrides() {
        let l = limits(Some("8"), Some("24g"), None);
        let joined = systemd_cap_args(&l).join(" ");
        // 85% of 24 GiB = 25769803776 * 85 / 100, floored.
        assert!(joined.contains("MemoryHigh=21904333209"), "{joined}");
        assert!(joined.contains("MemorySwapMax=4G"), "{joined}");

        let mut l2 = l.clone();
        l2.memory_high = Some("20g".into());
        l2.memory_swap = Some("0".into());
        let joined = systemd_cap_args(&l2).join(" ");
        assert!(joined.contains("MemoryHigh=20G"), "{joined}");
        assert!(joined.contains("MemorySwapMax=0"), "{joined}");

        let mut off = l.clone();
        off.memory_high = Some("off".into());
        off.memory_swap = Some("off".into());
        let joined = systemd_cap_args(&off).join(" ");
        assert!(!joined.contains("MemoryHigh"), "{joined}");
        assert!(!joined.contains("MemorySwapMax"), "{joined}");

        // No per-pane memory: nothing defaulted.
        let joined = systemd_cap_args(&limits(Some("8"), None, None)).join(" ");
        assert!(!joined.contains("MemoryHigh") && !joined.contains("MemorySwapMax"));
    }

    #[test]
    fn pane_scope_gets_high_and_swap_but_background_does_not() {
        let l = limits(None, Some("24g"), Some("off"));
        let argv = vec!["sh".to_string()];
        let pane = cap_prefix(
            Backend::None,
            true,
            &l,
            argv.clone(),
            CpuCap::ScopeHard,
            CapRole::Pane,
        )
        .join(" ");
        assert!(pane.contains("MemoryHigh=21904333209"), "{pane}");
        assert!(pane.contains("MemorySwapMax=4G"), "{pane}");
        let bg = cap_prefix(
            Backend::None,
            true,
            &l,
            argv,
            CpuCap::ScopeHard,
            CapRole::Background,
        )
        .join(" ");
        assert!(bg.contains("MemoryMax=24G"));
        assert!(
            !bg.contains("MemoryHigh") && !bg.contains("MemorySwapMax"),
            "{bg}"
        );
    }

    #[test]
    fn background_entry_argv_drops_pane_only_limits() {
        let pane_only = |a: &str| {
            a.contains("MemoryHigh") || a.contains("MemorySwapMax") || a.contains("OOMPolicy")
        };
        let l = limits(None, Some("24g"), Some("off"));
        // Scope-wrapped (bwrap/none) path: background role never adds them.
        let scope = cap_prefix(
            Backend::None,
            true,
            &l,
            vec!["sh".to_string()],
            CpuCap::ScopeHard,
            CapRole::Background,
        )
        .join(" ");
        assert!(
            scope.contains("MemoryMax=24G") && !pane_only(&scope),
            "{scope}"
        );
        // Systemd-backend inline path: the pane props are peeled back off.
        let inline: Vec<String> = [
            "systemd-run",
            "--user",
            "--pty",
            "-p",
            "CPUQuota=200%",
            "-p",
            "MemoryMax=24G",
            "-p",
            "OOMPolicy=continue",
            "-p",
            "MemoryHigh=1",
            "-p",
            "MemorySwapMax=4G",
            "--",
            "sh",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let bg = strip_pane_only_props(inline.clone()).join(" ");
        assert!(bg.contains("MemoryMax=24G") && !pane_only(&bg), "{bg}");
        assert!(!bg.contains("CPUQuota") && bg.ends_with("-- sh"), "{bg}");
        // A pane argv keeps them.
        let pane = systemd_cap_args(&l).join(" ");
        assert!(
            pane.contains("MemoryHigh") && pane.contains("MemorySwapMax"),
            "{pane}"
        );
        assert!(pane.contains("OOMPolicy=continue"), "{pane}");
    }

    #[test]
    fn memory_high_and_swap_parse_and_validate() {
        let mut l = limits(None, Some("10g"), None);
        l.memory_high = Some("50%".into());
        assert_eq!(resolve_memory_high(&l).as_deref(), Some("5368709120"));
        l.memory_high = Some("100%".into());
        assert_eq!(resolve_memory_high(&l).as_deref(), Some("10737418240"));
        for bad in ["0%", "101%", "-5%", "x%", "lots", "%"] {
            l.memory_high = Some(bad.into());
            assert_eq!(resolve_memory_high(&l), None, "{bad}");
        }
        // A percentage needs a per-pane memory cap to be a percentage of.
        let mut nomem = limits(None, None, None);
        nomem.memory_high = Some("85%".into());
        assert_eq!(resolve_memory_high(&nomem), None);
        nomem.memory_high = Some("2gb".into());
        assert_eq!(resolve_memory_high(&nomem).as_deref(), Some("2G"));

        l.memory_swap = Some("2gb".into());
        assert_eq!(resolve_memory_swap(&l).as_deref(), Some("2G"));
        l.memory_swap = Some("junk".into());
        assert_eq!(resolve_memory_swap(&l), None);
        l.memory_swap = Some("".into());
        assert_eq!(resolve_memory_swap(&l), None);

        assert_eq!(resolve_memory_swap_total("8g").as_deref(), Some("8G"));
        assert_eq!(resolve_memory_swap_total("off"), None);
        assert_eq!(resolve_memory_swap_total(""), None);
        assert_eq!(resolve_memory_swap_total("12%"), None);
    }

    #[test]
    fn systemd_cap_args_emits_slice_and_props() {
        let l = limits(Some("1.5"), Some("4g"), None);
        let args = systemd_cap_args(&l);
        let joined = args.join(" ");
        assert!(joined.contains("--slice=thegn.slice"));
        assert!(joined.contains("CPUQuota=150%"));
        assert!(
            joined.contains("MemoryMax=4G"),
            "lowercase is normalized for systemd"
        );
        assert!(
            joined.contains("OOMPolicy=continue"),
            "pane keeps its shell"
        );
        // Disabled aggregate + no per-pane ⇒ no args at all.
        assert!(systemd_cap_args(&limits(None, None, Some("off"))).is_empty());
    }

    /// A caller that has already capped its own argv — the compositor, which
    /// wraps via `sandbox::enter_argv` long before the `OpenSpec` is built —
    /// must never be wrapped a second time.
    #[test]
    fn an_already_capped_argv_is_returned_untouched() {
        let argv: Vec<String> = ["systemd-run", "--user", "--scope", "--", "claude"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(wrap_control_argv(argv.clone(), true), argv);
        let plain: Vec<String> = vec!["claude".into()];
        assert_eq!(wrap_control_argv(plain.clone(), true), plain);
    }

    /// THE background/pane split: a background job joins the slice and keeps
    /// `MemoryMax`, but must NOT inherit the per-pane `CPUQuota`. Applying it
    /// capped a full merge-queue gate build at the size of one tab.
    /// THE-4789: an argv that only looks capped is capped when thegn did not
    /// compose it, and is not wrapped twice when it did.
    #[test]
    fn a_wrapper_thegn_did_not_compose_does_not_stand_in_for_the_cap() {
        let limits = limits(None, None, Some("4"));
        for look_alike in [
            sv(&["systemd-run", "--user", "--scope", "--", "sh"]),
            sv(&["env", "XDG_RUNTIME_DIR=/x", "systemd-run", "--scope", "sh"]),
        ] {
            let cap = |trust_wrapper| {
                background_cap(
                    &limits,
                    look_alike.clone(),
                    CpuCap::ScopeHard,
                    None,
                    trust_wrapper,
                )
            };
            assert_eq!(cap(true), look_alike);
            let capped = cap(false);
            let (prefix, rest) = capped.split_at(capped.len() - look_alike.len());
            assert_eq!(rest, look_alike.as_slice());
            assert_eq!(prefix.first().map(String::as_str), Some("systemd-run"));
            assert!(
                prefix.contains(&format!("--slice={CPU_SLICE}")),
                "{capped:?}"
            );
        }
    }

    #[test]
    fn background_drops_the_per_pane_quota_but_keeps_slice_and_memory() {
        let l = limits(Some("8"), Some("24g"), Some("16"));
        let argv = vec!["sh".to_string(), "-c".into(), "just test".into()];

        let bg = cap_prefix(
            Backend::None,
            true,
            &l,
            argv.clone(),
            CpuCap::ScopeHard,
            CapRole::Background,
        )
        .join(" ");
        assert!(bg.contains("--slice=thegn.slice"), "still joins the slice");
        assert!(bg.contains("MemoryMax=24G"), "memory is per-process, kept");
        assert!(
            !bg.contains("OOMPolicy"),
            "background keeps the default policy: {bg}"
        );
        assert!(
            !bg.contains("CPUQuota="),
            "the per-pane cpu quota must not bound a background job: {bg}"
        );

        // A pane, same limits, keeps both — this is the half that is ergonomics.
        let pane = cap_prefix(
            Backend::None,
            true,
            &l,
            argv,
            CpuCap::ScopeHard,
            CapRole::Pane,
        )
        .join(" ");
        assert!(pane.contains("CPUQuota=800%"));
        assert!(pane.contains("MemoryMax=24G"));
        assert!(pane.contains("OOMPolicy=continue"));
        assert!(pane.contains("--slice=thegn.slice"));
    }

    /// With ONLY a per-pane cpu configured and the aggregate off, a background
    /// job has nothing left to enforce and must come back untouched — not a
    /// bare `systemd-run … --` with no properties.
    #[test]
    fn background_with_only_a_pane_quota_is_left_alone() {
        let l = limits(Some("8"), None, Some("off"));
        let argv = vec!["sh".to_string(), "-c".into(), "just test".into()];
        assert_eq!(
            cap_prefix(
                Backend::None,
                true,
                &l,
                argv.clone(),
                CpuCap::ScopeHard,
                CapRole::Background
            ),
            argv
        );
    }

    #[test]
    fn cpu_possible_mask_parses_ranges_and_singletons() {
        assert_eq!(parse_cpu_possible("0-23"), Some(24));
        assert_eq!(parse_cpu_possible("0-23\n"), Some(24));
        assert_eq!(parse_cpu_possible("0"), Some(1));
        assert_eq!(parse_cpu_possible("0-1,3-5"), Some(5));
        assert_eq!(parse_cpu_possible("0,2,4"), Some(3));
        // Junk falls through to the next source rather than inventing a number.
        assert_eq!(parse_cpu_possible(""), None);
        assert_eq!(parse_cpu_possible("garbage"), None);
        assert_eq!(parse_cpu_possible("0-"), None);
        assert_eq!(parse_cpu_possible("3-1"), None);
        assert_eq!(parse_cpu_possible("0-2,"), None);
    }

    #[test]
    fn physical_ncpu_prefers_online_over_hotplug_slots() {
        // A 4-vCPU VM whose firmware advertises 64 hotplug slots: `possible`
        // read 64 and `auto` published a 6200% ceiling on a 4-core box.
        let read = |path: &str| match path {
            "/sys/devices/system/cpu/online" => Some("0-3\n".to_string()),
            "/sys/devices/system/cpu/possible" => Some("0-63\n".to_string()),
            _ => None,
        };
        assert_eq!(physical_ncpu_from(&read), 4);
        // Without `online`, the older sources still answer.
        let possible_only =
            |path: &str| (path == "/sys/devices/system/cpu/possible").then(|| "0-7".to_string());
        assert_eq!(physical_ncpu_from(&possible_only), 8);
        let cpuinfo_only = |path: &str| {
            (path == "/proc/cpuinfo").then(|| "processor\t: 0\nprocessor\t: 1\n".to_string())
        };
        assert_eq!(physical_ncpu_from(&cpuinfo_only), 2);
        let online_invalid_possible_many_cpuinfo_four = |path: &str| match path {
            "/sys/devices/system/cpu/online" => Some("invalid".to_string()),
            "/sys/devices/system/cpu/possible" => Some("0-63".to_string()),
            "/proc/cpuinfo" => {
                Some("processor\t: 0\nprocessor\t: 1\nprocessor\t: 2\nprocessor\t: 3\n".to_string())
            }
            _ => None,
        };
        assert_eq!(
            physical_ncpu_from(&online_invalid_possible_many_cpuinfo_four),
            4
        );
    }

    #[test]
    fn fractional_cpu_quota_precision_and_systemd_range_are_preserved() {
        assert_eq!(cpu_cores_to_percent("0.004").as_deref(), Some("0.4%"));
        assert_eq!(cpu_cores_to_percent("0.00001"), None);
        assert_eq!(resolve_cpu_total("0.004", 8).as_deref(), Some("0.4%"));
        assert_eq!(quota_usec_to_percent("4000us").as_deref(), Some("0.4%"));
        assert_eq!(cpu_cores_to_percent("1e100"), None);
        assert_eq!(resolve_cpu_total("1e100", 8), None);
        assert_eq!(cpu_cores_to_percent("1.234").as_deref(), Some("123.4%"));
        let l = limits(Some("0.004"), None, Some("0.004"));
        let argv = vec!["sh".to_string()];
        let out = cap_prefix(
            Backend::None,
            true,
            &l,
            argv,
            CpuCap::ScopeHard,
            CapRole::Pane,
        );
        assert!(out.iter().any(|w| w == "CPUQuota=0.4%"), "{out:?}");
        assert!(systemd_cap_args(&l).iter().any(|w| w == "CPUQuota=0.4%"));
        let out_of_range = limits(Some("1e100"), None, Some("1e100"));
        assert!(
            systemd_cap_args(&out_of_range)
                .iter()
                .all(|word| !word.starts_with("CPUQuota="))
        );
        assert_eq!(resolve_cpu_total("1e100", 8), None);
    }

    #[test]
    fn control_request_cache_lookup_does_not_wait_for_startup_probe() {
        use std::sync::{Arc, mpsc};

        let cache = Arc::new(ScopeProbeCache::default());
        let bus_env = ScopeBusEnv {
            runtime_dir: Some("/run/user/1000".into()),
            bus_address: None,
        };
        let probe_cache = Arc::clone(&cache);
        let probe_env = bus_env.clone();
        let (started_tx, started_rx) = mpsc::channel();
        let (finish_tx, finish_rx) = mpsc::channel();
        let probe = std::thread::spawn(move || {
            scope_usable_cached_with(&probe_cache, &probe_env, || {
                started_tx.send(()).unwrap();
                finish_rx.recv().unwrap();
                true
            })
        });

        started_rx.recv().unwrap();
        let request_cache = Arc::clone(&cache);
        let request_env = bus_env.clone();
        let (request_tx, request_rx) = mpsc::channel();
        let request = std::thread::spawn(move || {
            let result = scope_probe_for_control_request_with(&request_cache, &request_env);
            request_tx.send(result).unwrap();
        });
        assert!(
            !request_rx
                .recv_timeout(std::time::Duration::from_millis(250))
                .unwrap()
        );
        request.join().unwrap();
        finish_tx.send(()).unwrap();
        assert!(probe.join().unwrap());
        assert!(scope_probe_for_control_request_with(&cache, &bus_env));
    }

    #[cfg(unix)]
    #[test]
    fn production_scope_probe_path_honors_deadline_for_slow_command() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let fake_systemd_run = dir.path().join("fake-systemd-run");
        std::fs::write(&fake_systemd_run, "#!/bin/sh\nsleep 1\n").unwrap();
        let mut permissions = std::fs::metadata(&fake_systemd_run).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_systemd_run, permissions).unwrap();
        let bus_env = ScopeBusEnv {
            runtime_dir: Some("/run/user/1000".into()),
            bus_address: None,
        };

        assert!(!probe_scope_with_command(
            &bus_env,
            fake_systemd_run.to_str().unwrap(),
            std::time::Duration::from_millis(20),
        ));
    }

    #[test]
    fn cpuinfo_processor_lines_are_counted() {
        let body = "processor\t: 0\nvendor_id\t: X\n\nprocessor\t: 1\nvendor_id\t: X\n";
        assert_eq!(parse_cpuinfo_processors(body), Some(2));
        // "processor" must be the KEY, not a substring of some other field.
        assert_eq!(parse_cpuinfo_processors("model name\t: processor\n"), None);
        assert_eq!(parse_cpuinfo_processors(""), None);
    }

    /// The two host-reading entry points, exercised for real: both are pure
    /// reads of `/sys` + `/proc` with a fallback ladder, and both must produce
    /// an answer on any host without panicking.
    #[test]
    fn host_probes_answer_on_this_machine() {
        // Whatever the source, it is a usable core count. It must NOT be
        // clamped by this test process's own cgroup — that was the bug — but a
        // test can only assert the floor without knowing the hardware.
        assert!(physical_ncpu() >= 1);
        // The fs-reading guard agrees with its pure half on this host's own
        // cgroup, whichever answer that is (a test run from inside a thegn pane
        // legitimately reports `true`).
        let expected = std::fs::read_to_string("/proc/self/cgroup")
            .map(|c| cgroup_in_thegn_slice(&c))
            .unwrap_or(false);
        assert_eq!(inside_thegn_slice(), expected);
    }

    /// The nested-instance guard. A thegn launched inside a pane scope inherits
    /// the ceiling; republishing from there is what ratcheted the shared slice
    /// down a step per nesting level.
    #[test]
    fn nested_instances_are_detected_from_proc_self_cgroup() {
        assert!(cgroup_in_thegn_slice(
            "0::/user.slice/user-1000.slice/user@1000.service/thegn.slice/run-r1.scope\n"
        ));
        assert!(cgroup_in_thegn_slice("0::/thegn.slice\n"));
        // A top-level instance is not nested.
        assert!(!cgroup_in_thegn_slice(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/foot.service\n"
        ));
        assert!(!cgroup_in_thegn_slice("0::/\n"));
        assert!(!cgroup_in_thegn_slice(""));
        // Segment match, not substring: a sibling that merely starts with the
        // name is a different unit.
        assert!(!cgroup_in_thegn_slice(
            "0::/user.slice/thegn.slice-other.scope\n"
        ));
        assert!(!cgroup_in_thegn_slice("0::/user.slice/notthegn.slice\n"));
        // cgroup v1 / hybrid lines carry the path last too.
        assert!(cgroup_in_thegn_slice(
            "1:cpu,cpuacct:/user.slice/thegn.slice/x.scope\n"
        ));
    }

    /// systemd unit names may contain `:`, and `/proc/self/cgroup` does not
    /// escape it: the path is everything after the second colon, not after the
    /// last one. Splitting on the last colon lost `thegn.slice` here.
    #[test]
    fn nested_instance_detection_survives_colons_in_the_cgroup_path() {
        assert!(cgroup_in_thegn_slice(
            "0::/user.slice/user-1000.slice/user@1000.service/thegn.slice/app-a:b.scope\n"
        ));
        assert!(cgroup_in_thegn_slice(
            "1:cpu,cpuacct:/user.slice/thegn.slice/run-x:y.scope\n"
        ));
        assert!(!cgroup_in_thegn_slice(
            "0::/user.slice/app.slice/thegn.slice:other.scope\n"
        ));
    }

    /// Hermeticity: a process that never published a policy (every unit test)
    /// gets no wrapping at all, so nothing here spawns a real scope.
    #[test]
    fn no_published_policy_means_no_wrapping() {
        let argv: Vec<String> = vec!["claude".into(), "-p".into()];
        assert_eq!(wrap_control_argv(argv.clone(), false), argv);
        assert_eq!(wrap_background_argv(argv.clone()), argv);
    }

    #[test]
    fn background_wrap_outcome_names_every_case() {
        assert_eq!(
            background_wrap_outcome(false, false, false, false, false),
            BackgroundWrap::NoPolicy
        );
        assert_eq!(
            background_wrap_outcome(true, false, false, false, false),
            BackgroundWrap::AlreadyCapped
        );
        assert_eq!(
            background_wrap_outcome(false, true, true, true, true),
            BackgroundWrap::Wrapped
        );
        assert_eq!(
            background_wrap_outcome(false, true, false, false, false),
            BackgroundWrap::NotInSlice
        );
        assert_eq!(
            background_wrap_outcome(false, true, true, false, false),
            BackgroundWrap::ScopeUnusable
        );
    }

    #[test]
    fn background_wrapper_reports_only_shared_slice_membership_as_wrapped() {
        let argv = sv(&["sh", "-c", "true"]);

        let nice_limits = limits(None, None, Some("8"));
        let nice = cap_prefix(
            Backend::None,
            true,
            &nice_limits,
            argv.clone(),
            CpuCap::NiceSoft,
            CapRole::Background,
        );
        assert_eq!(
            background_wrap_outcome_for_argv(false, true, &nice, false),
            BackgroundWrap::NotInSlice
        );
        assert!(nice.iter().any(|arg| arg == "nice"));

        let plain = cap_prefix(
            Backend::None,
            true,
            &nice_limits,
            argv.clone(),
            CpuCap::None,
            CapRole::Background,
        );
        assert_eq!(plain, argv);
        assert_eq!(
            background_wrap_outcome_for_argv(false, true, &plain, false),
            BackgroundWrap::NotInSlice
        );

        let memory_only = limits(None, Some("24G"), Some("off"));
        let outside_slice = cap_prefix(
            Backend::None,
            true,
            &memory_only,
            sv(&["sh", "-c", "true"]),
            CpuCap::ScopeHard,
            CapRole::Background,
        );
        assert!(has_systemd_scope(&outside_slice));
        assert!(outside_slice.iter().any(|arg| arg == "MemoryMax=24G"));
        assert!(
            !outside_slice
                .iter()
                .any(|arg| arg.strip_prefix("--slice=") == Some(CPU_SLICE))
        );
        assert_eq!(
            background_wrap_outcome_for_argv(false, true, &outside_slice, true),
            BackgroundWrap::NotInSlice
        );
    }

    #[test]
    fn reporting_wrap_without_policy_is_unchanged_and_says_so() {
        let argv = sv(&["claude", "-p"]);
        assert_eq!(
            wrap_background_argv_reporting(argv.clone()),
            (argv.clone(), BackgroundWrap::NoPolicy)
        );
        assert_eq!(
            wrap_control_argv_reporting(argv.clone(), true),
            (argv, BackgroundWrap::AlreadyCapped)
        );
    }

    fn sv(words: &[&str]) -> Vec<String> {
        words.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn strip_pane_cap_peels_exactly_what_the_cap_prepended() {
        // Round-trip against the real wrapper rather than a hand-written prefix,
        // so a change to the cap's argv shape cannot drift away from the strip.
        let limits = SandboxLimits {
            cpu: Some("8".into()),
            memory: Some("24G".into()),
            ..SandboxLimits::default()
        };
        let inner = sv(&["bwrap", "--bind", "/wt", "/wt", "--", "zsh"]);
        let capped = wrap_provider_pane_argv(inner.clone(), &limits, CpuCap::ScopeHard);
        assert_eq!(capped.first().map(String::as_str), Some("systemd-run"));
        assert!(capped.len() > inner.len(), "the cap must actually wrap");
        assert_eq!(strip_pane_cap(&capped), inner.as_slice());
    }

    #[test]
    fn strip_pane_cap_peels_the_bus_wrapped_scope_form() {
        // With a reachable user manager every scope cap is re-spelled by
        // `keep_bus_for_scope_only` as `env XDG_RUNTIME_DIR=… systemd-run …
        // -- env -u … -u … <inner>`. Observation must still see the bwrap
        // boundary (and a bare host shell must still read as uncontained).
        let limits = SandboxLimits {
            cpu: Some("8".into()),
            memory: Some("24G".into()),
            ..SandboxLimits::default()
        };
        let bus_env = ScopeBusEnv {
            runtime_dir: Some("/run/user/1000".into()),
            bus_address: Some("unix:path=/run/user/1000/bus".into()),
        };
        let bwrap = sv(&["bwrap", "--bind", "/wt", "/wt", "--", "zsh"]);
        let capped = keep_bus_for_scope_only(
            cap_prefix(
                Backend::Bwrap,
                true,
                &limits,
                bwrap.clone(),
                CpuCap::ScopeHard,
                CapRole::Pane,
            ),
            &bus_env,
        );
        assert_eq!(capped.first().map(String::as_str), Some("env"));
        assert_eq!(strip_pane_cap(&capped), bwrap.as_slice());
        assert_eq!(strip_cap(&capped), bwrap.as_slice());
        assert_eq!(crate::sandbox_truth::observed(&capped), Backend::Bwrap);

        let host = sv(&["bash", "-lc", "cargo build"]);
        let capped_host = keep_bus_for_scope_only(
            cap_prefix(
                Backend::None,
                true,
                &limits,
                host.clone(),
                CpuCap::ScopeHard,
                CapRole::Pane,
            ),
            &bus_env,
        );
        assert_eq!(strip_pane_cap(&capped_host), host.as_slice());
        assert_eq!(crate::sandbox_truth::observed(&capped_host), Backend::None);

        // Only the exact bus assignments count as our prefix.
        let foreign = sv(&[
            "env",
            "FOO=1",
            "systemd-run",
            "--user",
            "--scope",
            "--",
            "zsh",
        ]);
        assert_eq!(strip_pane_cap(&foreign), foreign.as_slice());
    }

    #[test]
    fn strip_pane_cap_leaves_a_real_systemd_sandbox_alone() {
        // The Systemd BACKEND is a transient unit (`--pty`), not a scope. If the
        // strip touched this, a genuinely sandboxed pane would read as
        // uncontained — and `panes.rs` would then drop its sandbox.
        let backend = sv(&[
            "systemd-run",
            "--user",
            "--pty",
            "--quiet",
            "--collect",
            "--working-directory=/wt",
            "-p",
            "PrivateTmp=yes",
            "--",
            "zsh",
        ]);
        assert_eq!(strip_pane_cap(&backend), backend.as_slice());
    }

    #[test]
    fn strip_pane_cap_ignores_argv_it_did_not_produce() {
        for argv in [
            sv(&["bwrap", "--bind", "/wt", "/wt", "zsh"]),
            sv(&["podman", "run", "--rm", "img", "zsh"]),
            // `--scope` but no `--` separator, and a separator with nothing after
            // it: neither is a shape the cap emits.
            sv(&["systemd-run", "--user", "--scope", "zsh"]),
            sv(&["systemd-run", "--user", "--scope", "--"]),
            Vec::new(),
        ] {
            assert_eq!(strip_pane_cap(&argv), argv.as_slice(), "argv: {argv:?}");
        }
    }

    #[test]
    fn strip_soft_cap_peels_exactly_what_the_soft_cap_prepended() {
        let limits = SandboxLimits {
            cpu: Some("8".into()),
            ..SandboxLimits::default()
        };
        let inner = sv(&["bwrap", "--bind", "/wt", "/wt", "--", "zsh"]);
        let capped = wrap_provider_pane_argv(inner.clone(), &limits, CpuCap::NiceSoft);
        assert!(capped.len() > inner.len(), "the soft cap must wrap");
        assert_eq!(strip_soft_cap(&capped), inner.as_slice());

        let nice_level = CPU_NICE.to_string();
        let with_ionice = [
            vec![
                "ionice".into(),
                "-c3".into(),
                "nice".into(),
                "-n".into(),
                nice_level.clone(),
            ],
            sv(&["bwrap", "--", "zsh"]),
        ]
        .concat();
        let without_ionice = [
            vec!["nice".into(), "-n".into(), nice_level],
            sv(&["bwrap", "--", "zsh"]),
        ]
        .concat();
        assert_eq!(strip_soft_cap(&with_ionice), sv(&["bwrap", "--", "zsh"]));
        assert_eq!(strip_soft_cap(&without_ionice), sv(&["bwrap", "--", "zsh"]));
    }

    #[test]
    fn strip_soft_cap_ignores_argv_it_did_not_produce() {
        let nice_level = CPU_NICE.to_string();
        for argv in [
            sv(&["nice", "-n", "5", "bwrap"]),
            sv(&["nice", "bwrap"]),
            sv(&["ionice", "-c3", "bwrap"]),
            [
                sv(&["ionice", "-c2", "nice", "-n"]),
                vec![nice_level.clone(), "bwrap".into()],
            ]
            .concat(),
            [sv(&["nice", "-n"]), vec![nice_level]].concat(),
            Vec::new(),
        ] {
            assert_eq!(strip_soft_cap(&argv), argv.as_slice(), "argv: {argv:?}");
        }

        let limits = SandboxLimits {
            cpu: Some("8".into()),
            memory: Some("24G".into()),
            ..SandboxLimits::default()
        };
        let hard_capped =
            wrap_provider_pane_argv(sv(&["bwrap", "--", "zsh"]), &limits, CpuCap::ScopeHard);
        assert_eq!(strip_cap(&hard_capped), strip_pane_cap(&hard_capped));
    }
}
