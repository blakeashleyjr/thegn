//! Client side of the pane daemon: discovery / lazy spawn, and the
//! `ExecSource` adapter that lets a compositor pane be daemon-backed through
//! the exact machinery provider panes already use (`PaneIo::Stream` +
//! `relay_exec`'s reconnect ladder).

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use futures::future::BoxFuture;
use serde_json::Value;
use tokio::sync::mpsc as tokio_mpsc;

use thegn_core::config::DaemonConfig;
use thegn_core::control_wire::{EventFrame, MAX_WIRE_FRAME};
use thegn_core::db::Db;
use thegn_svc::control::client::{
    AttachControl, AttachStream, ByteBudget, ControlAddr, ControlClient, StreamEnd,
};
use thegn_svc::control::{LaunchOpenReq, OpenSpec, SessionInfo};
use thegn_svc::provider::{ExecControl, ExecFrame, ExecSession, ExecSpec};

use super::outage::{self, HeldSession, Lookup, PinnedDaemon};
use crate::pane_recovery::DaemonOutage;
use crate::pane_source::ExecSource;

const SCOPE_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Bound best-effort orphan cleanup after an attach fails. A pane must report
/// the attach error promptly even if the daemon accepts DELETE and then stalls.
const ORPHAN_CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);
/// One scope-probe budget shared by every startup candidate.
const CONNECT_DAEMON_TOTAL_DEADLINE: Duration = SCOPE_PROBE_TIMEOUT;
/// The spawn wait is bounded by the 3 s already promised by its timeout error.
pub(super) const SPAWN_WAIT_DEADLINE: Duration = Duration::from_secs(3);
/// Re-probe cadence while waiting for a spawned daemon. A socket-directory
/// event wakes the wait early; this tick covers a directory that could not be
/// watched (on a fresh boot it does not exist until the daemon creates it) and
/// any event the watcher misses.
const SPAWN_POLL_INTERVAL: Duration = Duration::from_millis(100);

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| thegn_core::time_policy::saturating_i64(d.as_millis()))
        .unwrap_or(0)
}

fn is_legacy_unix_addr(addr: &ControlAddr, legacy: &std::path::Path) -> bool {
    matches!(addr, ControlAddr::Unix(path) if path == legacy)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ScopeCheck {
    Match {
        scope: String,
        channel: Option<String>,
    },
    Mismatch {
        scope: String,
        channel: Option<String>,
    },
    Unknown,
    NotOurs,
    TimedOut,
}

/// Result of checking whether a stop candidate is a live Thegn daemon for one
/// of this process's state scopes.
pub(crate) enum StopProbe {
    NotRunning,
    Ours,
    Foreign(String),
    /// Something answers at the endpoint but did not pass the health check; the reason is the error text.
    Unverified(String),
}

/// Whether a failed control request proves nothing is listening: some cause in the chain is an io::Error of kind
/// NotFound (no socket / directory) or ConnectionRefused (a stale socket). Timeouts, HTTP and protocol errors,
/// permission failures and everything else came from something present.
pub(crate) fn proves_no_listener(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_error| {
                matches!(
                    io_error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                )
            })
    })
}

fn classify_scope_reply(reply: Result<Value>, expected: &[String]) -> ScopeCheck {
    let value = match reply {
        Ok(value) => value,
        Err(error) => {
            if error
                .downcast_ref::<thegn_svc::control::client::ControlBoundError>()
                .is_some_and(|bound| {
                    matches!(
                        *bound,
                        thegn_svc::control::client::ControlBoundError::ConnectTimeout
                            | thegn_svc::control::client::ControlBoundError::RequestTimeout
                    )
                })
            {
                return ScopeCheck::TimedOut;
            }
            if error
                .downcast_ref::<thegn_svc::control::client::ControlRequestError>()
                .is_some_and(|request| request.status() == 404)
            {
                return ScopeCheck::Unknown;
            }
            if error
                .downcast_ref::<thegn_svc::control::client::ControlProtocolError>()
                .is_some_and(|protocol| {
                    matches!(
                        protocol,
                        thegn_svc::control::client::ControlProtocolError::EmptySuccessBody
                            | thegn_svc::control::client::ControlProtocolError::MissingJsonContentType
                    )
                })
            {
                // A pre-route Unix daemon includes tonic's gRPC fallback,
                // which answers unknown paths with HTTP 200 and an empty,
                // non-JSON body rather than an HTTP 404.
                return ScopeCheck::Unknown;
            }
            return ScopeCheck::NotOurs;
        }
    };
    let Some(scope) = value.get("scope").and_then(Value::as_str) else {
        return ScopeCheck::NotOurs;
    };
    let channel = match value.get("channel") {
        None => None,
        Some(Value::String(channel)) => {
            let Some(channel) = thegn_core::channel::Channel::parse(channel) else {
                return ScopeCheck::NotOurs;
            };
            Some(channel.as_str().to_owned())
        }
        Some(_) => return ScopeCheck::NotOurs,
    };
    if expected.iter().any(|candidate| candidate == scope) {
        ScopeCheck::Match {
            scope: scope.to_owned(),
            channel,
        }
    } else {
        ScopeCheck::Mismatch {
            scope: scope.to_owned(),
            channel,
        }
    }
}

pub(super) async fn check_daemon_scope(client: &ControlClient, expected: &[String]) -> ScopeCheck {
    let result = match tokio::time::timeout(
        SCOPE_PROBE_TIMEOUT,
        client.call_raw("GET", super::SCOPE_PATH, None),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => return ScopeCheck::TimedOut,
    };
    let check = classify_scope_reply(result, expected);
    if check == ScopeCheck::Unknown {
        tracing::debug!(target: "thegn::daemon", "daemon has no scope endpoint; accepting legacy daemon");
    }
    check
}

/// Parse the optional validated channel from a `/daemon/scope` reply. A missing
/// or malformed field returns `None`; the scope classifier rejects malformed
/// replies before a CLI connection can treat them as legacy.
fn channel_from_scope_reply(value: &Value) -> Option<String> {
    value
        .get("channel")
        .and_then(Value::as_str)
        .and_then(thegn_core::channel::Channel::parse)
        .map(|channel| channel.as_str().to_owned())
}

fn verify_daemon_channel(actual: Option<&str>, expected: &str) -> Result<()> {
    if let Some(actual) = actual.filter(|actual| *actual != expected) {
        return Err(crate::public_refusal(format!(
            "this thegn CLI uses the {expected} channel but reached a {actual} channel daemon; use the matching thegn instance (`thegn --instance <name>`) or socket, or set channel = \"{expected}\" in this instance's config.toml and restart the daemon"
        )));
    }
    Ok(())
}

fn scope_instance(scope: &str, channel: Option<&str>) -> Value {
    serde_json::json!({ "state_scope": scope, "channel": channel })
}

/// Ask a running daemon which release channel it runs on. This diagnostic
/// probe deliberately keeps failures indistinguishable from legacy responses.
pub(crate) async fn daemon_channel(client: &ControlClient) -> Option<String> {
    let reply = tokio::time::timeout(
        SCOPE_PROBE_TIMEOUT,
        client.call_raw("GET", super::SCOPE_PATH, None),
    )
    .await
    .ok()?
    .ok()?;
    channel_from_scope_reply(&reply)
}

/// The Lead listener address from a `/daemon/scope` reply; `None` when the
/// daemon serves none (or is an older daemon that does not say).
fn lead_listener_from_scope_reply(value: &Value) -> Option<std::net::SocketAddr> {
    value
        .get("lead_listener")
        .and_then(Value::as_str)
        .and_then(|addr| addr.parse().ok())
}

/// Ask a verified running daemon where its Lead listener is bound. This is the
/// daemon's own answer, not the address file (which a dead daemon leaves
/// behind and another service may since have taken over).
pub(crate) async fn daemon_lead_listener(client: &ControlClient) -> Option<std::net::SocketAddr> {
    let reply = tokio::time::timeout(
        SCOPE_PROBE_TIMEOUT,
        client.call_raw("GET", super::SCOPE_PATH, None),
    )
    .await
    .ok()?
    .ok()?;
    lead_listener_from_scope_reply(&reply)
}

fn client_socket_label(client: &ControlClient) -> String {
    addr_label(client.addr())
}

pub(super) fn addr_key(addr: &ControlAddr) -> String {
    match addr {
        ControlAddr::Unix(path) => format!("unix:{}", path.display()),
        ControlAddr::Tcp { addr, .. } => format!("tcp:{addr}"),
        ControlAddr::HttpOrigin { origin, .. } => format!("origin:{origin}"),
        #[cfg(feature = "iroh")]
        ControlAddr::Iroh { endpoint, .. } => format!("iroh:{}", endpoint.id),
    }
}

/// `addr` as shown to a person: never its token.
pub(crate) fn addr_label(addr: &ControlAddr) -> String {
    match addr {
        ControlAddr::Unix(path) => path.display().to_string(),
        ControlAddr::Tcp { addr, .. } => addr.clone(),
        ControlAddr::HttpOrigin { origin, .. } => origin.clone(),
        #[cfg(feature = "iroh")]
        ControlAddr::Iroh { endpoint, .. } => format!("iroh:{}", endpoint.id),
    }
}

struct CandidateScan {
    found: Option<ControlClient>,
    foreign: Vec<(String, String)>,
    unassessed: Vec<String>,
    unverified: Vec<(String, String)>,
    discovery: DiscoveryStatus,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiscoveryStatus {
    Complete,
    Incomplete,
}

async fn scan_candidates(
    candidates: Vec<ControlAddr>,
    deadline: Duration,
    probe: impl Fn(ControlAddr) -> BoxFuture<'static, StopProbe>,
) -> CandidateScan {
    let mut seen = HashSet::new();
    let mut unique = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        if seen.insert(addr_key(&candidate)) {
            unique.push(candidate);
        }
    }

    let deadline_at = tokio::time::Instant::now() + deadline;
    let mut scan = CandidateScan {
        found: None,
        foreign: Vec::new(),
        unassessed: Vec::new(),
        unverified: Vec::new(),
        discovery: DiscoveryStatus::Complete,
    };
    let mut candidates = unique.into_iter();
    while let Some(candidate) = candidates.next() {
        let label = addr_label(&candidate);
        match tokio::time::timeout_at(deadline_at, probe(candidate.clone())).await {
            Ok(StopProbe::Ours) => {
                scan.found = Some(ControlClient::new(candidate));
                return scan;
            }
            Ok(StopProbe::Foreign(scope)) => scan.foreign.push((label, scope)),
            Ok(StopProbe::NotRunning) => {}
            Ok(StopProbe::Unverified(reason)) => scan.unverified.push((label, reason)),
            Err(_) => {
                scan.unassessed.push(label);
                scan.unassessed
                    .extend(candidates.map(|addr| addr_label(&addr)));
                return scan;
            }
        }
    }
    scan
}

async fn scan_startup_candidates(
    local: Option<ControlAddr>,
    candidates: Vec<ControlAddr>,
    deadline: Duration,
    probe: impl Fn(ControlAddr) -> BoxFuture<'static, StopProbe>,
) -> CandidateScan {
    let mut scan = CandidateScan {
        found: None,
        foreign: Vec::new(),
        unassessed: Vec::new(),
        unverified: Vec::new(),
        discovery: DiscoveryStatus::Complete,
    };
    let mut candidates = candidates;
    if let Some(local) = local {
        // Preserve the local client's request timeout; only registry rows
        // share the startup reconciliation deadline below.
        let key = addr_key(&local);
        candidates.retain(|candidate| addr_key(candidate) != key);
        let label = addr_label(&local);
        match probe(local.clone()).await {
            StopProbe::Ours => {
                scan.found = Some(ControlClient::new(local));
                return scan;
            }
            StopProbe::Foreign(scope) => scan.foreign.push((label, scope)),
            StopProbe::NotRunning => {}
            StopProbe::Unverified(reason) => scan.unverified.push((label, reason)),
        }
    }

    let mut registry_scan = scan_candidates(candidates, deadline, probe).await;
    scan.foreign.append(&mut registry_scan.foreign);
    scan.unverified.append(&mut registry_scan.unverified);
    scan.found = registry_scan.found;
    scan.unassessed = registry_scan.unassessed;
    if registry_scan.discovery == DiscoveryStatus::Incomplete {
        scan.discovery = DiscoveryStatus::Incomplete;
    }
    scan
}

async fn startup_scan(dcfg: &DaemonConfig) -> CandidateScan {
    super::reconcile_legacy_socket(dcfg);
    let scopes = super::scope_aliases();
    let discovery = tokio::time::timeout(
        SCOPE_PROBE_TIMEOUT,
        tokio::task::spawn_blocking({
            let scopes = scopes.clone();
            move || {
                let db = Db::open().ok()?;
                Some(
                    scopes
                        .iter()
                        .filter_map(|scope| {
                            thegn_svc::control::client::discover(&db, scope, now_ms())
                        })
                        .collect::<Vec<_>>(),
                )
            }
        }),
    )
    .await;
    let (discovered, discovery_incomplete) = match discovery {
        Ok(Ok(Some(discovered))) => (discovered, false),
        Ok(Ok(None)) | Ok(Err(_)) | Err(_) => (Vec::new(), true),
    };
    let legacy = thegn_core::config_daemon::legacy_socket_path(
        &thegn_core::util::xdg_state_home().join("thegn"),
    );
    let candidates = discovered
        .into_iter()
        .filter(|addr| !is_legacy_unix_addr(addr, &legacy))
        .collect::<Vec<_>>();
    let sock = super::socket_path(dcfg);
    let local = (!dcfg.socket.is_empty() || sock != legacy).then_some(ControlAddr::Unix(sock));
    let mut scan = scan_startup_candidates(
        local,
        candidates,
        CONNECT_DAEMON_TOTAL_DEADLINE,
        move |addr| {
            let scopes = scopes.clone();
            Box::pin(async move { probe_stop_target(&ControlClient::new(addr), &scopes).await })
        },
    )
    .await;
    if discovery_incomplete {
        scan.discovery = DiscoveryStatus::Incomplete;
    }
    scan
}

fn startup_refusal(scan: &CandidateScan, sock_label: &str) -> Option<anyhow::Error> {
    if scan.discovery == DiscoveryStatus::Incomplete {
        return Some(anyhow!(
            "pane daemon discovery did not complete within {}s; not starting another daemon (retry, or run `thegn daemon stop`)",
            SCOPE_PROBE_TIMEOUT.as_secs()
        ));
    }
    if !scan.unassessed.is_empty() {
        return Some(anyhow!(
            "could not check pane daemon endpoint(s) {} within {}s; not starting another daemon (retry, or run `thegn daemon stop`)",
            scan.unassessed.join(", "),
            CONNECT_DAEMON_TOTAL_DEADLINE.as_secs()
        ));
    }
    if let Some((label, reason)) = scan.unverified.first() {
        return Some(anyhow!(
            "pane daemon endpoint {label} is present but did not answer its health check ({reason}); not starting another daemon (stop the process holding it, then retry)"
        ));
    }
    scan.foreign
        .iter()
        .find(|(label, _)| label == sock_label)
        .map(|(_, scope)| scope_mismatch_error(sock_label, scope))
}

pub(crate) fn socket_label(client: &ControlClient) -> String {
    client_socket_label(client)
}

pub(crate) async fn probe_stop_target(client: &ControlClient, scopes: &[String]) -> StopProbe {
    if let Err(error) = client.health().await {
        return if proves_no_listener(&error) {
            StopProbe::NotRunning
        } else {
            StopProbe::Unverified(format!("{error:#}"))
        };
    }
    match check_daemon_scope(client, scopes).await {
        ScopeCheck::Match { .. } | ScopeCheck::Unknown => StopProbe::Ours,
        ScopeCheck::Mismatch { scope, .. } => StopProbe::Foreign(scope),
        ScopeCheck::NotOurs => StopProbe::NotRunning,
        ScopeCheck::TimedOut => StopProbe::Unverified("scope probe timed out".into()),
    }
}

fn scope_mismatch_error(socket: &str, actual: &str) -> anyhow::Error {
    anyhow!(
        "pane daemon socket {socket} belongs to a different state directory (reported scope {actual})"
    )
    .context("thegn-refusal:foreign-daemon-scope")
}

enum SpawnWait {
    Up,
    Foreign(String),
    TimedOut,
}

async fn wait_for_spawned_daemon(
    deadline: Duration,
    probe: impl Fn() -> BoxFuture<'static, StopProbe>,
    ready: &mut tokio_mpsc::Receiver<()>,
) -> SpawnWait {
    let deadline_at = tokio::time::Instant::now() + deadline;
    loop {
        let now = tokio::time::Instant::now();
        let Some(remaining) = deadline_at.checked_duration_since(now) else {
            return SpawnWait::TimedOut;
        };
        if remaining.is_zero() {
            return SpawnWait::TimedOut;
        }
        match tokio::time::timeout_at(deadline_at, probe()).await {
            Ok(StopProbe::Ours) => return SpawnWait::Up,
            Ok(StopProbe::Foreign(actual)) => return SpawnWait::Foreign(actual),
            Ok(StopProbe::NotRunning) | Ok(StopProbe::Unverified(_)) => {
                let tick = (tokio::time::Instant::now() + SPAWN_POLL_INTERVAL).min(deadline_at);
                // A closed channel means no watcher: sleep out the tick instead
                // of spinning on an always-ready `recv`.
                if let Ok(None) = tokio::time::timeout_at(tick, ready.recv()).await {
                    tokio::time::sleep_until(tick).await;
                }
            }
            Err(_) => return SpawnWait::TimedOut,
        }
    }
}

fn watch_socket_parent(
    socket: &Path,
) -> Result<(notify::RecommendedWatcher, tokio_mpsc::Receiver<()>)> {
    use notify::Watcher;
    let parent = socket
        .parent()
        .ok_or_else(|| anyhow!("daemon socket has no parent directory"))?;
    let (ready_tx, ready_rx) = tokio_mpsc::channel(1);
    let mut watcher = notify::RecommendedWatcher::new(
        move |result: notify::Result<notify::Event>| {
            if result.is_ok() {
                let _ = ready_tx.try_send(());
            }
        },
        notify::Config::default(),
    )?;
    watcher.watch(parent, notify::RecursiveMode::NonRecursive)?;
    Ok((watcher, ready_rx))
}

fn own_spawned_daemon(child: std::process::Child) {
    if let Err(error) = thegn_core::thread_name::try_spawn_named("thegn-dmn-wait", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
        reap_spawned_daemon(child);
    }) {
        // The failed thread spawn drops its closure (and the Child handle), but
        // does not kill the daemon; there is no safe synchronous fallback here.
        tracing::warn!(
            target: "thegn::daemon",
            %error,
            "could not start the daemon child waiter; the daemon will not be reaped"
        );
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "blocking wait on a dedicated waiter thread, never the UI loop"
)]
fn reap_spawned_daemon(mut child: std::process::Child) {
    let pid = child.id();
    match child.wait() {
        Ok(status) if status.success() => tracing::debug!(
            target: "thegn::daemon",
            %status,
            "spawned pane daemon exited"
        ),
        Ok(status) => {
            tracing::warn!(
                target: "thegn::daemon",
                pid,
                %status,
                "spawned pane daemon exited abnormally"
            );
            super::lifecycle_record::append(&super::lifecycle_record::Record::wait_status(
                pid,
                status.to_string(),
                now_ms(),
            ));
        }
        Err(error) => tracing::debug!(
            target: "thegn::daemon",
            %error,
            "could not wait for the spawned pane daemon"
        ),
    }
}

/// The one piece of advice every "no daemon" message gives.
pub(crate) const START_HINT: &str = "start one with `thegn daemon start`";

pub(crate) fn no_daemon_error() -> anyhow::Error {
    crate::public_refusal(format!(
        "no thegn pane daemon is running — {START_HINT}, \
         or enable `[daemon]` in config so the compositor keeps one warm"
    ))
}

/// Whether `error` is `no_daemon_error`: a health check found nothing usable.
/// It does not prove absence (a stalled listener reads the same), so only the
/// scan in `ensure_daemon` may decide to spawn.
pub(crate) fn is_no_daemon_error(error: &anyhow::Error) -> bool {
    error.to_string() == no_daemon_error().to_string()
}

/// Verify that a CLI client reached a daemon for one of this process's state
/// scopes. Unknown scope endpoints are accepted for pre-upgrade daemons.
pub(crate) async fn verify_local_daemon_with_identity(
    client: ControlClient,
    scopes: &[String],
) -> Result<(ControlClient, Option<Value>)> {
    if client.health().await.is_err() {
        return Err(no_daemon_error());
    }
    match check_daemon_scope(&client, scopes).await {
        ScopeCheck::Match { scope, channel } => {
            let expected = crate::channel_state::current().as_str();
            verify_daemon_channel(channel.as_deref(), expected)?;
            let identity = Some(scope_instance(&scope, channel.as_deref()));
            Ok((client, identity))
        }
        ScopeCheck::Unknown => Ok((client, None)),
        ScopeCheck::Mismatch { scope, channel } => {
            if let Some(actual) = channel.as_deref() {
                let expected = crate::channel_state::current().as_str();
                verify_daemon_channel(Some(actual), expected)?;
            }
            Err(scope_mismatch_error(&client_socket_label(&client), &scope))
        }
        ScopeCheck::NotOurs => Err(no_daemon_error()),
        ScopeCheck::TimedOut => Err(anyhow!(
            "pane daemon scope probe timed out; endpoint remains unverified"
        )),
    }
}

/// Verify that an already reached daemon belongs to one of the expected
/// state scopes. Unknown scope endpoints remain valid for pre-upgrade daemons.
pub(crate) async fn verify_daemon_scope(client: &ControlClient, scopes: &[String]) -> Result<()> {
    match check_daemon_scope(client, scopes).await {
        ScopeCheck::Match { .. } | ScopeCheck::Unknown => Ok(()),
        ScopeCheck::Mismatch { scope, .. } => {
            Err(scope_mismatch_error(&client_socket_label(client), &scope))
        }
        ScopeCheck::NotOurs => Err(no_daemon_error()),
        ScopeCheck::TimedOut => Err(anyhow!(
            "pane daemon scope probe timed out; endpoint remains unverified"
        )),
    }
}

pub(crate) async fn verify_local_daemon(
    client: ControlClient,
    scopes: &[String],
) -> Result<ControlClient> {
    verify_local_daemon_with_identity(client, scopes)
        .await
        .map(|(client, _)| client)
}

/// Verify a daemon roster belongs to this state scope. Unlike ordinary CLI
/// routing, unknown/legacy scope replies are not strong enough to prove that
/// an absent session is gone.
pub(crate) async fn verify_local_daemon_for_roster(
    client: ControlClient,
    scopes: &[String],
) -> Result<ControlClient> {
    if client.health().await.is_err() {
        return Err(no_daemon_error());
    }
    match check_daemon_scope(&client, scopes).await {
        ScopeCheck::Match { .. } => Ok(client),
        ScopeCheck::Mismatch { scope, .. } => {
            Err(scope_mismatch_error(&client_socket_label(&client), &scope))
        }
        ScopeCheck::Unknown | ScopeCheck::NotOurs | ScopeCheck::TimedOut => Err(no_daemon_error()),
    }
}

/// Find a live daemon for this state dir WITHOUT spawning one: probe the
/// configured socket, then registry discovery. `None` = no daemon is
/// running (so there is nothing to kill/list — callers must not spawn one as
/// a side effect).
pub(crate) async fn connect_daemon(dcfg: &DaemonConfig) -> Option<ControlClient> {
    let scan = startup_scan(dcfg).await;
    report_startup_scan(&scan);
    if let Some(client) = scan.found {
        start_error_state_bridge(&client);
        return Some(client);
    }
    None
}

/// Find a verified daemon for operator revocation. A database fallback is
/// safe only when every configured and discovered endpoint was conclusively
/// absent; any live foreign endpoint or incomplete probe is an error.
pub(crate) async fn connect_daemon_for_pairing_revoke(
    dcfg: &DaemonConfig,
) -> Result<Option<ControlClient>> {
    let scan = startup_scan(dcfg).await;
    report_startup_scan(&scan);
    if let Some(client) = scan.found {
        start_error_state_bridge(&client);
        return Ok(Some(client));
    }
    ensure_confirmed_daemon_absence(&scan)?;
    Ok(None)
}

fn ensure_confirmed_daemon_absence(scan: &CandidateScan) -> Result<()> {
    if scan.discovery == DiscoveryStatus::Incomplete
        || !scan.unassessed.is_empty()
        || !scan.unverified.is_empty()
        || !scan.foreign.is_empty()
    {
        anyhow::bail!(
            "pane daemon presence could not be ruled out; refusing offline pairing revocation"
        );
    }
    Ok(())
}

fn report_startup_scan(scan: &CandidateScan) {
    for (socket, actual) in &scan.foreign {
        tracing::warn!(
            target: "thegn::daemon",
            %socket,
            %actual,
            "refusing daemon from a different state directory"
        );
    }
    if !scan.unassessed.is_empty() {
        tracing::warn!(
            target: "thegn::daemon",
            candidates = ?scan.unassessed,
            "pane daemon candidates not checked within the startup deadline"
        );
    }
    for (label, reason) in &scan.unverified {
        tracing::warn!(
            target: "thegn::daemon",
            endpoint = %label,
            %reason,
            "pane daemon endpoint is present but failed its health check"
        );
    }
}

/// Find a live daemon for this state dir, or spawn one detached and wait for
/// its socket. The registry row is a hint; a successful `/health` round-trip
/// is the truth.
///
/// Every caller (the panes, the control handle) shares one decision about it;
/// see `daemon::outage`.
pub(crate) async fn ensure_daemon(dcfg: &DaemonConfig) -> Result<ControlClient> {
    outage::shared().ensure(dcfg).await
}

/// How the shared supervisor finds, starts and names real daemons.
pub(super) fn daemon_hooks() -> outage::Hooks {
    outage::Hooks {
        lookup: Box::new(|dcfg| Box::pin(async move { find_daemon(&dcfg).await })),
        launch: Box::new(|dcfg| Box::pin(async move { launch_daemon(&dcfg).await })),
        identify: Box::new(|client| Box::pin(outage::registered_identity(client))),
    }
}

/// Probe every candidate endpoint. An error means that a daemon may exist, or
/// that none may be started here.
async fn find_daemon(dcfg: &DaemonConfig) -> Result<Lookup> {
    let legacy = thegn_core::config_daemon::legacy_socket_path(
        &thegn_core::util::xdg_state_home().join("thegn"),
    );
    let scan = startup_scan(dcfg).await;
    report_startup_scan(&scan);
    if let Some(client) = scan.found.as_ref() {
        if let ControlAddr::Unix(path) = client.addr() {
            super::control_publish::publish_for_socket(path);
        }
        start_error_state_bridge(client);
        return Ok(Lookup::Live(client.clone()));
    }
    if super::legacy_socket_state() == super::LegacySocketState::Live {
        let legacy = thegn_core::config_daemon::legacy_socket_path(
            &thegn_core::util::xdg_state_home().join("thegn"),
        );
        return Err(anyhow!(
            "legacy daemon is still live at {}; detach its panes, then run `thegn daemon stop` before starting a new daemon",
            legacy.display()
        ));
    }
    if dcfg.socket.is_empty() && super::socket_path(dcfg) == legacy {
        return Err(anyhow!(
            "no secure private runtime directory is available for the pane daemon; set XDG_RUNTIME_DIR to an owner-only directory"
        ));
    }
    let sock = super::socket_path(dcfg);
    if let Some(error) = startup_refusal(&scan, &sock.display().to_string()) {
        return Err(error);
    }
    Ok(Lookup::Absent)
}

/// Start a daemon after `find_daemon` found none, and wait until it answers.
async fn launch_daemon(dcfg: &DaemonConfig) -> Result<ControlClient> {
    let scopes = super::scope_aliases();
    let sock = super::socket_path(dcfg);
    // Spawn detached (own process group, null stdio — the compositor must
    //    not adopt the daemon on its tty) and wait for the socket. The daemon
    //    binds the socket as its lock, so a spawn race resolves itself: the
    //    loser exits 0 and both clients connect to the winner.
    // Not `current_exe()` directly: after a rebuild-in-place it names a deleted
    // file, and the spawn below then ENOENTs on every pane open. `self_exe`
    // re-execs this same build through `/proc/self/exe`, which also keeps the
    // daemon's schema/wire version matched to ours.
    let exe = thegn_core::util::self_exe()
        .context("resolving this executable's path for daemon spawn")?;
    let mut cmd = thegn_core::util::detached(&exe.to_string_lossy());
    cmd.arg("daemon").arg("--socket").arg(&sock);
    append_config_args(
        &mut cmd,
        crate::config_source::path().as_deref(),
        &crate::config_source::overrides(),
    );
    // The watch only shortens the wait. On a fresh boot the runtime directory
    // does not exist until the daemon creates it, so a failed watch falls back
    // to polling rather than refusing to start the daemon at all.
    let (_socket_watcher, mut ready) = match watch_socket_parent(&sock) {
        Ok((watcher, ready)) => (Some(watcher), ready),
        Err(error) => {
            tracing::debug!(
                target: "thegn::daemon",
                socket = %sock.display(),
                error = %format!("{error:#}"),
                "daemon socket directory not watchable yet; polling for the spawned daemon"
            );
            let (_no_watcher, ready) = tokio_mpsc::channel(1);
            (None, ready)
        }
    };
    let child = cmd.spawn().context("spawn pane daemon")?;
    tracing::info!(target: "thegn::daemon", pid = child.id(), "launched a pane daemon process");
    let probe_dcfg = dcfg.clone();
    let last_probe_socket = std::sync::Arc::new(std::sync::Mutex::new(sock.clone()));
    let probe_socket = std::sync::Arc::clone(&last_probe_socket);
    let probe = move || {
        let socket = super::socket_path(&probe_dcfg);
        *probe_socket
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = socket.clone();
        let client = ControlClient::new(ControlAddr::Unix(socket));
        let scopes = scopes.clone();
        Box::pin(async move { probe_stop_target(&client, &scopes).await })
            as BoxFuture<'static, StopProbe>
    };
    let probed_socket = || {
        last_probe_socket
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    };
    match wait_for_spawned_daemon(SPAWN_WAIT_DEADLINE, probe, &mut ready).await {
        SpawnWait::Up => {
            own_spawned_daemon(child);
            let sock = probed_socket();
            super::control_publish::publish_for_socket(&sock);
            let client = ControlClient::new(ControlAddr::Unix(sock));
            start_error_state_bridge(&client);
            Ok(client)
        }
        SpawnWait::Foreign(actual) => {
            terminate_spawned_daemon(child).await;
            let sock = probed_socket();
            Err(scope_mismatch_error(&sock.display().to_string(), &actual))
        }
        SpawnWait::TimedOut => {
            terminate_spawned_daemon(child).await;
            let sock = probed_socket();
            Err(anyhow!(
                "pane daemon did not come up on {} within {}s",
                sock.display(),
                SPAWN_WAIT_DEADLINE.as_secs()
            ))
        }
    }
}

fn append_config_args(
    cmd: &mut std::process::Command,
    config_path: Option<&std::path::Path>,
    overrides: &[String],
) {
    if let Some(path) = config_path {
        cmd.arg("--config").arg(path);
    }
    for value in overrides {
        cmd.arg("--set").arg(value);
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "the child is reaped on a dedicated spawn_blocking waiter"
)]
async fn terminate_spawned_daemon(mut child: std::process::Child) {
    match child.try_wait() {
        Ok(Some(_)) => return,
        Ok(None) => {}
        Err(error) => {
            tracing::debug!(target: "thegn::daemon", %error, "could not inspect pane daemon before startup cleanup")
        }
    }
    if let Err(error) = child.kill() {
        tracing::debug!(target: "thegn::daemon", %error, "could not stop pane daemon that missed startup deadline");
    }
    match tokio::task::spawn_blocking(move || child.wait()).await {
        Ok(Ok(status)) => {
            tracing::debug!(target: "thegn::daemon", %status, "reaped pane daemon after startup deadline")
        }
        Ok(Err(error)) => {
            tracing::warn!(target: "thegn::daemon", %error, "could not reap pane daemon after startup deadline")
        }
        Err(error) => {
            tracing::warn!(target: "thegn::daemon", %error, "pane daemon cleanup waiter failed")
        }
    }
}

/// Keep the compositor's attention cache synchronized with the daemon's
/// process-wide activity feed. The pane attach stream carries activity frames
/// only for the attached pane; this subscription also covers daemon sessions
/// that are currently detached from a pane.
fn start_error_state_bridge(client: &ControlClient) {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    fn started() -> &'static Mutex<HashMap<String, String>> {
        static STARTED: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
        STARTED.get_or_init(|| Mutex::new(HashMap::new()))
    }
    fn next_generation() -> u64 {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    let key = addr_key(client.addr());
    let owner = format!("{key}#{}", next_generation());
    if let Ok(mut bridges) = started().lock() {
        if bridges.contains_key(&key) {
            return;
        }
        bridges.insert(key.clone(), owner.clone());
    } else {
        return;
    }

    let client = client.clone();
    let owner_for_task = owner.clone();
    tokio::spawn(async move {
        // best-effort: the bridge is an ambient cache feed; a daemon disconnect
        // must not affect the compositor or its pane relay.
        let _ = async {
            let stream = client.subscribe_events().await?;
            let mut frames = stream.frames;
            // Keep the sender alive for the lifetime of the websocket pump.
            let _control = stream.control;

            // The event feed starts with Hello and then only carries deltas.
            // Fetch the authoritative roster after subscribing, while frames
            // remain buffered, so the snapshot is applied before any future
            // Activity or SessionExit delta.
            let sessions = client.sessions().await?;
            super::agent_error_cache::replace_owner(
                &owner_for_task,
                sessions
                    .into_iter()
                    .map(|session| (session.id, session.worktree, session.error_active)),
            );
            while let Some(frame) = frames.recv().await {
                match frame {
                    EventFrame::Activity { json } => {
                        if let Ok(event) =
                            serde_json::from_str::<thegn_svc::control::SessionActivityEvent>(&json)
                        {
                            super::agent_error_cache::set_for(
                                &owner_for_task,
                                &event.session,
                                event.worktree,
                                event.error_active,
                            );
                        }
                    }
                    EventFrame::SessionExit { session, .. } => {
                        super::agent_error_cache::clear_for(&owner_for_task, &session);
                    }
                    _ => {}
                }
            }
            Ok::<(), anyhow::Error>(())
        }
        .await;

        super::agent_error_cache::clear_owner(&owner_for_task);
        if let Ok(mut keys) = started().lock()
            && keys
                .get(&key)
                .is_some_and(|current| current == &owner_for_task)
        {
            keys.remove(&key);
        }
    });
}

/// Why a launch resolved on this machine does not open on a remote server.
pub(crate) const REMOTE_LAUNCH_REFUSED: &str =
    "a remote server opens only its own configured launches";

/// A daemon-backed exec source for one worktree's panes. `sandbox_id` on the
/// `ExecSource` contract maps to the daemon session id; persistence reuses
/// the existing `pane_sessions` capture verbatim with `provider = "daemon"`.
pub(crate) struct DaemonSource {
    pub client: ControlClient,
    /// Worktree hint recorded on opened sessions (listing/grouping).
    pub worktree: Option<String>,
    pub pane_request_id: Option<u64>,
    pub secret_env_file_path: Option<String>,
    pub secret_env_file: Option<thegn_core::sandbox::SecretEnvFile>,
    /// See `LazyDaemonSource::server_launch`.
    pub server_launch: Option<String>,
    /// Shared with the `LazyDaemonSource` that built this (see `HistoryOnce`).
    pub attached_once: HistoryOnce,
    /// Shared with the pane's lazy source so gap streaks survive relay reconnects.
    pub gap_tracker: GapTracker,
    /// The pane's attach client id (see [`pane_client_id`]).
    pub client_id: String,
}

/// A fresh attach client id for one pane: `compositor-<pid>-<n>`.
///
/// The daemon keys a session's subscribers by client id — an attach replaces
/// any subscriber with the same id and a detach drops all of them — so two
/// panes in one compositor attached to the same session (a pane re-materialised
/// while its predecessor is still closing, or a restored layout) must not share
/// one, or each evicts the other's stream. The id is stable for the pane's
/// lifetime, so that pane's own reconnects still replace its stale subscriber.
pub(crate) fn pane_client_id() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("compositor-{}-{n}", std::process::id())
}

/// Whether THIS PANE has already been fed a session's screen.
///
/// The first attach feeds a fresh client emulator, so its snapshot should carry
/// the scrollback history tail; every later attach on the same pane is
/// `relay_exec`'s reconnect ladder re-feeding an emulator that already holds
/// that history — replaying the tail would append up to 2000 duplicate lines to
/// scrollback on every transient drop.
///
/// The distinguishing thing is therefore the **pane**, not the session: this
/// used to be a process-global set keyed by session id, which meant the SECOND
/// pane in a process to attach a given session got no history — and that pane is
/// precisely the one that needs it, being a brand-new `PtyPane` with an empty
/// emulator (a re-materialize after a workspace eviction, or a terminal restored
/// from its persisted layout). Its screen came up blank, which reads exactly
/// like the shell having restarted. One cell per pane: `LazyDaemonSource` is
/// built per pane in `Panes::spawn_daemon_backed` and hands a clone to each
/// short-lived `DaemonSource` it makes.
pub(crate) type HistoryOnce = std::sync::Arc<std::sync::atomic::AtomicBool>;

const GAP_BACKOFF_BASE: Duration = Duration::from_millis(500);
const GAP_BACKOFF_CAP: Duration = Duration::from_secs(30);
const GAP_STABLE_RESET: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy)]
pub(crate) struct GapStreak {
    started: tokio::time::Instant,
    resumed_at: tokio::time::Instant,
    gaps: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GapDecision {
    Backoff(Duration),
    Unstable { gaps: u32, elapsed: Duration },
}

pub(crate) type GapStreakCell = std::sync::Arc<std::sync::Mutex<Option<GapStreak>>>;

#[derive(Clone)]
pub(crate) struct GapTracker {
    window: Duration,
    streak: GapStreakCell,
}

impl GapTracker {
    fn new(window: Duration, streak: GapStreakCell) -> Self {
        Self { window, streak }
    }
}

fn on_sequence_gap(
    streak: &mut Option<GapStreak>,
    window: Duration,
    now: tokio::time::Instant,
) -> GapDecision {
    let reset = streak.is_none_or(|current| {
        now.saturating_duration_since(current.resumed_at) >= GAP_STABLE_RESET
    });
    if reset {
        *streak = Some(GapStreak {
            started: now,
            resumed_at: now,
            gaps: 0,
        });
    }
    let current = streak.as_mut().expect("gap streak initialized");
    current.gaps = current.gaps.saturating_add(1);
    let elapsed = now.saturating_duration_since(current.started);
    if !window.is_zero() && elapsed >= window {
        return GapDecision::Unstable {
            gaps: current.gaps,
            elapsed,
        };
    }
    let multiplier = 1u32 << current.gaps.saturating_sub(1).min(20);
    let backoff = GAP_BACKOFF_BASE
        .saturating_mul(multiplier)
        .min(GAP_BACKOFF_CAP);
    current.resumed_at = now + backoff;
    GapDecision::Backoff(backoff)
}

/// Claim the history tail for this pane: true exactly once per cell.
fn claim_history(once: &HistoryOnce) -> bool {
    !once.swap(true, std::sync::atomic::Ordering::Relaxed)
}

/// A cancelled/failed first attach did not deliver history. Release its claim
/// so the next real attach still restores this pane's empty emulator.
struct HistoryClaim {
    once: HistoryOnce,
    include: bool,
    delivered: bool,
}

impl HistoryClaim {
    fn new(once: &HistoryOnce) -> Self {
        // Production constructs one source per pane and its one relay awaits
        // attach serially. This claim is not a multi-consumer history lock.
        Self {
            once: once.clone(),
            include: claim_history(once),
            delivered: false,
        }
    }
}

impl Drop for HistoryClaim {
    fn drop(&mut self) {
        if self.include && !self.delivered {
            self.once.store(false, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

impl DaemonSource {
    /// Build the open request for a launch composed on this machine. Its argv,
    /// cwd, env and secret path name this machine's sandbox backend, binaries
    /// and files, so only the local socket may receive it.
    fn open_request(&self, spec: &ExecSpec) -> Result<OpenSpec> {
        let addr = self.client.addr();
        if !matches!(addr, ControlAddr::Unix(_)) {
            return Err(anyhow!(
                "cannot open a new pane on the remote server {}: the launch was composed for this machine, not the server; attach to a session already running there instead ({REMOTE_LAUNCH_REFUSED})",
                addr_label(addr)
            ));
        }
        Ok(OpenSpec {
            argv: spec.argv.clone(),
            cwd: spec.cwd.clone(),
            env: spec.env.clone(),
            rows: spec.rows,
            cols: spec.cols,
            worktree: self.worktree.clone(),
            pane_request_id: self.pane_request_id,
            secret_env_file_path: self.secret_env_file_path.clone(),
            // `sandbox::enter_argv` already applied the pane CPU cap.
            already_capped: true,
            // Group child sessions under the `thegn` session that opened them.
            parent_session: std::env::var("THEGN_SESSION_ID")
                .ok()
                .filter(|id| !id.is_empty()),
            ..Default::default()
        })
    }

    async fn open_and_attach(&self, spec: &ExecSpec) -> Result<ExecSession> {
        if let Some(id) = self.server_launch.as_deref() {
            let info = self.open_server_launch(id, spec).await?;
            if let Some(owner) = self.secret_env_file.clone() {
                owner.disarm();
            }
            let session = match self
                .attach_session(&info.id, spec.cols, spec.rows, true)
                .await
            {
                Ok(session) => session,
                Err(error) => {
                    // The pane fails with no session id to resume, so nothing
                    // would ever reattach or reap the shell just opened.
                    self.kill_orphan(&info.id).await;
                    return Err(error);
                }
            };
            self.attached_once
                .store(true, std::sync::atomic::Ordering::Relaxed);
            return Ok(session);
        }

        let request = self.open_request(spec)?;
        self.send_open(&request).await
    }

    async fn send_open(&self, request: &OpenSpec) -> Result<ExecSession> {
        let info: SessionInfo = self.client.open(request).await?;
        if let Some(owner) = self.secret_env_file.clone() {
            owner.disarm();
        }
        // A just-opened session has no history yet; claim the cell so a later
        // reconnect on this pane counts as a re-attach.
        let session = match self
            .attach_session(&info.id, request.cols, request.rows, true)
            .await
        {
            Ok(session) => session,
            Err(error) => {
                // The pane fails with no session id to resume, so nothing
                // would ever reattach or reap the shell just opened.
                self.kill_orphan(&info.id).await;
                return Err(error);
            }
        };
        self.attached_once
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(session)
    }

    /// Ask the server to resolve and open catalog entry `id` in its own
    /// worktree. Only the size crosses from `spec`: the server composes the
    /// argv, environment, sandbox, credentials and CPU cap.
    async fn open_server_launch(&self, id: &str, spec: &ExecSpec) -> Result<SessionInfo> {
        let worktree = self
            .worktree
            .clone()
            .ok_or_else(|| anyhow!("a pane on the remote server needs a worktree"))?;
        let handle = crate::control_handle::ControlHandle::socket(
            self.client.clone(),
            std::sync::Arc::new(crate::control_handle::NoWake),
        );
        let sessions = handle
            .launch_open(LaunchOpenReq {
                id: id.to_string(),
                worktree,
                rows: spec.rows,
                cols: spec.cols,
                env: Vec::new(),
            })
            .await
            .map_err(|error| anyhow!("the remote server could not open `{id}`: {error}"))?
            .sessions;
        if let [only] = sessions.as_slice() {
            return Ok(only.clone());
        }
        for session in &sessions {
            self.kill_orphan(&session.id).await;
        }
        Err(anyhow!(
            "the remote server opened {} sessions for `{id}`; a pane shows exactly one",
            sessions.len()
        ))
    }

    /// Kill a session this pane opened but can never show, so nothing is left
    /// running that no pane would reattach or reap.
    async fn kill_orphan(&self, session: &str) {
        match tokio::time::timeout(ORPHAN_CLEANUP_TIMEOUT, self.client.kill(session)).await {
            Ok(Ok(())) => {}
            Ok(Err(kill_error)) => tracing::warn!(
                target: "thegn::daemon",
                %session,
                "the orphaned session could not be killed: {kill_error:#}"
            ),
            Err(_) => tracing::warn!(
                target: "thegn::daemon",
                %session,
                "orphan cleanup exceeded its deadline"
            ),
        }
    }

    async fn attach_session(
        &self,
        session: &str,
        cols: u16,
        rows: u16,
        include_history: bool,
    ) -> Result<ExecSession> {
        let stream = self
            .client
            .attach_opts(session, &self.client_id, rows, cols, false, include_history)
            .await?;
        Ok(adapt(session.to_string(), stream, self.gap_tracker.clone()))
    }
}

impl DaemonSource {
    /// The session's PTY child pid from the daemon's listing. One extra local
    /// HTTP round-trip per (re)connect — attach/open are rare, and the pid is
    /// what makes `/proc`-based cwd/cmd capture work for daemon panes.
    ///
    /// `None` unless the daemon is reached over its local socket: a pid from a
    /// network peer's roster names a process on that peer. Callers read it as a
    /// local pid, and a worktree delete signals its process group.
    async fn lookup_pid(&self, session: &str) -> Option<u32> {
        if !matches!(self.client.addr(), ControlAddr::Unix(_)) {
            return None;
        }
        let sessions = self.client.sessions().await.ok()?;
        sessions.iter().find(|s| s.id == session)?.pid
    }
}

impl ExecSource for DaemonSource {
    fn open<'a>(&'a self, spec: &'a ExecSpec) -> BoxFuture<'a, Result<ExecSession>> {
        Box::pin(self.open_and_attach(spec))
    }

    fn attach<'a>(
        &'a self,
        session: &'a str,
        cols: u16,
        rows: u16,
    ) -> BoxFuture<'a, Result<ExecSession>> {
        Box::pin(async move {
            // First attach on this pane (resurrect warm attach) restores the
            // scrollback context; its reconnects repaint without it.
            let mut history = HistoryClaim::new(&self.attached_once);
            let result = self
                .attach_session(session, cols, rows, history.include)
                .await?;
            history.delivered = true;
            Ok(result)
        })
    }

    fn session_absent<'a>(&'a self, session: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            Ok(!self
                .client
                .sessions()
                .await?
                .iter()
                .any(|s| s.id == session))
        })
    }

    fn kill_session<'a>(&'a self, session: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(self.client.kill(session))
    }

    fn session_pid<'a>(&'a self, session: &'a str) -> BoxFuture<'a, Option<u32>> {
        Box::pin(self.lookup_pid(session))
    }
}

/// Exit code reported when the daemon couldn't reap a real status
/// (`SessionExit { code: None }`: the child was killed, reaped out-of-band,
/// or lost). A deliberate non-zero sentinel — mapping unknown to 0 would let
/// a killed session masquerade as success to anything keying off the pane's
/// exit code. 254 avoids the shell's 126/127/128+N conventions.
const EXIT_STATUS_UNKNOWN: i32 = 254;

/// Maximum bytes retained in the pane adapter's output queue.
const ADAPTER_BYTE_BUDGET: usize = 4 * MAX_WIRE_FRAME;

/// Lower a daemon exit report onto the `ExecFrame::Exit` integer contract.
fn exec_exit_code(code: Option<i32>) -> i32 {
    code.unwrap_or(EXIT_STATUS_UNKNOWN)
}

/// Bridge an [`AttachStream`] (decoded control-wire frames) to the pane
/// machinery's [`ExecSession`] shape: output-bearing snapshots and deltas
/// become raw `Stdout` bytes (the snapshot is an ANSI repaint — the emulator applies it
/// like any output), while a sequence-zero snapshot is omitted because the
/// fresh pane is already blank. `SessionExit` becomes `Exit`, and
/// stdin/resize/close map onto the attach control channel.
fn adapt(session_id: String, stream: AttachStream, gaps: GapTracker) -> ExecSession {
    let AttachStream {
        mut frames,
        control,
        end: mut end_rx,
    } = stream;
    let (out_tx, out_rx) = tokio_mpsc::channel::<ExecFrame>(256);
    let mut budget = ByteBudget::new(ADAPTER_BYTE_BUDGET);
    let (in_tx, mut in_rx) = tokio_mpsc::channel::<ExecControl>(64);
    let (sid_tx, sid_rx) = tokio::sync::watch::channel(Some(session_id.clone()));

    tokio::spawn(async move {
        let _sid_tx = sid_tx; // keep the watch alive for the session's lifetime
        loop {
            tokio::select! {
                frame = frames.recv() => match frame {
                    Some(EventFrame::PaneSnapshot { session, seq, bytes, .. }) => {
                        if session != session_id {
                            return;
                        }
                        // A zero-sequence snapshot is only the daemon's ANSI
                        // clear/home repaint for a session that has emitted no
                        // PTY bytes. The fresh pane emulator is already blank;
                        // feeding the repaint would falsely arm output-based
                        // watchdog evidence. A prompt in the snapshot advances
                        // the daemon sequence and is forwarded below.
                        if seq == 0 {
                            continue;
                        }
                        if !forward_frame_while_servicing_control(
                            &out_tx,
                            ExecFrame::Stdout(bytes),
                            &mut budget,
                            &mut in_rx,
                            &control,
                        )
                        .await
                        {
                            return; // pane gone
                        }
                    }
                    Some(EventFrame::PaneDelta { session, bytes, .. }) => {
                        if session != session_id {
                            return;
                        }
                        if !forward_frame_while_servicing_control(
                            &out_tx,
                            ExecFrame::Stdout(bytes),
                            &mut budget,
                            &mut in_rx,
                            &control,
                        )
                        .await
                        {
                            return; // pane gone
                        }
                    }
                    Some(EventFrame::SessionExit { code, .. }) => {
                        if let Err(error) = out_tx.send(ExecFrame::Exit(exec_exit_code(code))).await {
                            tracing::debug!(target: "thegn::daemon", %error, "pane exit could not be delivered");
                        }
                        return;
                    }
                    Some(_) => {} // Hello / feed frames: not pane bytes
                    None => {
                        match tokio::time::timeout(Duration::from_secs(1), &mut end_rx).await {
                            Ok(Ok(StreamEnd::SequenceGap { expected, got })) => {
                                let now = tokio::time::Instant::now();
                                let decision = match gaps.streak.lock() {
                                    Ok(mut streak) => on_sequence_gap(&mut streak, gaps.window, now),
                                    Err(poisoned) => on_sequence_gap(
                                        &mut poisoned.into_inner(),
                                        gaps.window,
                                        now,
                                    ),
                                };
                                match decision {
                                    GapDecision::Backoff(backoff) => {
                                        tracing::debug!(target: "thegn::daemon", session = %session_id, expected, got, ?backoff, "pane attach sequence gap; backing off before reconnect");
                                        let sleep = tokio::time::sleep(backoff);
                                        tokio::pin!(sleep);
                                        loop {
                                            tokio::select! {
                                                biased;
                                                control_message = in_rx.recv() => match control_message {
                                                    Some(ExecControl::Close) | None => {
                                                        if let Err(error) = control.send(AttachControl::Close).await {
                                                            tracing::debug!(target: "thegn::daemon", %error, "attach close could not be forwarded during sequence-gap backoff");
                                                        }
                                                        return;
                                                    }
                                                    Some(ExecControl::Stdin(_)) | Some(ExecControl::Resize { .. }) => {}
                                                },
                                                () = &mut sleep => break,
                                            }
                                        }
                                    }
                                    GapDecision::Unstable { gaps, elapsed } => {
                                        tracing::warn!(target: "thegn::daemon", session = %session_id, expected, got, gaps, ?elapsed, "pane attach stream is unstable after repeated sequence gaps");
                                        let diagnostic = format!("\r\n[pane stream unstable: {gaps} sequence gaps in {}s; session {session_id} is still running in the daemon (thegn session list)]\r\n", elapsed.as_secs());
                                        if let Err(error) = out_tx.send(ExecFrame::Stdout(diagnostic.into_bytes())).await {
                                            tracing::debug!(target: "thegn::daemon", %error, "pane stream instability diagnostic could not be delivered");
                                        }
                                        if let Err(error) = out_tx.send(ExecFrame::Exit(EXIT_STATUS_UNKNOWN)).await {
                                            tracing::debug!(target: "thegn::daemon", %error, "pane stream instability exit could not be delivered");
                                        }
                                        return;
                                    }
                                }
                            }
                            Ok(Ok(end)) if end.reconnects() => {
                                tracing::debug!(target: "thegn::daemon", session = %session_id, ?end, "pane attach stream ended");
                            }
                            Ok(Ok(end @ StreamEnd::Protocol(_)))
                            | Ok(Ok(end @ StreamEnd::IdentityMismatch { .. })) => {
                                tracing::warn!(target: "thegn::daemon", session = %session_id, ?end, "pane attach stream ended permanently");
                                let reason = format!("{end:?}").replace('\r', " ").replace('\n', " ");
                                if let Err(error) = out_tx
                                    .send(ExecFrame::Stdout(format!("\r\n[pane stream failed: {reason}]\r\n").into_bytes()))
                                    .await
                                {
                                    tracing::debug!(target: "thegn::daemon", %error, "pane stream failure diagnostic could not be delivered");
                                }
                                if let Err(error) = out_tx.send(ExecFrame::Exit(EXIT_STATUS_UNKNOWN)).await {
                                    tracing::debug!(target: "thegn::daemon", %error, "pane stream failure exit could not be delivered");
                                }
                                return;
                            }
                            Ok(Ok(end)) => {
                                tracing::warn!(target: "thegn::daemon", session = %session_id, ?end, "pane attach stream ended permanently");
                            }
                            Ok(Err(error)) => {
                                tracing::debug!(target: "thegn::daemon", session = %session_id, %error, "pane attach stream ended without an outcome");
                            }
                            Err(_) => {
                                tracing::debug!(target: "thegn::daemon", session = %session_id, "pane attach terminal outcome timed out");
                            }
                        }
                        return; // transport dropped ⇒ relay reconnects
                    }
                },
                c = in_rx.recv() => match c {
                    Some(ExecControl::Stdin(bytes)) => {
                        if control.send(AttachControl::Input(bytes)).await.is_err() {
                            return;
                        }
                    }
                    Some(ExecControl::Resize { cols, rows }) => {
                        if control.send(AttachControl::Resize { rows, cols }).await.is_err() {
                            return;
                        }
                    }
                    Some(ExecControl::Close) | None => {
                        let _ = control.send(AttachControl::Close).await; // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                        return;
                    }
                },
            }
        }
    });

    ExecSession {
        frames: out_rx,
        control: in_tx,
        session_id: sid_rx,
    }
}

/// Forward a pane frame without preventing Close from reaching the attach
/// stream while the pane's bounded output queue is full.
async fn forward_frame_while_servicing_control(
    out_tx: &tokio_mpsc::Sender<ExecFrame>,
    frame: ExecFrame,
    budget: &mut ByteBudget,
    in_rx: &mut tokio_mpsc::Receiver<ExecControl>,
    control: &tokio_mpsc::Sender<AttachControl>,
) -> bool {
    let charge = match &frame {
        ExecFrame::Stdout(bytes) => bytes.len(),
        ExecFrame::Exit(_) => 0,
    };
    loop {
        tokio::select! {
            permit = budget.reserve(out_tx, charge) => match permit {
                Ok(permit) => {
                    permit.send(frame);
                    return true;
                }
                Err(_) => return false,
            },
            message = in_rx.recv() => match message {
                Some(ExecControl::Stdin(bytes)) => {
                    if control.send(AttachControl::Input(bytes)).await.is_err() {
                        return false;
                    }
                }
                Some(ExecControl::Resize { cols, rows }) => {
                    if control.send(AttachControl::Resize { rows, cols }).await.is_err() {
                        return false;
                    }
                }
                Some(ExecControl::Close) | None => {
                    match control.send(AttachControl::Close).await {
                        Ok(()) | Err(_) => return false,
                    }
                }
            }
        }
    }
}

/// Marker for failures while ensuring the local pane daemon is available.
#[derive(Debug)]
pub(crate) struct DaemonUnreachable;

impl std::fmt::Display for DaemonUnreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("pane daemon unreachable")
    }
}

/// A lazily-connecting daemon source: `ensure_daemon` runs inside `open`/
/// `attach` on the relay task, so pane spawn never blocks the event loop on
/// daemon startup. A local ensure failure on a fresh open is reported as
/// `PaneEvent::DaemonOpenFailed` so the loop can respawn it in-process; other
/// failures surface as the pane's error husk.
pub(crate) struct LazyDaemonSource {
    pub cfg: DaemonConfig,
    /// Selected scoped peer; when present, bypass local discovery and startup.
    pub control_addr: Option<ControlAddr>,
    /// Worktree hint recorded on opened sessions (listing/grouping).
    pub worktree: Option<String>,
    pub pane_request_id: Option<u64>,
    /// Owning worktree root used to hold cleanup admission through fresh
    /// session creation, including an attach or reconnect fallback.
    pub admission_root: Option<std::path::PathBuf>,
    pub secret_env_file_path: Option<String>,
    pub secret_env_file: Option<thegn_core::sandbox::SecretEnvFile>,
    /// The launch-catalog id a selected remote server resolves. When set, a
    /// fresh open is `launch.open` with this id and `worktree`, and the
    /// `ExecSpec` contributes only its size.
    pub server_launch: Option<String>,
    /// This pane's history-tail cell — see `HistoryOnce`. One source is built
    /// per pane, so `Default` (unclaimed) is right for every new pane.
    pub attached_once: HistoryOnce,
    /// Per-pane sequence-gap policy, shared with every short-lived source.
    pub gap_streak: GapStreakCell,
    /// The endpoint pinned by this pane's first open/attach. An
    /// absence check must not discover/start a different daemon with an empty
    /// roster and mistake that for proof that the original shell disappeared.
    /// The one exception is a local daemon that provably died: see
    /// [`crate::daemon::outage`].
    pub last_client: std::sync::Mutex<PinnedDaemon>,
    /// This pane's attach client id, from [`pane_client_id`]. One source is
    /// built per pane, so every pane gets its own subscriber slot.
    pub client_id: String,
}

impl LazyDaemonSource {
    fn pinned(&self) -> Result<std::sync::MutexGuard<'_, PinnedDaemon>> {
        self.last_client
            .try_lock()
            .map_err(|_| anyhow!("daemon client lookup is busy"))
    }

    /// Pin the daemon this pane's session lives on.
    fn pin(&self, client: &ControlClient) -> Result<()> {
        let mut pinned = self.pinned()?;
        let generation = pinned.supervisor.generation();
        pinned.client = Some(client.clone());
        pinned.generation = generation;
        Ok(())
    }

    /// Tell the supervisor which session this pane shows from now on.
    fn hold(&self, session: &ExecSession) {
        let Some(id) = session.session_id.borrow().clone() else {
            return;
        };
        if self.control_addr.is_none()
            && let Ok(pinned) = self.pinned()
            && let Some(client) = &pinned.client
        {
            pinned.supervisor.hold(
                &self.client_id,
                HeldSession {
                    endpoint: addr_key(client.addr()),
                    generation: pinned.generation,
                    session: id,
                    pid_cell: pinned.pid_cell.clone(),
                },
            );
        }
    }

    async fn source(&self) -> Result<DaemonSource> {
        {
            let pinned = self.pinned()?;
            if let Some(client) = pinned.client.clone() {
                return Ok(self.source_for(client));
            }
            // The shared restart already failed for this pane's outage; a
            // second attempt per pane would only repeat its timeout.
            if let Some(reason) = &pinned.restart_failure {
                return Err(anyhow!("{reason}").context(DaemonUnreachable));
            }
        }
        let client = match self.control_addr.as_ref() {
            Some(addr) => {
                let client = ControlClient::new(addr.clone());
                client
                    .health()
                    .await
                    .context("selected control peer is unreachable")?;
                client
            }
            None => ensure_daemon(&self.cfg)
                .await
                .map_err(|error| error.context(DaemonUnreachable))?,
        };
        self.pin(&client)?;
        Ok(self.source_for(client))
    }

    fn recorded_source(&self) -> Result<DaemonSource> {
        let client = self
            .pinned()?
            .client
            .clone()
            .ok_or_else(|| anyhow!("no recorded daemon session endpoint"))?;
        Ok(self.source_for(client))
    }

    fn source_for(&self, client: ControlClient) -> DaemonSource {
        DaemonSource {
            client,
            worktree: self.worktree.clone(),
            pane_request_id: self.pane_request_id,
            secret_env_file_path: self.secret_env_file_path.clone(),
            secret_env_file: self.secret_env_file.clone(),
            server_launch: self.server_launch.clone(),
            // Cloned, not fresh: this source factory runs per open/attach, so a
            // per-`DaemonSource` cell would read as "first attach" every time
            // and replay the tail on every reconnect.
            attached_once: std::sync::Arc::clone(&self.attached_once),
            gap_tracker: GapTracker::new(
                Duration::from_secs(self.cfg.stream_gap_window_secs),
                std::sync::Arc::clone(&self.gap_streak),
            ),
            client_id: self.client_id.clone(),
        }
    }

    /// Whether this pane's session is gone from the daemon it was pinned to.
    ///
    /// A local daemon that provably has no listener any more is replaced here,
    /// once across all of its panes, and the replacement's roster answers
    /// instead. A selected peer (`control_addr`) is never treated that way:
    /// this process neither owns nor can restart it.
    async fn pinned_session_absent(&self, session: &str) -> Result<bool> {
        let source = self.recorded_source()?;
        if self.control_addr.is_some() || !matches!(source.client.addr(), ControlAddr::Unix(_)) {
            return source.session_absent(session).await;
        }
        let endpoint = addr_key(source.client.addr());
        match source.client.sessions().await {
            Ok(roster) if roster.iter().any(|live| live.id == session) => Ok(false),
            Ok(roster) => {
                let (supervisor, generation) = {
                    let pinned = self.pinned()?;
                    (std::sync::Arc::clone(&pinned.supervisor), pinned.generation)
                };
                // The replacement daemon usually binds the same socket, so a
                // pane that looks late finds an answering roster without it.
                if let Some(outage) = supervisor.since(&endpoint, generation) {
                    supervisor
                        .settle(&outage, &endpoint, session, &roster)
                        .await;
                    let mut pinned = self.pinned()?;
                    pinned.generation = supervisor.generation();
                    pinned.outage = Some(outage.notice);
                }
                Ok(true)
            }
            Err(error) if proves_no_listener(&error) => {
                self.absent_after_outage(&endpoint, session).await
            }
            Err(error) => Err(error),
        }
    }

    async fn absent_after_outage(&self, endpoint: &str, session: &str) -> Result<bool> {
        let (supervisor, outage) = {
            let pinned = self.pinned()?;
            let outage = pinned.supervisor.declare(endpoint, pinned.generation);
            // The session's process died with the daemon. Withdraw its pid
            // before waiting for the replacement: a worktree delete would
            // signal whatever process group has reused it by then.
            if let Some(cell) = &pinned.pid_cell {
                cell.store(0, std::sync::atomic::Ordering::Relaxed);
            }
            (std::sync::Arc::clone(&pinned.supervisor), outage)
        };
        let replacement = supervisor.ensure(&self.cfg).await;
        let roster = match &replacement {
            // The dead socket proves the endpoint is gone, not that no daemon
            // holds the session (it may answer on another socket), so ask. A
            // replacement that cannot answer leaves the pin alone: the caller
            // retries within its budget and joins the same outage.
            Ok(client) => client
                .sessions()
                .await
                .context("replacement pane daemon did not answer")?,
            Err(_) => Vec::new(),
        };
        if let Ok(client) = &replacement
            && roster.iter().any(|live| live.id == session)
        {
            self.pin(client)?;
            return Ok(false);
        }
        supervisor.settle(&outage, endpoint, session, &roster).await;
        let mut pinned = self.pinned()?;
        match replacement {
            Ok(client) => {
                pinned.generation = supervisor.generation();
                pinned.client = Some(client);
            }
            Err(error) => {
                pinned.client = None;
                pinned.restart_failure = Some(format!("{error:#}"));
            }
        }
        pinned.outage = Some(outage.notice);
        Ok(true)
    }
}

impl ExecSource for LazyDaemonSource {
    fn open<'a>(&'a self, spec: &'a ExecSpec) -> BoxFuture<'a, Result<ExecSession>> {
        Box::pin(async move {
            let _admission =
                crate::worktree_admission::admit_pane_open(self.admission_root.as_deref())
                    .map_err(anyhow::Error::msg)?;
            let phase = self.pane_request_id.map_or_else(
                || crate::perf_timing::LaunchPhase::start("pane.daemon_discovery_and_session_open"),
                |value| {
                    crate::perf_timing::LaunchPhase::start_for(
                        crate::perf_timing::PaneRequestId::from_value(value),
                        "pane.daemon_discovery_and_session_open",
                    )
                },
            );
            let source = self.source().await?;
            // The argv, env and paths in `spec` were resolved on this machine;
            // none of them may reach another one.
            if self.control_addr.is_some() && self.server_launch.is_none() {
                return Err(anyhow!(REMOTE_LAUNCH_REFUSED));
            }
            let result = source.open_and_attach(spec).await;
            if let Ok(session) = &result {
                self.hold(session);
            }
            phase.finish();
            result
        })
    }

    fn attach<'a>(
        &'a self,
        session: &'a str,
        cols: u16,
        rows: u16,
    ) -> BoxFuture<'a, Result<ExecSession>> {
        Box::pin(async move {
            let source = self.source().await?;
            let attached = source.attach(session, cols, rows).await?;
            self.hold(&attached);
            Ok(attached)
        })
    }

    fn kill_session<'a>(&'a self, session: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.recorded_source()?.client.kill(session).await })
    }

    fn session_absent<'a>(&'a self, session: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(self.pinned_session_absent(session))
    }

    fn outlives_outage(&self) -> bool {
        self.control_addr.is_some()
    }

    fn session_pid<'a>(&'a self, session: &'a str) -> BoxFuture<'a, Option<u32>> {
        Box::pin(async move { self.recorded_source().ok()?.lookup_pid(session).await })
    }

    fn take_daemon_outage(&self) -> Option<std::sync::Arc<DaemonOutage>> {
        self.last_client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .outage
            .take()
    }

    fn share_pid_cell(&self, cell: &std::sync::Arc<std::sync::atomic::AtomicU32>) {
        self.last_client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pid_cell = Some(std::sync::Arc::clone(cell));
    }
}

impl Drop for LazyDaemonSource {
    fn drop(&mut self) {
        // A closed pane has no session left to lose.
        self.last_client
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .supervisor
            .release(&self.client_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use thegn_core::control_wire::MAX_WIRE_PAYLOAD;

    #[test]
    fn detached_daemon_receives_host_config_path_and_overrides() {
        let config = std::path::Path::new("/tmp/host-config.toml");
        let overrides = vec![
            "log.file=true".to_owned(),
            "log.dir=/tmp/host-logs".to_owned(),
        ];
        let mut command = std::process::Command::new("thegn");
        append_config_args(&mut command, Some(config), &overrides);
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args.iter().map(String::as_str).collect::<Vec<_>>(),
            vec![
                "--config",
                "/tmp/host-config.toml",
                "--set",
                "log.file=true",
                "--set",
                "log.dir=/tmp/host-logs",
            ]
        );
    }

    #[tokio::test]
    async fn scheduled_fresh_daemon_open_refuses_lock_on_an_absent_worktree() {
        let _state = crate::daemon::support::IsolatedState::new();
        let worktree = tempfile::tempdir().unwrap();
        let root = worktree.path().to_path_buf();
        let source = std::sync::Arc::new(LazyDaemonSource {
            cfg: DaemonConfig::default(),
            control_addr: None,
            worktree: None,
            admission_root: Some(root.clone()),
            pane_request_id: None,
            secret_env_file_path: None,
            secret_env_file: None,
            server_launch: None,
            attached_once: Default::default(),
            gap_streak: Default::default(),
            last_client: Default::default(),
            client_id: pane_client_id(),
        });
        let spec = ExecSpec {
            argv: vec!["/bin/sh".into()],
            tty: true,
            cols: 80,
            rows: 24,
            env: Vec::new(),
            cwd: None,
        };
        // Match the relay race: the attach has been scheduled, but its
        // fallback `open` has not run yet. Removal acquires its lock and
        // unlinks the directory before that async open is polled.
        let open_source = std::sync::Arc::clone(&source);
        let open = tokio::spawn(async move { open_source.open(&spec).await });
        let _destroy = crate::worktree_admission::DestroyLock::try_acquire(&[&root]).unwrap();
        std::fs::remove_dir_all(&root).unwrap();

        let error = match open.await.unwrap() {
            Ok(_) => panic!("destroy lock refuses the scheduled fresh open"),
            Err(error) => error,
        };

        assert_eq!(
            error.to_string(),
            crate::worktree_admission::REMOVING_MESSAGE
        );
        assert!(
            source.last_client.lock().unwrap().client.is_none(),
            "admission is checked before daemon discovery or session creation"
        );
    }

    fn gap_tracker(window: Duration) -> GapTracker {
        GapTracker::new(window, Default::default())
    }

    fn attach_stream_with_end() -> (
        tokio_mpsc::Sender<EventFrame>,
        tokio::sync::oneshot::Sender<StreamEnd>,
        AttachStream,
    ) {
        let (frame_tx, frames) = tokio_mpsc::channel(32);
        let (control, _controls) = tokio_mpsc::channel(32);
        let (end_tx, end) = tokio::sync::oneshot::channel();
        (
            frame_tx,
            end_tx,
            AttachStream {
                frames,
                control,
                end,
            },
        )
    }

    #[tokio::test(start_paused = true)]
    async fn spawn_wait_bounds_a_probe_that_never_answers() {
        let started = tokio::time::Instant::now();
        let (_ready_tx, mut ready) = tokio_mpsc::channel(1);
        let result = wait_for_spawned_daemon(
            SPAWN_WAIT_DEADLINE,
            || Box::pin(std::future::pending::<StopProbe>()),
            &mut ready,
        )
        .await;
        let elapsed = tokio::time::Instant::now().duration_since(started);

        assert!(matches!(result, SpawnWait::TimedOut));
        assert!(elapsed <= SPAWN_WAIT_DEADLINE);
    }

    #[tokio::test(start_paused = true)]
    async fn spawn_wait_retries_not_running_until_up() {
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let probe_calls = calls.clone();
        let (ready_tx, mut ready) = tokio_mpsc::channel(1);
        ready_tx.try_send(()).expect("ready notification queued");
        let result = wait_for_spawned_daemon(
            SPAWN_WAIT_DEADLINE,
            move || {
                let calls = probe_calls.clone();
                Box::pin(async move {
                    if calls.fetch_add(1, Ordering::SeqCst) < 1 {
                        StopProbe::NotRunning
                    } else {
                        StopProbe::Ours
                    }
                })
            },
            &mut ready,
        )
        .await;

        assert!(matches!(result, SpawnWait::Up));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn spawn_wait_sleeps_until_a_socket_readiness_notification() {
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let probe_calls = calls.clone();
        let (ready_tx, mut ready) = tokio_mpsc::channel(1);
        let signal = tokio::spawn(async move {
            tokio::task::yield_now().await;
            ready_tx.send(()).await.expect("waiter still active");
        });
        let started = tokio::time::Instant::now();
        let result = wait_for_spawned_daemon(
            SPAWN_WAIT_DEADLINE,
            move || {
                let calls = probe_calls.clone();
                Box::pin(async move {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        StopProbe::NotRunning
                    } else {
                        StopProbe::Ours
                    }
                })
            },
            &mut ready,
        )
        .await;
        signal.await.expect("readiness notifier completes");

        assert!(matches!(result, SpawnWait::Up));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(tokio::time::Instant::now(), started);
    }

    #[tokio::test(start_paused = true)]
    async fn spawn_wait_reports_a_foreign_scope() {
        let (_ready_tx, mut ready) = tokio_mpsc::channel(1);
        let result = wait_for_spawned_daemon(
            SPAWN_WAIT_DEADLINE,
            || Box::pin(async { StopProbe::Foreign("other".into()) }),
            &mut ready,
        )
        .await;

        assert!(matches!(result, SpawnWait::Foreign(actual) if actual == "other"));
    }

    #[tokio::test(start_paused = true)]
    async fn spawn_wait_times_out_when_the_daemon_never_comes_up() {
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let probe_calls = calls.clone();
        let (_ready_tx, mut ready) = tokio_mpsc::channel(1);
        let result = wait_for_spawned_daemon(
            SPAWN_WAIT_DEADLINE,
            move || {
                let calls = probe_calls.clone();
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    StopProbe::NotRunning
                })
            },
            &mut ready,
        )
        .await;

        assert!(matches!(result, SpawnWait::TimedOut));
        // No readiness events: the wait re-probes on the poll tick until the deadline.
        assert!(calls.load(Ordering::SeqCst) > 1);
    }

    /// Fresh boot: the socket directory does not exist yet, so no watcher can be
    /// installed and the readiness channel is closed. The wait must poll until the
    /// daemon answers, not time out on the closed channel.
    #[tokio::test(start_paused = true)]
    async fn spawn_wait_polls_when_the_socket_directory_is_unwatched() {
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let probe_calls = calls.clone();
        let (no_watcher, mut ready) = tokio_mpsc::channel::<()>(1);
        drop(no_watcher);
        let result = wait_for_spawned_daemon(
            SPAWN_WAIT_DEADLINE,
            move || {
                let calls = probe_calls.clone();
                Box::pin(async move {
                    if calls.fetch_add(1, Ordering::SeqCst) < 3 {
                        StopProbe::NotRunning
                    } else {
                        StopProbe::Ours
                    }
                })
            },
            &mut ready,
        )
        .await;

        assert!(matches!(result, SpawnWait::Up));
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn an_unwatchable_socket_directory_is_an_error_the_caller_can_survive() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("missing").join("daemon.sock");
        assert!(watch_socket_parent(&socket).is_err());
    }

    #[test]
    fn spawn_daemon_child_is_reaped_after_it_exits() {
        if !crate::platform::sound_process::test_support::UNIX
            || !std::path::Path::new("/proc/self/stat").exists()
        {
            return;
        }

        let child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = child.id();
        own_spawned_daemon(child);

        let proc_entry = std::path::PathBuf::from(format!("/proc/{pid}"));
        let stat_path = proc_entry.join("stat");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while proc_entry.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if proc_entry.exists() {
            let stat = std::fs::read_to_string(stat_path).unwrap_or_else(|error| error.to_string());
            panic!("spawned child pid {pid} was not reaped; /proc/{pid}/stat: {stat}");
        }
    }

    /// THE-4803: the waiter is the only witness of a daemon's real status.
    #[test]
    fn the_waiter_records_only_a_failed_or_signalled_status() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        use crate::daemon::lifecycle_record::{self, Event};

        let _state = crate::daemon::support::IsolatedState::new();
        let log = tempfile::NamedTempFile::new().expect("create log capture");
        let writer = log.reopen().expect("open log capture");
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.try_clone().expect("clone log capture"))
            .finish();
        let _logging = tracing::subscriber::set_default(subscriber);
        let mut failed = Vec::new();
        for (script, expected) in [
            ("exit 0", None),
            ("exit 3", Some("exit status: 3")),
            ("kill -KILL $$", Some("signal: 9")),
        ] {
            let child = std::process::Command::new("sh")
                .args(["-c", script])
                .spawn()
                .expect("spawn child");
            if let Some(expected) = expected {
                failed.push((i64::from(child.id()), expected));
            }
            reap_spawned_daemon(child);
        }

        let log = std::fs::read_to_string(log.path()).expect("read log capture");
        let warnings: Vec<&str> = log
            .lines()
            .filter(|line| line.contains("spawned pane daemon exited abnormally"))
            .collect();
        assert_eq!(warnings.len(), failed.len(), "{log}");
        for (warning, (_, expected)) in warnings.iter().zip(&failed) {
            assert!(warning.contains(" WARN thegn::daemon:"), "{warning}");
            assert!(warning.contains(expected), "{warning}");
        }

        let records = lifecycle_record::read();
        assert_eq!(records.len(), failed.len(), "{records:?}");
        for (record, (pid, expected)) in records.iter().zip(failed) {
            assert_eq!(record.event, Event::Status);
            assert_eq!(record.pid, pid);
            let status = record.status.as_deref().unwrap_or_default();
            assert!(status.contains(expected), "{status}");
        }
    }

    #[test]
    fn sequence_gap_streak_backs_off_resets_and_obeys_window() {
        let start = tokio::time::Instant::now();
        let mut streak = None;
        let mut expected = Vec::new();
        for second in 0..9 {
            let decision = on_sequence_gap(
                &mut streak,
                Duration::from_secs(600),
                start + Duration::from_secs(second),
            );
            let GapDecision::Backoff(backoff) = decision else {
                panic!("gap within the window should back off");
            };
            expected.push(backoff);
        }
        assert_eq!(
            expected,
            [
                500, 1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000, 30_000
            ]
            .map(Duration::from_millis)
        );

        let resumed_at = streak.unwrap().resumed_at;
        assert_eq!(
            on_sequence_gap(
                &mut streak,
                Duration::from_secs(600),
                resumed_at + Duration::from_secs(61),
            ),
            GapDecision::Backoff(Duration::from_millis(500))
        );
        assert_eq!(streak.unwrap().gaps, 1);

        let mut window_streak = None;
        let mut decision = GapDecision::Backoff(Duration::ZERO);
        for second in 0..=600 {
            decision = on_sequence_gap(
                &mut window_streak,
                Duration::from_secs(600),
                start + Duration::from_secs(second),
            );
        }
        assert_eq!(
            decision,
            GapDecision::Unstable {
                gaps: 601,
                elapsed: Duration::from_secs(600),
            }
        );

        let mut unlimited_streak = None;
        for second in 0..=900 {
            assert!(matches!(
                on_sequence_gap(
                    &mut unlimited_streak,
                    Duration::ZERO,
                    start + Duration::from_secs(second),
                ),
                GapDecision::Backoff(_)
            ));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn sustained_sequence_gaps_end_the_pane_as_unstable() {
        let tracker = gap_tracker(Duration::from_secs(1));
        let (frame_tx, end_tx, stream) = attach_stream_with_end();
        let mut session = adapt("session-1".into(), stream, tracker.clone());
        end_tx
            .send(StreamEnd::SequenceGap {
                expected: 4,
                got: 7,
            })
            .unwrap();
        drop(frame_tx);
        assert_eq!(session.frames.recv().await, None);

        tokio::time::advance(Duration::from_secs(2)).await;
        let (frame_tx, end_tx, stream) = attach_stream_with_end();
        let mut session = adapt("session-1".into(), stream, tracker);
        end_tx
            .send(StreamEnd::SequenceGap {
                expected: 8,
                got: 12,
            })
            .unwrap();
        drop(frame_tx);

        let Some(ExecFrame::Stdout(bytes)) = session.frames.recv().await else {
            panic!("unstable stream should emit a diagnostic");
        };
        assert!(
            String::from_utf8(bytes)
                .unwrap()
                .contains("pane stream unstable")
        );
        assert_eq!(session.frames.recv().await, Some(ExecFrame::Exit(254)));
        assert_eq!(session.frames.recv().await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_single_sequence_gap_backs_off_before_reconnecting() {
        let before = tokio::time::Instant::now();
        let (frame_tx, end_tx, stream) = attach_stream_with_end();
        let mut session = adapt(
            "session-1".into(),
            stream,
            gap_tracker(Duration::from_secs(600)),
        );
        end_tx
            .send(StreamEnd::SequenceGap {
                expected: 2,
                got: 5,
            })
            .unwrap();
        drop(frame_tx);
        assert_eq!(session.frames.recv().await, None);
        assert!(tokio::time::Instant::now().duration_since(before) >= GAP_BACKOFF_BASE);
    }

    #[tokio::test]
    async fn permanent_stream_outcomes_emit_diagnostic_and_unknown_exit() {
        let cases = [
            (
                StreamEnd::IdentityMismatch {
                    expected: "session-1".into(),
                    got: "session-2".into(),
                },
                "IdentityMismatch",
            ),
            (
                StreamEnd::Protocol("duplicate Hello".into()),
                "duplicate Hello",
            ),
        ];

        for (end, reason) in cases {
            let (frame_tx, end_tx, stream) = attach_stream_with_end();
            let mut session = adapt(
                "session-1".into(),
                stream,
                gap_tracker(Duration::from_secs(600)),
            );
            end_tx.send(end).unwrap();
            drop(frame_tx);

            let diagnostic = tokio::time::timeout(Duration::from_secs(1), session.frames.recv())
                .await
                .unwrap()
                .unwrap();
            let ExecFrame::Stdout(bytes) = diagnostic else {
                panic!("expected a stream failure diagnostic");
            };
            let diagnostic = String::from_utf8(bytes).unwrap();
            assert!(diagnostic.starts_with("\r\n[pane stream failed: "));
            assert!(diagnostic.ends_with("]\r\n"));
            assert!(diagnostic.contains(reason), "{diagnostic:?}");
            assert_eq!(session.frames.recv().await, Some(ExecFrame::Exit(254)));
            assert_eq!(session.frames.recv().await, None);
        }
    }

    #[tokio::test]
    async fn transient_and_clean_stream_ends_emit_no_exit() {
        for end in [
            StreamEnd::TransportLost("socket reset".into()),
            StreamEnd::CleanClose,
        ] {
            let (frame_tx, end_tx, stream) = attach_stream_with_end();
            let mut session = adapt(
                "session-1".into(),
                stream,
                gap_tracker(Duration::from_secs(600)),
            );
            end_tx.send(end).unwrap();
            drop(frame_tx);
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(1), session.frames.recv())
                    .await
                    .unwrap(),
                None
            );
        }
    }

    #[tokio::test]
    async fn adapter_byte_budget_bounds_queued_stdout_and_drains_in_order() {
        let frame_size = MAX_WIRE_PAYLOAD / 2;
        let count = ADAPTER_BYTE_BUDGET / frame_size + 3;
        let (frame_tx, frames) = tokio_mpsc::channel(count);
        let (control, _controls) = tokio_mpsc::channel(1);
        let stream = AttachStream {
            frames,
            control,
            end: tokio::sync::oneshot::channel().1,
        };
        let mut session = adapt(
            "session-1".into(),
            stream,
            gap_tracker(Duration::from_secs(600)),
        );
        for seq in 0..count {
            frame_tx
                .send(EventFrame::PaneDelta {
                    session: "session-1".into(),
                    seq: seq as u64,
                    bytes: vec![b'x'; frame_size],
                })
                .await
                .unwrap();
        }

        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(session.frames.len() * frame_size <= ADAPTER_BYTE_BUDGET);

        for _ in 0..count {
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(2), session.frames.recv())
                    .await
                    .unwrap(),
                Some(ExecFrame::Stdout(vec![b'x'; frame_size]))
            );
        }
    }

    #[test]
    fn channel_from_scope_reply_reads_only_a_string_channel_field() {
        assert_eq!(
            channel_from_scope_reply(&serde_json::json!({ "scope": "v1-a", "channel": "dev" })),
            Some("dev".to_owned())
        );
        assert_eq!(
            channel_from_scope_reply(&serde_json::json!({ "scope": "v1-a" })),
            None
        );
        assert_eq!(
            channel_from_scope_reply(&serde_json::json!({ "scope": "v1-a", "channel": 7 })),
            None
        );
    }

    #[test]
    fn lead_listener_from_scope_reply_reads_only_a_socket_address() {
        let reply = |value: serde_json::Value| {
            lead_listener_from_scope_reply(
                &serde_json::json!({ "scope": "v1-a", "lead_listener": value }),
            )
        };
        assert_eq!(
            reply(serde_json::json!("127.0.0.1:4242")),
            Some("127.0.0.1:4242".parse().unwrap())
        );
        assert_eq!(reply(serde_json::Value::Null), None);
        assert_eq!(reply(serde_json::json!("not an address")), None);
        // An older daemon says nothing: no listener to vouch for.
        assert_eq!(
            lead_listener_from_scope_reply(&serde_json::json!({ "scope": "v1-a" })),
            None
        );
    }

    #[test]
    fn daemon_channel_mismatch_is_refused_and_legacy_channel_is_accepted() {
        let mismatch = verify_daemon_channel(Some("stable"), "dev").unwrap_err();
        assert!(
            mismatch
                .to_string()
                .contains("reached a stable channel daemon")
        );
        assert!(verify_daemon_channel(Some("dev"), "dev").is_ok());
        assert!(verify_daemon_channel(None, "dev").is_ok());
    }

    #[test]
    fn scope_reply_classification_is_fail_closed_and_accepts_legacy_daemons() {
        let expected = vec!["v1-current".to_owned(), "/old/state/thegn".to_owned()];
        assert_eq!(
            classify_scope_reply(Ok(serde_json::json!({ "scope": "v1-current" })), &expected),
            ScopeCheck::Match {
                scope: "v1-current".to_owned(),
                channel: None,
            }
        );
        assert_eq!(
            classify_scope_reply(
                Ok(serde_json::json!({ "scope": "/old/state/thegn" })),
                &expected
            ),
            ScopeCheck::Match {
                scope: "/old/state/thegn".to_owned(),
                channel: None,
            }
        );
        assert_eq!(
            classify_scope_reply(Ok(serde_json::json!({ "scope": "v1-other" })), &expected),
            ScopeCheck::Mismatch {
                scope: "v1-other".to_owned(),
                channel: None,
            }
        );
        assert_eq!(
            classify_scope_reply(
                Err(anyhow::Error::new(
                    thegn_svc::control::client::ControlRequestError::new(404, ""),
                )),
                &expected
            ),
            ScopeCheck::Unknown
        );
        assert_eq!(
            classify_scope_reply(
                Err(anyhow::Error::new(
                    thegn_svc::control::client::ControlRequestError::new(500, ""),
                )),
                &expected
            ),
            ScopeCheck::NotOurs
        );
        assert_eq!(
            classify_scope_reply(
                Err(anyhow::Error::new(
                    thegn_svc::control::client::ControlBoundError::RequestTimeout,
                )),
                &expected
            ),
            ScopeCheck::TimedOut
        );
        assert_eq!(
            classify_scope_reply(
                Err(anyhow::Error::new(
                    thegn_svc::control::client::ControlProtocolError::EmptySuccessBody,
                )),
                &expected
            ),
            ScopeCheck::Unknown
        );
        assert_eq!(
            classify_scope_reply(
                Err(anyhow::Error::new(
                    thegn_svc::control::client::ControlProtocolError::MissingJsonContentType,
                )),
                &expected
            ),
            ScopeCheck::Unknown
        );
        assert_eq!(
            classify_scope_reply(
                Err(anyhow::Error::new(
                    thegn_svc::control::client::ControlProtocolError::InvalidJson,
                )),
                &expected
            ),
            ScopeCheck::NotOurs
        );
        assert_eq!(
            classify_scope_reply(Ok(serde_json::json!({})), &expected),
            ScopeCheck::NotOurs
        );
        assert_eq!(
            classify_scope_reply(Ok(serde_json::json!({ "scope": 42 })), &expected),
            ScopeCheck::NotOurs
        );
        assert_eq!(
            classify_scope_reply(
                Ok(serde_json::json!({ "scope": "v1-current", "channel": "unknown" })),
                &expected,
            ),
            ScopeCheck::NotOurs
        );
    }

    #[test]
    fn registry_discovery_does_not_adopt_legacy_unix_socket() {
        let legacy = std::path::Path::new("/state/thegn/run/daemon.sock");
        assert!(is_legacy_unix_addr(
            &ControlAddr::Unix(legacy.to_path_buf()),
            legacy
        ));
        assert!(!is_legacy_unix_addr(
            &ControlAddr::Unix("/run/user/7/thegn/daemon.sock".into()),
            legacy
        ));
        assert!(!is_legacy_unix_addr(
            &ControlAddr::Tcp {
                addr: "127.0.0.1:1".into(),
                token: "secret".into(),
            },
            legacy
        ));
    }

    #[tokio::test]
    async fn candidate_scan_short_circuits_on_the_first_verified_daemon() {
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let probe_calls = calls.clone();
        let scan = scan_candidates(
            vec![
                ControlAddr::Unix("/a.sock".into()),
                ControlAddr::Unix("/b.sock".into()),
            ],
            Duration::from_secs(1),
            move |_| {
                probe_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { StopProbe::Ours })
            },
        )
        .await;
        assert!(scan.found.is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(scan.unassessed.is_empty());
    }

    #[tokio::test]
    async fn candidate_scan_deduplicates_registry_and_configured_socket() {
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let probe_calls = calls.clone();
        let scan = scan_candidates(
            vec![
                ControlAddr::Unix("/a.sock".into()),
                ControlAddr::Unix("/a.sock".into()),
                ControlAddr::Tcp {
                    addr: "127.0.0.1:1".into(),
                    token: "secret".into(),
                },
            ],
            Duration::from_secs(1),
            move |_| {
                probe_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { StopProbe::NotRunning })
            },
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(scan.found.is_none());
        assert!(scan.unassessed.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn candidate_scan_reports_unassessed_candidates_at_the_shared_deadline() {
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let probe_calls = calls.clone();
        let start = tokio::time::Instant::now();
        let scan = scan_candidates(
            vec![
                ControlAddr::Unix("/a.sock".into()),
                ControlAddr::Unix("/b.sock".into()),
                ControlAddr::Tcp {
                    addr: "127.0.0.1:2".into(),
                    token: "secret".into(),
                },
            ],
            Duration::from_secs(5),
            move |addr| {
                probe_calls.fetch_add(1, Ordering::SeqCst);
                if matches!(addr, ControlAddr::Unix(path) if path == std::path::Path::new("/a.sock")) {
                    Box::pin(futures::future::pending())
                } else {
                    Box::pin(async { StopProbe::Ours })
                }
            },
        )
        .await;
        assert_eq!(scan.unassessed, ["/a.sock", "/b.sock", "127.0.0.1:2"]);
        assert!(scan.found.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let elapsed = tokio::time::Instant::now() - start;
        assert!(elapsed >= Duration::from_secs(5));
        assert!(elapsed < Duration::from_millis(5_002));
        assert!(
            scan.unassessed
                .iter()
                .all(|label| !label.contains("secret"))
        );
    }

    #[tokio::test]
    async fn candidate_scan_slow_registry_candidate_cannot_starve_local_socket() {
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let probe_calls = calls.clone();
        let scan = scan_startup_candidates(
            Some(ControlAddr::Unix("/configured.sock".into())),
            vec![ControlAddr::Tcp {
                addr: "127.0.0.1:2".into(),
                token: "secret".into(),
            }],
            Duration::from_millis(1),
            move |addr| {
                probe_calls.fetch_add(1, Ordering::SeqCst);
                if matches!(addr, ControlAddr::Unix(path) if path == std::path::Path::new("/configured.sock")) {
                    Box::pin(async {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        StopProbe::Ours
                    })
                } else {
                    Box::pin(futures::future::pending())
                }
            },
        )
        .await;

        assert!(scan.found.is_some());
        assert!(scan.unassessed.is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn candidate_scan_startup_refusal_is_typed() {
        let incomplete = CandidateScan {
            found: None,
            foreign: Vec::new(),
            unassessed: Vec::new(),
            unverified: Vec::new(),
            discovery: DiscoveryStatus::Incomplete,
        };
        assert!(
            startup_refusal(&incomplete, "/configured.sock")
                .unwrap()
                .to_string()
                .contains("discovery did not complete")
        );

        let unassessed = CandidateScan {
            found: None,
            foreign: Vec::new(),
            unassessed: vec!["/slow.sock".into()],
            unverified: Vec::new(),
            discovery: DiscoveryStatus::Complete,
        };
        assert!(
            startup_refusal(&unassessed, "/configured.sock")
                .unwrap()
                .to_string()
                .contains("not starting another daemon")
        );

        let configured_foreign = CandidateScan {
            found: None,
            foreign: vec![("/configured.sock".into(), "other-scope".into())],
            unassessed: Vec::new(),
            unverified: Vec::new(),
            discovery: DiscoveryStatus::Complete,
        };
        let refusal = startup_refusal(&configured_foreign, "/configured.sock").unwrap();
        assert!(format!("{refusal:#}").contains("belongs to a different state directory"));

        let other_foreign = CandidateScan {
            found: None,
            foreign: vec![("/other.sock".into(), "other-scope".into())],
            unassessed: Vec::new(),
            unverified: Vec::new(),
            discovery: DiscoveryStatus::Complete,
        };
        assert!(startup_refusal(&other_foreign, "/configured.sock").is_none());
    }

    #[tokio::test]
    async fn pairing_revoke_fallback_requires_confirmed_listener_absence() {
        let missing_listener = scan_startup_candidates(
            Some(ControlAddr::Unix("/missing.sock".into())),
            Vec::new(),
            Duration::from_secs(1),
            |_| Box::pin(async { StopProbe::NotRunning }),
        )
        .await;
        assert!(ensure_confirmed_daemon_absence(&missing_listener).is_ok());

        let inconclusive_listener = CandidateScan {
            found: None,
            foreign: Vec::new(),
            unassessed: Vec::new(),
            unverified: vec![("/candidate.sock".into(), "health timeout".into())],
            discovery: DiscoveryStatus::Complete,
        };
        assert!(ensure_confirmed_daemon_absence(&inconclusive_listener).is_err());
    }

    #[test]
    fn listener_absence_needs_a_missing_or_refused_socket() {
        let missing = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::NotFound))
            .context("connect control endpoint /x");
        let refused =
            anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::ConnectionRefused))
                .context("connect control endpoint /x");
        let timeout =
            anyhow::Error::new(thegn_svc::control::client::ControlBoundError::RequestTimeout);
        let denied = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        let protocol =
            anyhow::Error::new(thegn_svc::control::client::ControlProtocolError::InvalidJson);

        assert!(proves_no_listener(&missing));
        assert!(proves_no_listener(&refused));
        assert!(!proves_no_listener(&timeout));
        assert!(!proves_no_listener(&denied));
        assert!(!proves_no_listener(&protocol));
    }

    #[tokio::test]
    async fn probe_stop_target_reports_a_listener_that_hangs_up_as_unverified() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let socket = dir.path().join("d.sock");
        let endpoint = thegn_svc::ipc::IpcEndpoint::for_socket_path(&socket);
        let listener = match thegn_svc::ipc::IpcListener::bind_exclusive(&endpoint)
            .await
            .unwrap()
        {
            thegn_svc::ipc::BindOutcome::Bound(listener) => listener,
            thegn_svc::ipc::BindOutcome::AlreadyRunning => panic!("fresh socket must bind"),
        };
        let accept_task = tokio::spawn(async move {
            let mut listener = listener;
            while let Ok(stream) = listener.accept_stream().await {
                drop(stream);
            }
        });
        let client = ControlClient::new(ControlAddr::Unix(socket)).with_limits(
            thegn_svc::control::client::ControlLimits {
                request_timeout: Duration::from_secs(2),
                long_request_timeout: Duration::from_secs(2),
                ..Default::default()
            },
        );
        let probe = probe_stop_target(&client, &["scope".into()]).await;
        assert!(matches!(probe, StopProbe::Unverified(_)));
        accept_task.abort();
        assert!(accept_task.await.is_err());
    }

    #[tokio::test]
    async fn probe_stop_target_reports_a_missing_socket_as_not_running() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let client = ControlClient::new(ControlAddr::Unix(dir.path().join("missing.sock")));
        assert!(matches!(
            probe_stop_target(&client, &["scope".into()]).await,
            StopProbe::NotRunning
        ));
    }

    #[tokio::test]
    async fn candidate_scan_refuses_to_start_beside_an_unverified_endpoint() {
        let scan = scan_candidates(
            vec![ControlAddr::Unix("/a.sock".into())],
            Duration::from_secs(1),
            |_| Box::pin(async { StopProbe::Unverified("reply was cut short".into()) }),
        )
        .await;
        assert_eq!(
            scan.unverified,
            vec![("/a.sock".into(), "reply was cut short".into())]
        );
        let refusal = startup_refusal(&scan, "/configured.sock").unwrap();
        assert!(refusal.to_string().contains("/a.sock"));
        assert!(refusal.to_string().contains("not starting another daemon"));
    }

    #[tokio::test]
    async fn candidate_scan_bounds_a_listener_that_never_answers() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let socket = dir.path().join("d.sock");
        let endpoint = thegn_svc::ipc::IpcEndpoint::for_socket_path(&socket);
        let mut listener = match thegn_svc::ipc::IpcListener::bind_exclusive(&endpoint)
            .await
            .unwrap()
        {
            thegn_svc::ipc::BindOutcome::Bound(listener) => listener,
            thegn_svc::ipc::BindOutcome::AlreadyRunning => panic!("fresh socket must bind"),
        };
        let accept_task = tokio::spawn(async move {
            let mut streams = Vec::new();
            while let Ok(stream) = listener.accept_stream().await {
                streams.push(stream);
            }
            streams
        });
        let started = std::time::Instant::now();
        let candidate = ControlAddr::Unix(socket.clone());
        let scopes = vec!["scope".into()];
        let scan = scan_candidates(vec![candidate], Duration::from_millis(300), move |addr| {
            let scopes = scopes.clone();
            Box::pin(async move { probe_stop_target(&ControlClient::new(addr), &scopes).await })
        })
        .await;
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(scan.unassessed, [socket.display().to_string()]);
        assert!(scan.found.is_none());
        accept_task.abort();
        assert!(accept_task.await.is_err());
    }

    #[tokio::test]
    async fn probe_stop_target_reports_a_non_http_listener_as_unverified() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let socket = dir.path().join("d.sock");
        let endpoint = thegn_svc::ipc::IpcEndpoint::for_socket_path(&socket);
        let listener = match thegn_svc::ipc::IpcListener::bind_exclusive(&endpoint)
            .await
            .unwrap()
        {
            thegn_svc::ipc::BindOutcome::Bound(listener) => listener,
            thegn_svc::ipc::BindOutcome::AlreadyRunning => panic!("fresh socket must bind"),
        };
        let accept_task = tokio::spawn(async move {
            let mut listener = listener;
            while let Ok(mut stream) = listener.accept_stream().await {
                use tokio::io::AsyncWriteExt;
                if stream
                    .write_all(b"SSH-2.0-OpenSSH_9.9\r\n\r\n")
                    .await
                    .is_err()
                {
                    continue;
                }
                drop(stream);
            }
        });
        let client = ControlClient::new(ControlAddr::Unix(socket)).with_limits(
            thegn_svc::control::client::ControlLimits {
                request_timeout: Duration::from_secs(2),
                long_request_timeout: Duration::from_secs(2),
                ..Default::default()
            },
        );

        assert!(matches!(
            probe_stop_target(&client, &["scope".into()]).await,
            StopProbe::Unverified(_)
        ));
        accept_task.abort();
        assert!(accept_task.await.is_err());
    }

    #[tokio::test]
    async fn attach_close_is_forwarded_when_pane_output_queue_is_full() {
        let (frame_tx, frame_rx) = tokio_mpsc::channel(257);
        let (attach_control_tx, mut attach_control_rx) = tokio_mpsc::channel(1);
        let stream = AttachStream {
            frames: frame_rx,
            control: attach_control_tx,
            end: tokio::sync::oneshot::channel().1,
        };
        let session = adapt(
            "session-1".into(),
            stream,
            gap_tracker(Duration::from_secs(600)),
        );
        let snapshot = || EventFrame::PaneSnapshot {
            session: "session-1".into(),
            seq: 1,
            cols: 80,
            rows: 24,
            bytes: Vec::new(),
        };
        for _ in 0..257 {
            frame_tx.send(snapshot()).await.unwrap();
        }

        tokio::time::timeout(Duration::from_secs(2), async {
            while session.frames.len() != 256 || frame_tx.capacity() != 257 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        session.control.send(ExecControl::Close).await.unwrap();

        let close = tokio::time::timeout(Duration::from_secs(2), attach_control_rx.recv())
            .await
            .unwrap();
        assert!(matches!(close, Some(AttachControl::Close)));
    }

    #[tokio::test]
    async fn wrong_session_pane_frame_is_not_forwarded() {
        let (frame_tx, frame_rx) = tokio_mpsc::channel(1);
        let (attach_control_tx, _attach_control_rx) = tokio_mpsc::channel(1);
        let stream = AttachStream {
            frames: frame_rx,
            control: attach_control_tx,
            end: tokio::sync::oneshot::channel().1,
        };
        let mut session = adapt(
            "session-1".into(),
            stream,
            gap_tracker(Duration::from_secs(600)),
        );
        frame_tx
            .send(EventFrame::PaneSnapshot {
                session: "session-2".into(),
                seq: 0,
                cols: 80,
                rows: 24,
                bytes: b"wrong".to_vec(),
            })
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), session.frames.recv())
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn empty_initial_snapshot_is_not_forwarded_but_prompt_snapshot_is() {
        let (frame_tx, frame_rx) = tokio_mpsc::channel(2);
        let (attach_control_tx, _attach_control_rx) = tokio_mpsc::channel(1);
        let stream = AttachStream {
            frames: frame_rx,
            control: attach_control_tx,
            end: tokio::sync::oneshot::channel().1,
        };
        let mut session = adapt(
            "session-1".into(),
            stream,
            gap_tracker(Duration::from_secs(600)),
        );
        let (pane_events, _pane_events_rx) = tokio_mpsc::channel(1);
        let (pane_control, _pane_control_rx) = tokio_mpsc::channel(1);
        let mut panes = crate::panes::Panes::new(pane_events);
        panes
            .table
            .insert(9, crate::pane::PtyPane::test_stream(pane_control, 24, 80));
        let mut backlog = crate::pty_drain::PtyBacklog::default();
        let mut degraded_at = std::collections::HashMap::from([(9, std::time::Instant::now())]);
        frame_tx
            .send(EventFrame::PaneSnapshot {
                session: "session-1".into(),
                seq: 0,
                cols: 80,
                rows: 24,
                bytes: b"\x1b[2J\x1b[H".to_vec(),
            })
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), session.frames.recv())
                .await
                .is_err(),
            "a blank snapshot must not become output evidence"
        );
        crate::pty_drain::drain_backlog_work(
            &mut backlog,
            1024,
            Duration::from_secs(1),
            std::time::Instant::now(),
            |_, _, _| unreachable!("the adapter delivered no zero-sequence bytes"),
            || false,
        );
        crate::pty_drain::prune_output_degraded(&mut degraded_at, &panes);
        assert!(
            degraded_at.contains_key(&9),
            "the drain keeps a silent shell eligible for its one-time swap"
        );
        frame_tx
            .send(EventFrame::PaneSnapshot {
                session: "session-1".into(),
                seq: 1,
                cols: 80,
                rows: 24,
                bytes: b"user$ ".to_vec(),
            })
            .await
            .unwrap();
        let Some(ExecFrame::Stdout(prompt)) = session.frames.recv().await else {
            unreachable!("the prompt-bearing snapshot is output")
        };
        assert_eq!(prompt.as_slice(), b"user$ ");
        backlog.push(9, prompt);
        crate::pty_drain::drain_backlog_work(
            &mut backlog,
            1024,
            Duration::from_secs(1),
            std::time::Instant::now(),
            |id, bytes, admitted| {
                let pane = panes.table.get_mut(&id).unwrap();
                pane.feed_generation(bytes, admitted);
            },
            || false,
        );
        crate::pty_drain::prune_output_degraded(&mut degraded_at, &panes);
        assert!(
            !degraded_at.contains_key(&9),
            "the drain retires the watchdog once the snapshot contains a prompt"
        );
    }

    /// The daemon reports `code: None` exactly when the exit is unreapable
    /// (killed / reaped out-of-band). That must surface as a distinct
    /// non-zero sentinel, never as success.
    #[test]
    fn unknown_exit_maps_to_the_nonzero_sentinel() {
        assert_eq!(exec_exit_code(Some(0)), 0);
        assert_eq!(exec_exit_code(Some(1)), 1);
        assert_eq!(exec_exit_code(Some(137)), 137);
        assert_eq!(exec_exit_code(None), EXIT_STATUS_UNKNOWN);
        assert_ne!(
            exec_exit_code(None),
            0,
            "an unknown exit must not read as success"
        );
    }

    /// Only a pane's FIRST attach requests the history tail; its reconnects do
    /// not, or every transient drop would append the tail again.
    #[test]
    fn only_the_first_attach_on_a_pane_requests_history() {
        let pane: HistoryOnce = Default::default();
        assert!(claim_history(&pane), "fresh pane: history wanted");
        assert!(
            !claim_history(&pane),
            "this pane's reconnects must skip the history tail"
        );
    }

    /// The cell is per PANE, not per session. A second pane attaching a session
    /// this process already showed is a brand-new `PtyPane` with an empty
    /// emulator (a re-materialize after an eviction, or a terminal restored from
    /// its persisted layout) — it must get the tail, or it comes up blank and
    /// reads exactly like the shell having restarted.
    #[test]
    fn a_second_pane_on_the_same_session_still_gets_the_history() {
        let first: HistoryOnce = Default::default();
        let second: HistoryOnce = Default::default();
        assert!(claim_history(&first));
        assert!(
            claim_history(&second),
            "a fresh pane's empty emulator needs the tail"
        );
    }

    /// Every short-lived `DaemonSource` a pane's `LazyDaemonSource` builds
    /// shares the one cell — a per-`DaemonSource` cell would read as "first
    /// attach" on every reconnect.
    #[test]
    fn cloned_cells_share_the_claim() {
        let pane: HistoryOnce = Default::default();
        let per_call = std::sync::Arc::clone(&pane);
        assert!(claim_history(&per_call));
        assert!(!claim_history(&pane), "the clone consumed the claim");
    }

    #[test]
    fn failed_or_cancelled_attach_releases_its_history_claim() {
        let pane = HistoryOnce::default();
        drop(HistoryClaim::new(&pane));
        let mut next = HistoryClaim::new(&pane);
        assert!(next.include);
        next.delivered = true;
        drop(next);
        assert!(!HistoryClaim::new(&pane).include);
    }

    #[tokio::test]
    async fn lazy_absence_queries_only_the_last_attach_endpoint_and_decodes_strictly() {
        use axum::{Router, body::Body, http::header, response::Response, routing::get};
        use serde_json::json;
        let cases: Vec<(Vec<u8>, Option<&'static str>, Option<bool>)> = vec![
            (
                serde_json::to_vec(&json!({"sessions": []})).unwrap(),
                Some("application/json"),
                Some(true),
            ),
            (
                serde_json::to_vec(
                    &json!({"sessions": [SessionInfo { id: "live".into(), ..Default::default() }]}),
                )
                .unwrap(),
                Some("application/json"),
                Some(false),
            ),
            (
                serde_json::to_vec(&json!({})).unwrap(),
                Some("application/json"),
                None,
            ),
            (
                serde_json::to_vec(&json!({"sessions": null})).unwrap(),
                Some("application/json"),
                None,
            ),
            (
                serde_json::to_vec(&json!({"sessions": [SessionInfo::default()]})).unwrap(),
                Some("application/json"),
                None,
            ),
            (b"{truncated".to_vec(), Some("application/json"), None),
            (
                b"<html>proxy failure</html>".to_vec(),
                Some("text/html"),
                None,
            ),
            (Vec::new(), Some("application/json"), None),
        ];
        for (body, content_type, expected) in cases {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                axum::serve(
                    listener,
                    Router::new().route(
                        "/v1/sessions",
                        get(move || async move {
                            let mut response = Response::new(Body::from(body));
                            if let Some(content_type) = content_type {
                                response
                                    .headers_mut()
                                    .insert(header::CONTENT_TYPE, content_type.parse().unwrap());
                            }
                            response
                        }),
                    ),
                )
                .await
                .unwrap();
            });
            let source = LazyDaemonSource {
                cfg: DaemonConfig::default(),
                control_addr: None,
                worktree: None,
                pane_request_id: None,
                admission_root: None,
                secret_env_file_path: None,
                secret_env_file: None,
                server_launch: None,
                attached_once: Default::default(),
                gap_streak: Default::default(),
                last_client: std::sync::Mutex::new(PinnedDaemon {
                    client: Some(ControlClient::new(ControlAddr::HttpOrigin {
                        origin: format!("http://{address}"),
                        token: "fixture".into(),
                    })),
                    ..Default::default()
                }),
                client_id: pane_client_id(),
            };
            // No health endpoint exists. This must use the recorded client,
            // never discovery/ensure_daemon (or the user's configured socket).
            assert_eq!(source.session_absent("live").await.ok(), expected);
            server.abort();
        }
        let source = LazyDaemonSource {
            cfg: DaemonConfig::default(),
            control_addr: None,
            worktree: None,
            pane_request_id: None,
            admission_root: None,
            secret_env_file_path: None,
            secret_env_file: None,
            server_launch: None,
            attached_once: Default::default(),
            gap_streak: Default::default(),
            last_client: Default::default(),
            client_id: pane_client_id(),
        };
        assert!(source.session_absent("live").await.is_err());
        assert!(
            !source.outlives_outage(),
            "the local daemon keeps the bounded budget"
        );
    }

    /// THE-4604: a launch composed on this machine is only ever built into a
    /// request for the local socket. Any other address gets the refusal.
    #[tokio::test]
    async fn a_locally_composed_open_is_refused_for_every_non_unix_address() {
        let source = |addr: ControlAddr| DaemonSource {
            client: ControlClient::new(addr),
            worktree: Some("/w".into()),
            pane_request_id: None,
            secret_env_file_path: Some("/state/pane.env".into()),
            secret_env_file: None,
            server_launch: None,
            attached_once: Default::default(),
            gap_tracker: gap_tracker(Duration::ZERO),
            client_id: "fixture-client".into(),
        };
        let spec = ExecSpec {
            argv: vec!["/client/bin/bwrap".into()],
            tty: true,
            rows: 24,
            cols: 80,
            env: vec![("HOME".into(), "/client/home".into())],
            cwd: Some("/client/w".into()),
        };

        #[allow(unused_mut)] // extended only with the Iroh transport
        let mut remote = vec![
            ControlAddr::Tcp {
                addr: "198.51.100.7:5380".into(),
                token: "fixture-token".into(),
            },
            ControlAddr::HttpOrigin {
                origin: "https://server.example".into(),
                token: "fixture-token".into(),
            },
        ];
        #[cfg(feature = "iroh")]
        remote.push(ControlAddr::Iroh {
            endpoint: iroh::EndpointAddr::from_parts(
                iroh::SecretKey::from_bytes(&[7; 32]).public(),
                [],
            ),
            relay: thegn_svc::control::iroh::RelayPolicy::Disabled,
            token: "fixture-token".into(),
        });
        for addr in remote {
            let label = addr_label(&addr);
            let source = source(addr);
            let error = source
                .open_request(&spec)
                .expect_err("a remote address gets no client-composed request")
                .to_string();
            assert!(error.contains(&label), "{error}");
            assert!(error.contains("composed for this machine"), "{error}");
            assert!(!error.contains("/client/"), "{error}");
            assert!(!error.contains("fixture-token"), "{error}");
            // The pane's own open path stops at the same refusal, unsent.
            let Err(opened) = source.open(&spec).await else {
                panic!("the pane open must be refused")
            };
            assert_eq!(opened.to_string(), error);
        }

        let request = source(ControlAddr::Unix("/run/x/daemon.sock".into()))
            .open_request(&spec)
            .expect("the local socket is unchanged");
        assert_eq!(request.argv, spec.argv);
        assert_eq!(request.cwd, spec.cwd);
        assert_eq!(request.env, spec.env);
        assert_eq!(
            request.secret_env_file_path.as_deref(),
            Some("/state/pane.env")
        );
        assert!(request.already_capped);
    }

    #[tokio::test]
    async fn failed_attach_after_open_kills_the_orphaned_session() {
        use axum::{
            Router,
            routing::{delete, post},
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let killed = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = killed.clone();
        // No attach route: the websocket handshake is refused after the open.
        let app = Router::new()
            .route(
                "/v1/launch/open",
                post(|| async {
                    axum::Json(thegn_svc::control::LaunchOpenReply {
                        sessions: vec![SessionInfo {
                            id: "opened".into(),
                            ..Default::default()
                        }],
                        split: false,
                    })
                }),
            )
            .route(
                "/v1/sessions/{id}",
                delete(
                    move |axum::extract::Path(id): axum::extract::Path<String>| {
                        let seen = seen.clone();
                        async move {
                            seen.lock().unwrap().push(id);
                            axum::Json(serde_json::json!({"ok": true}))
                        }
                    },
                ),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let source = DaemonSource {
            client: ControlClient::new(ControlAddr::Tcp {
                addr: address.to_string(),
                token: "fixture".into(),
            }),
            worktree: Some("/srv/app/wt".into()),
            pane_request_id: None,
            secret_env_file_path: None,
            secret_env_file: None,
            server_launch: Some("shell".into()),
            attached_once: Default::default(),
            gap_tracker: gap_tracker(Duration::ZERO),
            client_id: "fixture-client".into(),
        };
        // Below the locality guard: this TCP fixture tests orphan cleanup.
        let request = OpenSpec {
            argv: vec!["sh".into()],
            rows: 24,
            cols: 80,
            ..Default::default()
        };
        assert!(source.send_open(&request).await.is_err());
        assert_eq!(*killed.lock().unwrap(), vec!["opened".to_string()]);
        server.abort();
    }

    #[tokio::test]
    async fn failed_attach_returns_promptly_when_orphan_delete_stalls() {
        use axum::{
            Router,
            routing::{delete, post},
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let deleted = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = deleted.clone();
        // No attach route: the websocket handshake is refused after the open.
        // DELETE is observed but never answered to model a stalled daemon.
        let app = Router::new()
            .route(
                "/v1/launch/open",
                post(|| async {
                    axum::Json(thegn_svc::control::LaunchOpenReply {
                        sessions: vec![SessionInfo {
                            id: "opened".into(),
                            ..Default::default()
                        }],
                        split: false,
                    })
                }),
            )
            .route(
                "/v1/sessions/{id}",
                delete(
                    move |axum::extract::Path(id): axum::extract::Path<String>| {
                        let seen = seen.clone();
                        async move {
                            seen.lock().unwrap().push(id);
                            std::future::pending::<axum::Json<serde_json::Value>>().await
                        }
                    },
                ),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let source = DaemonSource {
            client: ControlClient::new(ControlAddr::Tcp {
                addr: address.to_string(),
                token: "fixture".into(),
            }),
            worktree: Some("/srv/app/wt".into()),
            pane_request_id: None,
            secret_env_file_path: None,
            secret_env_file: None,
            server_launch: Some("shell".into()),
            attached_once: Default::default(),
            gap_tracker: gap_tracker(Duration::ZERO),
            client_id: "fixture-client".into(),
        };
        // Below the locality guard: this TCP fixture tests orphan cleanup.
        let request = OpenSpec {
            argv: vec!["sh".into()],
            rows: 24,
            cols: 80,
            ..Default::default()
        };

        let started = tokio::time::Instant::now();
        let result = tokio::time::timeout(
            ORPHAN_CLEANUP_TIMEOUT + Duration::from_secs(1),
            source.send_open(&request),
        )
        .await;
        assert!(
            result
                .expect("orphan cleanup deadline bounds the pane")
                .is_err()
        );
        assert!(
            tokio::time::Instant::now() - started < ORPHAN_CLEANUP_TIMEOUT + Duration::from_secs(1)
        );
        assert_eq!(*deleted.lock().unwrap(), vec!["opened".to_string()]);
        server.abort();
    }

    /// THE-4789: the request carrying this machine's argv, env, paths and
    /// claims is built for the local socket and for no other address, however
    /// the source came to hold one.
    #[test]
    fn a_launch_resolved_here_is_built_only_for_the_local_socket() {
        let source = |addr| DaemonSource {
            client: ControlClient::new(addr),
            worktree: Some("/client/wt".into()),
            pane_request_id: Some(7),
            secret_env_file_path: Some("/client/state/pane.env".into()),
            secret_env_file: None,
            server_launch: None,
            attached_once: Default::default(),
            gap_tracker: gap_tracker(Duration::ZERO),
            client_id: "fixture-client".into(),
        };
        let spec = ExecSpec {
            argv: vec!["/client/bin/zsh".into()],
            tty: true,
            rows: 24,
            cols: 80,
            env: vec![("CLIENT_ONLY".into(), "value".into())],
            cwd: Some("/client/home".into()),
        };
        let remotes = vec![
            ControlAddr::Tcp {
                addr: "192.0.2.1:5380".into(),
                token: "fixture".into(),
            },
            ControlAddr::HttpOrigin {
                origin: "https://thegn.example.test".into(),
                token: "fixture".into(),
            },
            #[cfg(feature = "iroh")]
            ControlAddr::Iroh {
                endpoint: iroh::EndpointAddr::new(iroh::SecretKey::from_bytes(&[7; 32]).public()),
                relay: thegn_svc::control::iroh::RelayPolicy::Disabled,
                token: "fixture".into(),
            },
        ];
        for addr in remotes {
            let error = source(addr).open_request(&spec).unwrap_err();
            assert!(error.to_string().contains(REMOTE_LAUNCH_REFUSED));
        }

        let local = source(ControlAddr::Unix("/run/thegn/daemon.sock".into()))
            .open_request(&spec)
            .unwrap();
        assert_eq!(local.argv, spec.argv);
        assert_eq!(local.env, spec.env);
        assert_eq!(local.cwd, spec.cwd);
        assert_eq!(local.worktree.as_deref(), Some("/client/wt"));
        assert_eq!(
            local.secret_env_file_path.as_deref(),
            Some("/client/state/pane.env")
        );
        assert!(local.already_capped);
    }

    /// THE-4605: a pane on a selected server posts only the catalog id, the
    /// server's worktree and the size, whatever its `ExecSpec` holds; a launch
    /// that opened several sessions is refused with none left running; and a
    /// source without a catalog id posts nothing at all.
    #[tokio::test]
    async fn a_remote_pane_opens_a_server_launch_and_sends_nothing_resolved_here() {
        use axum::{
            Router,
            routing::{delete, get, post},
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let raw_opens = std::sync::Arc::new(AtomicUsize::new(0));
        let killed = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let (seen_body, seen_raw, seen_kill) = (bodies.clone(), raw_opens.clone(), killed.clone());
        let app = Router::new()
            .route(
                "/health",
                get(|| async { axum::Json(serde_json::json!({"ok": true})) }),
            )
            .route(
                "/v1/launch/open",
                post(move |axum::Json(body): axum::Json<Value>| {
                    let seen = seen_body.clone();
                    async move {
                        seen.lock().unwrap().push(body);
                        let session = |id: &str| SessionInfo {
                            id: id.into(),
                            ..Default::default()
                        };
                        axum::Json(thegn_svc::control::LaunchOpenReply {
                            sessions: vec![session("one"), session("two")],
                            split: true,
                        })
                    }
                }),
            )
            .route(
                "/v1/sessions",
                post(move || {
                    let seen = seen_raw.clone();
                    async move {
                        seen.fetch_add(1, Ordering::SeqCst);
                        axum::Json(SessionInfo::default())
                    }
                }),
            )
            .route(
                "/v1/sessions/{id}",
                delete(
                    move |axum::extract::Path(id): axum::extract::Path<String>| {
                        let seen = seen_kill.clone();
                        async move {
                            seen.lock().unwrap().push(id);
                            axum::Json(serde_json::json!({"ok": true}))
                        }
                    },
                ),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let source = |server_launch: Option<&str>| LazyDaemonSource {
            cfg: DaemonConfig::default(),
            control_addr: Some(ControlAddr::Tcp {
                addr: address.to_string(),
                token: "fixture".into(),
            }),
            worktree: Some("/srv/app/wt".into()),
            pane_request_id: Some(7),
            admission_root: None,
            secret_env_file_path: Some("/client/state/pane.env".into()),
            secret_env_file: None,
            server_launch: server_launch.map(str::to_string),
            attached_once: Default::default(),
            gap_streak: Default::default(),
            last_client: Default::default(),
            client_id: pane_client_id(),
        };
        let spec = ExecSpec {
            argv: vec!["/client/bin/zsh".into()],
            tty: true,
            rows: 24,
            cols: 80,
            env: vec![("CLIENT_ONLY".into(), "value".into())],
            cwd: Some("/client/home".into()),
        };

        let Err(error) = source(None).open(&spec).await else {
            panic!("a launch resolved here must not open on the server");
        };
        assert!(error.to_string().contains("configured launches"), "{error}");
        assert!(bodies.lock().unwrap().is_empty());

        let Err(error) = source(Some("agent:worker")).open(&spec).await else {
            panic!("two sessions do not fit one pane");
        };
        assert!(error.to_string().contains("2 sessions"), "{error}");
        assert_eq!(
            *bodies.lock().unwrap(),
            vec![serde_json::json!({
                "id": "agent:worker",
                "worktree": "/srv/app/wt",
                "rows": 24,
                "cols": 80,
            })]
        );
        assert_eq!(*killed.lock().unwrap(), ["one", "two"]);
        assert_eq!(raw_opens.load(Ordering::SeqCst), 0);
        server.abort();
    }

    #[tokio::test]
    async fn lazy_source_uses_scoped_loopback_peer_without_local_daemon() {
        use axum::{Router, body::Body, http::header, response::Response, routing::get};
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let scoped_token_seen = std::sync::Arc::new(AtomicBool::new(false));
        let seen = scoped_token_seen.clone();
        let app = Router::new()
            .route(
                "/health",
                get(|| async { axum::Json(serde_json::json!({"ok": true})) }),
            )
            .route(
                "/v1/sessions",
                get(move |headers: axum::http::HeaderMap| {
                    let seen = seen.clone();
                    async move {
                        seen.store(
                            headers
                                .get(header::AUTHORIZATION)
                                .and_then(|value| value.to_str().ok())
                                == Some("Bearer fixture-scoped-token"),
                            Ordering::SeqCst,
                        );
                        Response::builder()
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Body::from(r#"{"sessions":[]}"#))
                            .unwrap()
                    }
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let local_root = tempfile::tempdir().unwrap();
        let local_socket = local_root.path().join("unused.sock");
        let source = LazyDaemonSource {
            cfg: DaemonConfig {
                socket: local_socket.to_string_lossy().into_owned(),
                ..DaemonConfig::default()
            },
            control_addr: Some(ControlAddr::Tcp {
                addr: address.to_string(),
                token: "fixture-scoped-token".into(),
            }),
            worktree: None,
            pane_request_id: None,
            admission_root: None,
            secret_env_file_path: None,
            secret_env_file: None,
            server_launch: None,
            attached_once: Default::default(),
            gap_streak: Default::default(),
            last_client: Default::default(),
            client_id: pane_client_id(),
        };

        // An absence check only consults the endpoint pinned by the pane's first
        // open/attach, so pin the scoped peer the way that first attach would.
        source.source().await.unwrap();
        assert!(source.outlives_outage(), "a selected peer is retried");
        assert!(source.session_absent("not-present").await.unwrap());
        assert!(scoped_token_seen.load(Ordering::SeqCst));
        assert!(
            !local_socket.exists(),
            "the selected remote route did not create a local socket"
        );
        server.abort();
    }
    /// THE-3410: two panes in one compositor attached to the same daemon
    /// session must present distinct client ids (the daemon replaces a
    /// subscriber with the same id and a detach drops all of them), while one
    /// pane's reconnects keep its own id so they replace its stale subscriber.
    #[tokio::test]
    async fn panes_attach_with_distinct_stable_client_ids() {
        use axum::{Router, extract::RawQuery, http::StatusCode, routing::get};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let record = seen.clone();
        let app = Router::new().route(
            "/v1/sessions/{session}/attach",
            get(move |RawQuery(query): RawQuery| {
                let record = record.clone();
                async move {
                    let id = query
                        .unwrap_or_default()
                        .split('&')
                        .find_map(|pair| pair.strip_prefix("client_id=").map(str::to_owned))
                        .unwrap_or_default();
                    record.lock().unwrap().push(id);
                    StatusCode::NOT_FOUND
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let pane = || LazyDaemonSource {
            cfg: DaemonConfig::default(),
            control_addr: None,
            worktree: None,
            pane_request_id: None,
            secret_env_file_path: None,
            secret_env_file: None,
            server_launch: None,
            admission_root: None,
            attached_once: Default::default(),
            gap_streak: Default::default(),
            last_client: std::sync::Mutex::new(PinnedDaemon {
                client: Some(ControlClient::new(ControlAddr::HttpOrigin {
                    origin: format!("http://{address}"),
                    token: "fixture".into(),
                })),
                ..Default::default()
            }),
            client_id: pane_client_id(),
        };
        let (first, second) = (pane(), pane());
        // The fixture refuses the upgrade; only the requested id matters.
        let _ = first.attach("shared", 80, 24).await;
        let _ = second.attach("shared", 80, 24).await;
        let _ = first.attach("shared", 80, 24).await;
        server.abort();

        let ids = seen.lock().unwrap().clone();
        assert_eq!(ids.len(), 3, "every attach reached the daemon: {ids:?}");
        assert!(
            ids.iter().all(|id| id.starts_with("compositor-")),
            "{ids:?}"
        );
        assert_ne!(ids[0], ids[1], "two panes shared one attach client id");
        assert_eq!(ids[0], ids[2], "a pane's reconnect changed its client id");
    }

    fn pid_roster_app() -> axum::Router {
        axum::Router::new().route(
            "/v1/sessions",
            axum::routing::get(|| async {
                let row = SessionInfo {
                    id: "live".into(),
                    pid: Some(4242),
                    ..Default::default()
                };
                axum::Json(serde_json::json!({ "sessions": [row] }))
            }),
        )
    }

    fn pinned_source(addr: ControlAddr) -> LazyDaemonSource {
        LazyDaemonSource {
            cfg: DaemonConfig::default(),
            control_addr: Some(addr.clone()),
            worktree: None,
            pane_request_id: None,
            admission_root: None,
            secret_env_file_path: None,
            secret_env_file: None,
            server_launch: None,
            attached_once: Default::default(),
            gap_streak: Default::default(),
            last_client: std::sync::Mutex::new(PinnedDaemon {
                client: Some(ControlClient::new(addr)),
                ..Default::default()
            }),
            client_id: pane_client_id(),
        }
    }

    /// THE-4600: a network peer's roster pid names a process on that peer, so
    /// it must never be handed out as a local pid.
    #[tokio::test]
    async fn session_pid_is_none_for_a_network_daemon() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server =
            tokio::spawn(async move { axum::serve(listener, pid_roster_app()).await.unwrap() });
        for addr in [
            ControlAddr::Tcp {
                addr: address.to_string(),
                token: "fixture".into(),
            },
            ControlAddr::HttpOrigin {
                origin: format!("http://{address}"),
                token: "fixture".into(),
            },
        ] {
            let source = pinned_source(addr);
            assert!(
                !source.session_absent("live").await.unwrap(),
                "the roster row is reachable"
            );
            assert_eq!(source.session_pid("live").await, None);
        }
        server.abort();
    }

    #[tokio::test]
    async fn session_pid_is_reported_for_a_local_socket_daemon() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let socket = dir.path().join("d.sock");
        let endpoint = thegn_svc::ipc::IpcEndpoint::for_socket_path(&socket);
        let listener = match thegn_svc::ipc::IpcListener::bind_exclusive(&endpoint)
            .await
            .unwrap()
        {
            thegn_svc::ipc::BindOutcome::Bound(listener) => listener,
            thegn_svc::ipc::BindOutcome::AlreadyRunning => panic!("fresh socket must bind"),
        };
        let server =
            tokio::spawn(async move { axum::serve(listener, pid_roster_app()).await.unwrap() });
        let source = pinned_source(ControlAddr::Unix(socket));
        assert_eq!(source.session_pid("live").await, Some(4242));
        assert_eq!(source.session_pid("other").await, None);
        server.abort();
    }
}
