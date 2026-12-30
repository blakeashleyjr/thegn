//! Host-side reverse-tunnel supervisor (P0b/P1).
//!
//! For a provider worktree, run an in-sandbox `thegn bridge-revtunnel <port>` (the
//! resident musl bridge) and pump [`thegn_svc::revtunnel::run_host`] over the
//! provider exec stream, so a process *inside* the sprite reaching
//! `127.0.0.1:<port>` transparently hits a real **host** service — e.g. the
//! embedded host nix cache, a host `localhost` DB/API, or a host-bound MCP
//! server.
//!
//! The tunnel mechanics (`run_host`/`run_sandbox`/`exec_stream`) are mock-tested
//! in `thegn-svc`; this is the thin lifecycle glue (start per worktree, stop on
//! close), modeled on the forward/VPN supervisors. `Clone` (Arc inside) so it can
//! be captured into the off-loop `spawn_blocking` bridge-setup task.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use thegn_core::config::TunnelDeadlineSecs;
use thegn_svc::provider::{ExecSpec, Provider};
use thegn_svc::revtunnel::{
    HostLimits, TcpDialer, TunnelDeadlines, clamp_permits, exec_stream, run_host_with_limits,
};
use tokio::runtime::Handle;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

/// Emit the process-wide reverse-tunnel rejection deltas for one perf interval.
pub(crate) fn report_rejection_counts(interval_seconds: f64) {
    static PREVIOUS: OnceLock<Mutex<thegn_svc::revtunnel::RejectionCounts>> = OnceLock::new();
    let current = thegn_svc::revtunnel::rejection_counts();
    let previous = PREVIOUS.get_or_init(|| Mutex::new(Default::default()));
    let mut previous = match previous.lock() {
        Ok(previous) => previous,
        Err(_) => return,
    };
    let delta = thegn_svc::revtunnel::RejectionCounts {
        connection_limit: current
            .connection_limit
            .saturating_sub(previous.connection_limit),
        global_connection_limit: current
            .global_connection_limit
            .saturating_sub(previous.global_connection_limit),
        duplicate_id: current.duplicate_id.saturating_sub(previous.duplicate_id),
        dial_timeout: current.dial_timeout.saturating_sub(previous.dial_timeout),
        accept_transient: current
            .accept_transient
            .saturating_sub(previous.accept_transient),
        write_stall: current.write_stall.saturating_sub(previous.write_stall),
        idle: current.idle.saturating_sub(previous.idle),
        lifetime: current.lifetime.saturating_sub(previous.lifetime),
    };
    *previous = current;
    if delta == Default::default() {
        return;
    }
    tracing::info!(
        target: "thegn::perf::revtunnel",
        interval_seconds,
        connection_limit = delta.connection_limit,
        global_connection_limit = delta.global_connection_limit,
        duplicate_id = delta.duplicate_id,
        dial_timeout = delta.dial_timeout,
        accept_transient = delta.accept_transient,
        write_stall = delta.write_stall,
        idle = delta.idle,
        lifetime = delta.lifetime,
        "reverse-tunnel rejection counts"
    );
}

/// `(worktree, sandbox_port)` → the identity it was started with and its
/// supervisor task (self-healing pump loop).
type Tasks = Arc<Mutex<HashMap<(String, u16), (TunnelIdentity, JoinHandle<()>)>>>;

/// What a running tunnel captured at spawn. The reconnect loop reuses these
/// values, so a later `start` with a different identity restarts the tunnel
/// instead of leaving it on stale settings.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TunnelIdentity {
    sandbox_id: String,
    bridge_sha256: String,
    host_target: String,
    max_connections: usize,
    deadline_secs: TunnelDeadlineSecs,
}

/// Decide whether `start` must spawn for `key`: an entry with the same
/// identity is kept (idempotent), a changed one is aborted and replaced. An
/// entry whose loop already ended (its sandbox was gone) is replaced too, so a
/// sandbox recreated under the same name gets its tunnels back.
fn needs_spawn(
    tasks: &mut HashMap<(String, u16), (TunnelIdentity, JoinHandle<()>)>,
    key: &(String, u16),
    identity: &TunnelIdentity,
) -> (bool, Option<JoinHandle<()>>) {
    match tasks.get(key) {
        Some((running, task)) if running == identity && !task.is_finished() => (false, None),
        Some(_) => {
            if let Some((_, task)) = tasks.remove(key) {
                task.abort();
                (true, Some(task))
            } else {
                (true, None)
            }
        }
        None => (true, None),
    }
}

/// Abort and forget `worktree`'s tunnels whose sandbox port is not in `keep`.
fn prune_worktree(
    tasks: &mut HashMap<(String, u16), (TunnelIdentity, JoinHandle<()>)>,
    worktree: &str,
    keep: &[u16],
) -> Vec<JoinHandle<()>> {
    let stale: Vec<(String, u16)> = tasks
        .keys()
        .filter(|(wt, port)| wt == worktree && !keep.contains(port))
        .cloned()
        .collect();
    stale
        .into_iter()
        .filter_map(|key| tasks.remove(&key).map(|(_, task)| task))
        .inspect(|task| task.abort())
        .collect()
}

/// Keep the first requested target for each sandbox port.
fn deduplicate_ports(tunnels: Vec<(u16, String)>) -> Vec<(u16, String)> {
    let mut seen = HashSet::new();
    tunnels
        .into_iter()
        .filter(|(port, _)| seen.insert(*port))
        .collect()
}

/// Latches the "no resident bridge → tunnels disabled" warning to one emission
/// (`start_all` runs on every worktree switch; the operator only needs telling once).
static BRIDGE_MISSING_WARNED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Reconnect backoff floor: the delay after the first failed/short-lived tunnel
/// attempt before the supervisor dials again.
const BACKOFF_BASE: Duration = Duration::from_millis(500);
/// Reconnect backoff ceiling: repeated failures cap here so a persistently-down
/// provider is retried at a steady, cheap cadence rather than hammered.
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// A tunnel session that stayed up at least this long counts as "healthy" — the
/// next reconnect resets to [`BACKOFF_BASE`] instead of continuing to grow, so a
/// transient WSS blip on a long-lived tunnel doesn't push us toward the ceiling.
const BACKOFF_RESET_AFTER: Duration = Duration::from_secs(10);

/// Next reconnect delay given how long the last attempt's session lasted and the
/// current backoff. A session that ran at least [`BACKOFF_RESET_AFTER`] resets to
/// the floor; anything shorter (a fast failure) doubles up to [`BACKOFF_MAX`].
/// Pure so the policy is unit-tested without driving the async loop.
fn next_backoff(session_lasted: Duration, current: Duration) -> Duration {
    if session_lasted >= BACKOFF_RESET_AFTER {
        BACKOFF_BASE
    } else {
        (current * 2).min(BACKOFF_MAX)
    }
}

pub(crate) struct TunnelRunLimits {
    max_connections: usize,
    global_permits: Arc<Semaphore>,
    deadline_secs: TunnelDeadlineSecs,
}

fn host_deadlines(deadlines: TunnelDeadlineSecs) -> TunnelDeadlines {
    TunnelDeadlines {
        write_stall: Duration::from_secs(deadlines.write_stall),
        idle: deadlines.idle.map(Duration::from_secs),
        lifetime: deadlines.lifetime.map(Duration::from_secs),
    }
}

fn bridge_argv(
    bridge_path: String,
    port: u16,
    max_connections: usize,
    deadlines: &TunnelDeadlineSecs,
) -> Vec<String> {
    let forward_defaults = thegn_core::config::ForwardConfig::default();
    let defaults = forward_defaults.tunnel_deadlines();
    let mut argv = vec![
        bridge_path,
        "bridge-revtunnel".to_string(),
        port.to_string(),
    ];
    // The sandbox endpoint holds accepted sockets against its own cap, so it
    // must match the host's configured cap rather than the built-in default.
    if max_connections != forward_defaults.reverse_max_connections {
        argv.extend(["--max-connections".to_string(), max_connections.to_string()]);
    }
    if deadlines.write_stall != defaults.write_stall {
        argv.extend([
            "--write-stall-secs".to_string(),
            deadlines.write_stall.to_string(),
        ]);
    }
    if deadlines.idle != defaults.idle {
        argv.extend([
            "--idle-secs".to_string(),
            deadlines.idle.unwrap_or(0).to_string(),
        ]);
    }
    if deadlines.lifetime != defaults.lifetime {
        argv.extend([
            "--lifetime-secs".to_string(),
            deadlines.lifetime.unwrap_or(0).to_string(),
        ]);
    }
    argv
}

fn tunnel_exec_argv(
    bridge: &crate::bridge_sup::ResidentBridge,
    port: u16,
    max_connections: usize,
    deadlines: &TunnelDeadlineSecs,
) -> Vec<String> {
    let argv = bridge_argv(bridge.path().to_string(), port, max_connections, deadlines);
    crate::bridge_sup::verified_exec_argv(bridge, &argv[1..])
}

/// The active worktree and the generation of its latest activation.
#[derive(Default)]
struct Active {
    worktree: Option<String>,
    generation: u64,
    /// Worktrees whose sandbox is being destroyed or recycled, with the number
    /// of `StoppedHold`s on each. No ticket for one is ever admitted.
    held: HashMap<String, usize>,
}

/// Permission to arm tunnels for one activation of a worktree. Arming happens
/// off-loop and can finish after the worktree was left or closed; a ticket that
/// is no longer current starts nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ArmTicket {
    worktree: String,
    generation: u64,
}

impl Active {
    fn admits(&self, ticket: &ArmTicket) -> bool {
        self.generation == ticket.generation && self.worktree.as_ref() == Some(&ticket.worktree)
    }
}

/// The event loop's supervisor, for the close and destroy threads, which only
/// have the worktree path. Unset in one-shot CLI processes.
static GLOBAL: OnceLock<ReverseTunnelSupervisor> = OnceLock::new();

pub(crate) fn set_global(sup: ReverseTunnelSupervisor) {
    if GLOBAL.set(sup).is_err() {
        tracing::debug!(target: "thegn::revtunnel", "reverse-tunnel supervisor already installed");
    }
}

/// Stop a closing worktree's tunnels by host path. Call it where the close is
/// decided, not from queued cleanup: by then the path may be open again.
pub(crate) fn stop_worktree(worktree: &str) {
    if let Some(sup) = GLOBAL.get() {
        sup.stop_worktree(worktree);
    }
}

/// Stop a worktree's tunnels and keep them stopped until the hold is dropped.
/// `None` in a process without a supervisor. Blocks briefly: off-loop only.
pub(crate) fn hold_stopped(worktree: &str) -> Option<StoppedHold> {
    GLOBAL.get().map(|sup| sup.hold_stopped(worktree))
}

/// Keeps one worktree from arming tunnels while its sandbox is torn down.
/// Tickets issued before or during the hold stay stale after it ends.
pub(crate) struct StoppedHold {
    sup: ReverseTunnelSupervisor,
    worktree: String,
}

impl Drop for StoppedHold {
    fn drop(&mut self) {
        let mut active = lock(&self.sup.active);
        if let Some(count) = active.held.get_mut(&self.worktree) {
            *count -= 1;
            if *count == 0 {
                active.held.remove(&self.worktree);
            }
        }
    }
}

/// Wait for an aborted tunnel task to be canceled by its runtime.
#[cfg(test)]
pub(crate) async fn wait_finished(task: &tokio::task::AbortHandle) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while !task.is_finished() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the tunnel task ends");
}

#[derive(Clone, Default)]
pub struct ReverseTunnelSupervisor {
    /// Locked before `tasks`, and held while a tunnel is registered, so a stop
    /// either invalidates the ticket first or finds the registered task.
    active: Arc<Mutex<Active>>,
    tasks: Tasks,
    global_permits: Arc<OnceLock<Arc<Semaphore>>>,
}

pub(crate) struct StartAllArgs<'a> {
    pub(crate) handle: &'a Handle,
    pub(crate) cfg: &'a thegn_core::config::Config,
    pub(crate) env: &'a thegn_core::env::Environment,
    pub(crate) sandbox_id: &'a str,
    pub(crate) bridge: &'a crate::bridge_sup::ResidentBridge,
    pub(crate) ticket: &'a ArmTicket,
    pub(crate) tunnels: Vec<(u16, String)>,
}

impl ReverseTunnelSupervisor {
    pub fn new() -> Self {
        Self::default()
    }

    fn global_permits(&self, total: usize) -> Arc<Semaphore> {
        self.global_permits
            .get_or_init(|| Arc::new(Semaphore::new(clamp_permits(total))))
            .clone()
    }

    /// Make `worktree` the active one: tunnels of every other worktree are
    /// stopped, and the returned ticket lets the off-loop connect arm this one.
    /// While its sandbox is being torn down the ticket arms nothing.
    pub(crate) fn activate(&self, worktree: &str) -> ArmTicket {
        let mut active = lock(&self.active);
        active.generation = active.generation.wrapping_add(1);
        active.worktree = (!active.held.contains_key(worktree)).then(|| worktree.to_string());
        lock(&self.tasks).retain(|(wt, _), (_, task)| {
            let keep = wt == worktree;
            if !keep {
                task.abort();
            }
            keep
        });
        ArmTicket {
            worktree: worktree.to_string(),
            generation: active.generation,
        }
    }

    /// No worktree is selected (a terminal, or an empty session): stop every
    /// tunnel, including any a connect still in flight would start.
    pub(crate) fn deactivate(&self) {
        let mut active = lock(&self.active);
        active.worktree = None;
        for (_, (_, task)) in lock(&self.tasks).drain() {
            task.abort();
        }
    }

    /// See the free function `hold_stopped`.
    fn hold_stopped(&self, worktree: &str) -> StoppedHold {
        let stopped = {
            let mut active = lock(&self.active);
            *active.held.entry(worktree.to_string()).or_insert(0) += 1;
            if active.worktree.as_deref() == Some(worktree) {
                active.worktree = None;
            }
            prune_worktree(&mut lock(&self.tasks), worktree, &[])
        };
        // An abort only takes effect once the runtime polls the task. Give it a
        // moment, so the exec is closed before the sandbox is destroyed.
        let deadline = Instant::now() + Duration::from_secs(1);
        while stopped.iter().any(|task| !task.is_finished()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        StoppedHold {
            sup: self.clone(),
            worktree: worktree.to_string(),
        }
    }

    /// Register a tunnel task if `ticket` is still admitted, as `start` does
    /// but without a provider. Returns whether it was registered.
    #[cfg(test)]
    pub(crate) fn arm_for_test(&self, ticket: &ArmTicket, port: u16, task: JoinHandle<()>) -> bool {
        let active = lock(&self.active);
        if !active.admits(ticket) {
            task.abort();
            return false;
        }
        self.track_for_test(&ticket.worktree, port, task);
        true
    }

    /// Register a tunnel task without a provider, for tests of the callers
    /// that must stop it.
    #[cfg(test)]
    pub(crate) fn track_for_test(&self, worktree: &str, port: u16, task: JoinHandle<()>) {
        let identity = TunnelIdentity {
            sandbox_id: "sandbox".into(),
            bridge_sha256: String::new(),
            host_target: "127.0.0.1:9000".into(),
            max_connections: 1,
            deadline_secs: thegn_core::config::ForwardConfig::default().tunnel_deadlines(),
        };
        lock(&self.tasks).insert((worktree.to_string(), port), (identity, task));
    }

    /// The process-wide supervisor, installed on first use by tests.
    #[cfg(test)]
    pub(crate) fn global_for_test() -> Self {
        GLOBAL.get_or_init(Self::new).clone()
    }

    /// Whether a live tunnel task exists for `(worktree, sandbox_port)`. False
    /// once its loop ended because the sandbox is gone.
    #[allow(dead_code)] // public API; exercised by tests, not yet by non-test callers
    pub fn has(&self, worktree: &str, sandbox_port: u16) -> bool {
        self.tasks
            .lock()
            .map(|t| {
                t.get(&(worktree.to_string(), sandbox_port))
                    .is_some_and(|(_, task)| !task.is_finished())
            })
            .unwrap_or(false)
    }

    /// Start a reverse tunnel for `ticket`'s worktree: bind `sandbox_port`
    /// inside the sandbox (via the verified resident bridge) and forward every
    /// connection to the host `host_target` (`host:port`, e.g. the host nix
    /// cache). Idempotent per `(worktree, sandbox_port)` while the sandbox,
    /// bridge digest, target, per-run cap and deadlines are unchanged; a changed
    /// value restarts the tunnel so it reaches the running supervisor. Does
    /// nothing once the worktree was left or closed after `ticket` was issued.
    /// `handle` is the tokio runtime to spawn the pump on (callers run inside
    /// `spawn_blocking`, which has no ambient runtime).
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        &self,
        handle: &Handle,
        ticket: &ArmTicket,
        provider: Provider,
        sandbox_id: String,
        bridge: crate::bridge_sup::ResidentBridge,
        sandbox_port: u16,
        host_target: String,
        limits: TunnelRunLimits,
    ) {
        let key = (ticket.worktree.clone(), sandbox_port);
        let active = lock(&self.active);
        if !active.admits(ticket) {
            return;
        }
        let mut tasks = lock(&self.tasks);
        let identity = TunnelIdentity {
            sandbox_id: sandbox_id.clone(),
            bridge_sha256: bridge.sha256().to_string(),
            host_target: host_target.clone(),
            max_connections: limits.max_connections,
            deadline_secs: limits.deadline_secs,
        };
        let (should_spawn, stale_task) = needs_spawn(&mut tasks, &key, &identity);
        drop(stale_task);
        if !should_spawn {
            return;
        }
        let task = handle.spawn(async move {
            let spec = ExecSpec {
                argv: tunnel_exec_argv(
                    &bridge,
                    sandbox_port,
                    limits.max_connections,
                    &limits.deadline_secs,
                ),
                tty: false,
                cols: 0,
                rows: 0,
                env: Vec::new(),
                cwd: None,
            };
            // Self-heal: keep the tunnel up while the worktree is active. A single
            // WSS hiccup (exec open failure, or the pump ending) previously killed
            // the tunnel permanently — the entry stayed in the map so `start`
            // never re-ran it — which surfaces in-sandbox as `ConnectionRefused`
            // on the injected proxy URL. Now we reconnect with bounded backoff;
            // the task ends when the supervisor aborts it (switch, close,
            // teardown), or when the provider says the sandbox no longer exists.
            let mut backoff = BACKOFF_BASE;
            loop {
                let started = Instant::now();
                match provider.open_exec(&sandbox_id, &spec).await {
                    Ok(session) => {
                        let stream = exec_stream(session);
                        if let Err(e) = run_host_with_limits(
                            stream,
                            TcpDialer {
                                addr: host_target.clone(),
                            },
                            HostLimits {
                                max_connections: limits.max_connections,
                                global_permits: limits.global_permits.clone(),
                                deadlines: host_deadlines(limits.deadline_secs),
                            },
                        )
                        .await
                        {
                            thegn_core::msg::warn(&format!(
                                "reverse tunnel ended: {e} (reconnecting)"
                            ));
                        }
                    }
                    Err(e) if thegn_svc::provider::is_exec_target_missing(&e) => {
                        thegn_core::msg::warn(&format!(
                            "reverse tunnel stopped: sandbox {sandbox_id} no longer exists"
                        ));
                        return;
                    }
                    Err(e) => {
                        thegn_core::msg::warn(&format!(
                            "reverse tunnel exec failed: {e} (reconnecting)"
                        ));
                    }
                }
                backoff = next_backoff(started.elapsed(), backoff);
                tokio::time::sleep(backoff).await;
            }
        });
        tasks.insert(key, (identity, task));
    }

    /// Arm every `(sandbox_port, host_target)` reverse tunnel for a provider
    /// `worktree`, resolving the exec-API provider once. Tunnels of `worktree`
    /// whose port is no longer requested (a removed `reverse_forwards` spec or
    /// a missing host-cache port) are stopped first.
    ///
    /// Unlike `crate::agent::native_bridge_provider`, this deliberately ignores
    /// the provider's *transient* native-exec health cooldown: that gate is right
    /// for a one-shot control-plane call, but a reverse tunnel is a persistent
    /// supervisor that already reconnects with bounded backoff. Gating it on the
    /// instantaneous health at worktree-switch would leave the port unbound (e.g.
    /// the nix-cache `:8484` "could not connect") until the next switch. Only the
    /// durable gates apply: `exec != cli` and the provider has a native exec API.
    pub(crate) fn start_all(&self, args: StartAllArgs<'_>) {
        let StartAllArgs {
            handle,
            cfg,
            env,
            sandbox_id,
            bridge,
            ticket,
            tunnels,
        } = args;
        let tunnels = deduplicate_ports(tunnels);
        {
            let active = lock(&self.active);
            if !active.admits(ticket) {
                return;
            }
            let keep: Vec<u16> = tunnels.iter().map(|(port, _)| *port).collect();
            drop(prune_worktree(
                &mut lock(&self.tasks),
                &ticket.worktree,
                &keep,
            ));
        }
        if tunnels.is_empty() {
            return;
        }
        // Reverse tunnels ride the verified resident musl bridge installed by
        // `agent::ensure_remote_bridge`. With no local bridge binary configured
        // (`THEGN_BRIDGE_BINARY` / a `thegn-musl` next to the exe) that push is skipped,
        // so `bridge-revtunnel` would exec a missing binary and the port never binds —
        // surfacing in-sandbox as `:8484 could not connect`. Warn once and skip rather
        // than spawn dead reconnect loops.
        if crate::bridge_sup::bridge_binary_path().is_none() {
            if !BRIDGE_MISSING_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                thegn_core::msg::warn(&format!(
                    "reverse tunnels (nix cache :8484) disabled: no resident bridge binary — {} \
                         (from source: `just bridge` / `nix build .#thegn-musl`)",
                    crate::bridge_sup::BRIDGE_MISSING_HINT
                ));
            }
            return;
        }
        // Only the durable gates apply (exec != cli, provider has a native exec
        // API); `Provider` isn't `Clone`, so build a fresh one per tunnel.
        let pc = match cfg.env.get(&env.name) {
            Some(e)
                if e.provider.exec != thegn_core::config::ProviderExecMode::Cli
                    && thegn_svc::provider::exec_api_by_name(&e.provider.provider) =>
            {
                &e.provider
            }
            _ => return,
        };
        let max_connections = cfg.forward.reverse_max_connections;
        let deadline_secs = cfg.forward.tunnel_deadlines();
        for (sandbox_port, host_target) in tunnels {
            let Some(provider) = crate::provider_factory::provider_for(pc) else {
                return;
            };
            let global_permits = self.global_permits(cfg.forward.reverse_max_connections_total);
            self.start(
                handle,
                ticket,
                provider,
                sandbox_id.to_string(),
                bridge.clone(),
                sandbox_port,
                host_target,
                TunnelRunLimits {
                    max_connections,
                    global_permits: global_permits.clone(),
                    deadline_secs,
                },
            );
        }
    }

    /// Stop and forget all tunnels for `worktree` (called when it is closed),
    /// including any a connect still in flight would start.
    pub fn stop_worktree(&self, worktree: &str) {
        let mut active = lock(&self.active);
        if active.worktree.as_deref() == Some(worktree) {
            active.worktree = None;
        }
        lock(&self.tasks).retain(|(wt, _), (_, h)| {
            if wt == worktree {
                h.abort();
                false
            } else {
                true
            }
        });
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tunnel_exec_argv_runs_through_the_verify_wrapper() {
        let bridge = crate::bridge_sup::resident_bridge_for(b"tunnel bridge");
        let deadlines = thegn_core::config::ForwardConfig::default().tunnel_deadlines();
        let argv = tunnel_exec_argv(&bridge, 8383, 256, &deadlines);
        assert_eq!(&argv[..2], &["/bin/sh", "-c"]);
        assert_eq!(
            &argv[3..6],
            &["thegn-bridge", bridge.path(), bridge.sha256()]
        );
        assert_eq!(&argv[6..], &["bridge-revtunnel", "8383"]);
    }

    #[test]
    fn backoff_grows_on_fast_failure_and_resets_when_healthy() {
        // A fast failure (session barely lasted) doubles the backoff …
        let b1 = next_backoff(Duration::from_millis(50), BACKOFF_BASE);
        assert_eq!(b1, BACKOFF_BASE * 2);
        let b2 = next_backoff(Duration::from_millis(50), b1);
        assert_eq!(b2, BACKOFF_BASE * 4);
        // … but never past the ceiling.
        let capped = next_backoff(Duration::from_millis(50), BACKOFF_MAX);
        assert_eq!(capped, BACKOFF_MAX);
        // A session that stayed up long enough resets to the floor.
        let reset = next_backoff(BACKOFF_RESET_AFTER, BACKOFF_MAX);
        assert_eq!(reset, BACKOFF_BASE);
        let reset_longer = next_backoff(Duration::from_secs(300), b2);
        assert_eq!(reset_longer, BACKOFF_BASE);
    }

    #[test]
    fn bridge_argv_only_adds_nondefault_deadline_flags() {
        let defaults = thegn_core::config::ForwardConfig::default().tunnel_deadlines();
        assert_eq!(
            bridge_argv("/bridge".to_string(), 8383, 256, &defaults),
            vec![
                "/bridge".to_string(),
                "bridge-revtunnel".to_string(),
                "8383".to_string(),
            ]
        );

        let cases = [
            (
                TunnelDeadlineSecs {
                    write_stall: 5,
                    ..defaults
                },
                vec![
                    "/bridge",
                    "bridge-revtunnel",
                    "8383",
                    "--write-stall-secs",
                    "5",
                ],
            ),
            (
                TunnelDeadlineSecs {
                    idle: None,
                    ..defaults
                },
                vec!["/bridge", "bridge-revtunnel", "8383", "--idle-secs", "0"],
            ),
            (
                TunnelDeadlineSecs {
                    lifetime: None,
                    ..defaults
                },
                vec![
                    "/bridge",
                    "bridge-revtunnel",
                    "8383",
                    "--lifetime-secs",
                    "0",
                ],
            ),
            (
                TunnelDeadlineSecs {
                    write_stall: 5,
                    idle: None,
                    lifetime: Some(9),
                },
                vec![
                    "/bridge",
                    "bridge-revtunnel",
                    "8383",
                    "--write-stall-secs",
                    "5",
                    "--idle-secs",
                    "0",
                    "--lifetime-secs",
                    "9",
                ],
            ),
        ];
        for (deadlines, expected) in cases {
            assert_eq!(
                bridge_argv("/bridge".to_string(), 8383, 256, &deadlines),
                expected.into_iter().map(String::from).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn bridge_argv_passes_configured_connection_cap_to_the_sandbox() {
        let defaults = thegn_core::config::ForwardConfig::default().tunnel_deadlines();
        for (cap, expected) in [
            (
                17,
                vec![
                    "/bridge",
                    "bridge-revtunnel",
                    "8383",
                    "--max-connections",
                    "17",
                ],
            ),
            (
                0,
                vec![
                    "/bridge",
                    "bridge-revtunnel",
                    "8383",
                    "--max-connections",
                    "0",
                ],
            ),
            (256, vec!["/bridge", "bridge-revtunnel", "8383"]),
        ] {
            assert_eq!(
                bridge_argv("/bridge".to_string(), 8383, cap, &defaults),
                expected.into_iter().map(String::from).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn host_deadline_conversion_preserves_config_zero_rules() {
        assert_eq!(
            host_deadlines(TunnelDeadlineSecs {
                write_stall: 60,
                idle: None,
                lifetime: Some(9),
            }),
            TunnelDeadlines {
                write_stall: Duration::from_secs(60),
                idle: None,
                lifetime: Some(Duration::from_secs(9)),
            }
        );
    }

    #[test]
    fn global_permits_are_latched_and_shared_by_supervisor_clones() {
        let supervisor = ReverseTunnelSupervisor::new();
        let first = supervisor.global_permits(3);
        assert_eq!(first.available_permits(), 3);

        let second = supervisor.global_permits(7);
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(second.available_permits(), 3);

        let cloned = supervisor.clone();
        let from_clone = cloned.global_permits(11);
        assert!(Arc::ptr_eq(&first, &from_clone));
        assert_eq!(from_clone.available_permits(), 3);
    }

    #[test]
    fn supervisor_tracks_and_clears_by_worktree() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let _g = rt.enter();
        let sup = ReverseTunnelSupervisor::new();
        {
            let mut t = sup.tasks.lock().unwrap();
            t.insert(("/wt/a".into(), 8383), (identity("a"), rt.spawn(async {})));
            t.insert(("/wt/a".into(), 5432), (identity("a"), rt.spawn(async {})));
            t.insert(("/wt/b".into(), 8383), (identity("b"), rt.spawn(async {})));
        }
        assert!(sup.has("/wt/a", 8383));
        assert!(sup.has("/wt/b", 8383));
        sup.stop_worktree("/wt/a");
        assert!(!sup.has("/wt/a", 8383));
        assert!(!sup.has("/wt/a", 5432));
        assert!(sup.has("/wt/b", 8383), "other worktree's tunnel survives");
    }

    fn identity(target: &str) -> TunnelIdentity {
        TunnelIdentity {
            sandbox_id: "sandbox".into(),
            bridge_sha256: "digest".into(),
            host_target: target.into(),
            max_connections: 256,
            deadline_secs: thegn_core::config::ForwardConfig::default().tunnel_deadlines(),
        }
    }

    #[test]
    fn changed_limits_restart_a_running_tunnel_and_same_identity_is_kept() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let _g = rt.enter();
        let key = ("/wt/a".to_string(), 8484);
        let mut tasks = HashMap::new();
        let base = identity("127.0.0.1:9000");
        assert!(needs_spawn(&mut tasks, &key, &base).0);
        tasks.insert(
            key.clone(),
            (base.clone(), rt.spawn(std::future::pending())),
        );
        assert!(
            !needs_spawn(&mut tasks, &key, &base).0,
            "unchanged is idempotent"
        );
        assert!(tasks.contains_key(&key));

        let mut edits = Vec::new();
        let mut cap = base.clone();
        cap.max_connections = 8;
        edits.push(cap);
        let mut deadlines = base.clone();
        deadlines.deadline_secs.idle = Some(30);
        edits.push(deadlines);
        let mut write_stall = base.clone();
        write_stall.deadline_secs.write_stall = 5;
        edits.push(write_stall);
        edits.push(identity("127.0.0.1:9001"));
        let mut digest = base.clone();
        digest.bridge_sha256 = "other".into();
        edits.push(digest);
        for edited in edits {
            let old = rt.spawn(std::future::pending::<()>());
            let old_abort = old.abort_handle();
            tasks.insert(key.clone(), (base.clone(), old));
            let (should_spawn, stale_task) = needs_spawn(&mut tasks, &key, &edited);
            assert!(should_spawn, "{edited:?}");
            assert!(!tasks.contains_key(&key), "stale tunnel is removed");
            let stale_task = stale_task.expect("changed identity returns its canceled task");
            let error = rt.block_on(stale_task).unwrap_err();
            assert!(error.is_cancelled(), "stale tunnel is aborted");
            assert!(old_abort.is_finished());
        }
    }

    #[test]
    fn start_reapplies_changed_limits_through_the_production_entry_point() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let _g = rt.enter();
        let sup = ReverseTunnelSupervisor::new();
        let bridge = crate::bridge_sup::resident_bridge_for(b"start limits test");
        let key = ("/wt/a".to_string(), 8484);
        let ticket = sup.activate(&key.0);
        let deadline_secs = thegn_core::config::ForwardConfig::default().tunnel_deadlines();
        let limits = |max_connections, deadline_secs| TunnelRunLimits {
            max_connections,
            global_permits: Arc::new(Semaphore::new(16)),
            deadline_secs,
        };

        sup.start(
            rt.handle(),
            &ticket,
            Provider::Sprites(thegn_svc::provider::SpritesProvider::new(
                "https://invalid.example",
                "",
                "sandbox",
            )),
            "sandbox".into(),
            bridge.clone(),
            key.1,
            "127.0.0.1:9000".into(),
            limits(256, deadline_secs),
        );
        let first_abort = sup.tasks.lock().unwrap()[&key].1.abort_handle();

        sup.start(
            rt.handle(),
            &ticket,
            Provider::Sprites(thegn_svc::provider::SpritesProvider::new(
                "https://invalid.example",
                "",
                "sandbox",
            )),
            "sandbox".into(),
            bridge.clone(),
            key.1,
            "127.0.0.1:9000".into(),
            limits(256, deadline_secs),
        );
        assert!(!first_abort.is_finished(), "unchanged start stays active");

        let mut changed_deadlines = deadline_secs;
        changed_deadlines.idle = Some(30);
        sup.start(
            rt.handle(),
            &ticket,
            Provider::Sprites(thegn_svc::provider::SpritesProvider::new(
                "https://invalid.example",
                "",
                "sandbox",
            )),
            "sandbox".into(),
            bridge,
            key.1,
            "127.0.0.1:9000".into(),
            limits(8, changed_deadlines),
        );
        // The changed start aborts the old supervisor.
        rt.block_on(wait_finished(&first_abort));
        let tasks = sup.tasks.lock().unwrap();
        let (identity, _) = &tasks[&key];
        assert_eq!(identity.max_connections, 8);
        assert_eq!(identity.deadline_secs, changed_deadlines);
        drop(tasks);
        sup.stop_worktree(&key.0);
    }

    fn start_plain(
        sup: &ReverseTunnelSupervisor,
        handle: &Handle,
        ticket: &ArmTicket,
        api: &str,
        sandbox_id: &str,
        bridge: &[u8],
    ) {
        sup.start(
            handle,
            ticket,
            Provider::Sprites(thegn_svc::provider::SpritesProvider::new(
                api, "token", sandbox_id,
            )),
            sandbox_id.into(),
            crate::bridge_sup::resident_bridge_for(bridge),
            8484,
            "127.0.0.1:9000".into(),
            TunnelRunLimits {
                max_connections: 256,
                global_permits: Arc::new(Semaphore::new(16)),
                deadline_secs: thegn_core::config::ForwardConfig::default().tunnel_deadlines(),
            },
        );
    }

    fn abort_handle(sup: &ReverseTunnelSupervisor, worktree: &str) -> tokio::task::AbortHandle {
        lock(&sup.tasks)[&(worktree.to_string(), 8484)]
            .1
            .abort_handle()
    }

    #[tokio::test]
    async fn start_with_a_new_sandbox_or_bridge_replaces_the_task() {
        let sup = ReverseTunnelSupervisor::new();
        let ticket = sup.activate("/wt/a");
        let handle = Handle::current();
        let api = "https://invalid.example";

        start_plain(&sup, &handle, &ticket, api, "sandbox-1", b"one");
        let first = abort_handle(&sup, "/wt/a");
        start_plain(&sup, &handle, &ticket, api, "sandbox-2", b"one");
        let second = abort_handle(&sup, "/wt/a");
        start_plain(&sup, &handle, &ticket, api, "sandbox-2", b"two");
        let third = abort_handle(&sup, "/wt/a");

        // A new sandbox id replaces the first task, a new digest the second.
        wait_finished(&first).await;
        wait_finished(&second).await;
        assert!(!third.is_finished());
        sup.stop_worktree("/wt/a");
    }

    #[tokio::test]
    async fn a_connect_that_outlives_its_worktree_starts_nothing() {
        let sup = ReverseTunnelSupervisor::new();
        let handle = Handle::current();
        let api = "https://invalid.example";

        let left = sup.activate("/wt/a");
        let current = sup.activate("/wt/b");
        start_plain(&sup, &handle, &left, api, "sandbox", b"one");
        assert!(!sup.has("/wt/a", 8484), "the worktree was left");

        sup.stop_worktree("/wt/b");
        start_plain(&sup, &handle, &current, api, "sandbox", b"one");
        assert!(!sup.has("/wt/b", 8484), "the worktree was closed");

        let returned = sup.activate("/wt/a");
        start_plain(&sup, &handle, &left, api, "sandbox", b"one");
        assert!(!sup.has("/wt/a", 8484), "the first visit's ticket is stale");
        start_plain(&sup, &handle, &returned, api, "sandbox", b"one");
        assert!(sup.has("/wt/a", 8484));
        sup.stop_worktree("/wt/a");
    }

    #[tokio::test]
    async fn a_held_worktree_arms_nothing_until_a_later_activation() {
        let sup = ReverseTunnelSupervisor::new();
        let handle = Handle::current();
        let api = "https://invalid.example";

        let before = sup.activate("/wt/a");
        let outer = sup.hold_stopped("/wt/a");
        let inner = sup.hold_stopped("/wt/a");
        let during = sup.activate("/wt/a");
        start_plain(&sup, &handle, &during, api, "sandbox", b"one");
        assert!(!sup.has("/wt/a", 8484), "held");
        drop(inner);
        let still_held = sup.activate("/wt/a");
        start_plain(&sup, &handle, &still_held, api, "sandbox", b"one");
        assert!(!sup.has("/wt/a", 8484), "the outer hold remains");

        drop(outer);
        for stale in [&before, &during, &still_held] {
            start_plain(&sup, &handle, stale, api, "sandbox", b"one");
            assert!(!sup.has("/wt/a", 8484), "it resolved the old sandbox");
        }
        let after = sup.activate("/wt/a");
        start_plain(&sup, &handle, &after, api, "sandbox", b"one");
        assert!(sup.has("/wt/a", 8484));
        sup.stop_worktree("/wt/a");
    }

    #[tokio::test]
    async fn a_missing_sandbox_ends_the_loop_and_a_later_start_respawns() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(socket.read_u8().await.unwrap());
                }
                socket
                    .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                    .await
                    .unwrap();
            }
        });

        let sup = ReverseTunnelSupervisor::new();
        let ticket = sup.activate("/wt/a");
        start_plain(&sup, &Handle::current(), &ticket, &api, "sandbox", b"one");
        let first = abort_handle(&sup, "/wt/a");
        wait_finished(&first).await;
        assert!(!sup.has("/wt/a", 8484), "an ended loop is not a tunnel");

        start_plain(&sup, &Handle::current(), &ticket, &api, "sandbox", b"one");
        assert_ne!(
            abort_handle(&sup, "/wt/a").id(),
            first.id(),
            "an ended loop does not block a later start"
        );
        sup.stop_worktree("/wt/a");
        server.abort();
    }

    #[test]
    fn pruning_returns_canceled_supervisors_for_joining() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let _g = rt.enter();
        let key = ("/wt/a".to_string(), 8484);
        let task = rt.spawn(std::future::pending::<()>());
        let mut tasks = HashMap::from([(key, (identity("target"), task))]);

        let canceled = prune_worktree(&mut tasks, "/wt/a", &[]);
        assert!(tasks.is_empty());
        assert_eq!(canceled.len(), 1);
        let error = rt
            .block_on(canceled.into_iter().next().unwrap())
            .unwrap_err();
        assert!(error.is_cancelled(), "pruned supervisor is canceled");
    }

    #[test]
    fn duplicate_ports_keep_the_first_target_and_reapplication_is_idempotent() {
        let requested = deduplicate_ports(vec![
            (8484, "127.0.0.1:9000".into()),
            (8484, "127.0.0.1:9001".into()),
            (5432, "127.0.0.1:5432".into()),
        ]);
        assert_eq!(
            requested,
            vec![
                (8484, "127.0.0.1:9000".into()),
                (5432, "127.0.0.1:5432".into()),
            ]
        );

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let _g = rt.enter();
        let key = ("/wt/a".to_string(), requested[0].0);
        let identity = identity(&requested[0].1);
        let task = rt.spawn(std::future::pending::<()>());
        let abort = task.abort_handle();
        let mut tasks = HashMap::from([(key.clone(), (identity.clone(), task))]);

        let reapplied = deduplicate_ports(vec![
            (8484, "127.0.0.1:9000".into()),
            (8484, "127.0.0.1:9001".into()),
        ]);
        assert_eq!(reapplied.len(), 1);
        assert!(!needs_spawn(&mut tasks, &key, &identity).0);
        assert!(!abort.is_finished(), "same requested tunnel remains active");
    }

    #[test]
    fn start_all_prunes_tunnels_dropped_from_the_requested_list() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let _g = rt.enter();
        let sup = ReverseTunnelSupervisor::new();
        let ticket = sup.activate("/wt/a");
        let dropped = rt.spawn(std::future::pending::<()>());
        {
            let mut t = sup.tasks.lock().unwrap();
            t.insert(("/wt/a".into(), 8484), (identity("a"), dropped));
            t.insert(("/wt/a".into(), 5432), (identity("a"), rt.spawn(async {})));
            t.insert(("/wt/b".into(), 8484), (identity("b"), rt.spawn(async {})));
        }
        let cfg = thegn_core::config::Config::default();
        let env = thegn_core::env::Environment {
            name: "default".into(),
            placement: thegn_core::placement::Placement::Local,
            sandbox: Default::default(),
            data: thegn_core::config::DataMode::InEnv,
            unresolved_selection: false,
        };
        let bridge = crate::bridge_sup::resident_bridge_for(b"bridge");
        // The host-cache port disappeared but the 5432 forward stays. Whatever
        // the later gates decide, the dropped port must be unbound.
        sup.start_all(StartAllArgs {
            handle: rt.handle(),
            cfg: &cfg,
            env: &env,
            sandbox_id: "sandbox-1",
            bridge: &bridge,
            ticket: &ticket,
            tunnels: vec![(5432, "127.0.0.1:5432".into())],
        });
        assert!(!sup.has("/wt/a", 8484), "dropped port is stopped");
        assert!(sup.has("/wt/a", 5432), "still-requested port survives");
        assert!(sup.has("/wt/b", 8484), "other worktree is untouched");
        // An empty list (no forwards, no host-cache port) unbinds everything.
        sup.start_all(StartAllArgs {
            handle: rt.handle(),
            cfg: &cfg,
            env: &env,
            sandbox_id: "sandbox-1",
            bridge: &bridge,
            ticket: &ticket,
            tunnels: Vec::new(),
        });
        assert!(!sup.has("/wt/a", 5432));
        assert!(sup.has("/wt/b", 8484));
    }
}
