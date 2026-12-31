//! The pane daemon (`thegn daemon`, hidden): a headless tokio process that
//! owns portable-pty sessions so they survive UI clients detaching.
//!
//! One daemon per state dir (`$XDG_STATE_HOME/thegn`) — the DB, session
//! table, and worktree registry are all per-state-dir, so `just start` /
//! smoke-test isolation gets an isolated daemon for free. **The IPC endpoint
//! is the lock** (unix socket / Windows named pipe — `thegn_svc::ipc`):
//! whoever binds it is the daemon; a second instance exits 0 and the racing
//! client just connects to the winner.
//!
//! All timers here (heartbeat, lease reaper, idle-exit) are daemon-process
//! tokio tasks — the compositor's 0%-idle event-loop contract binds the UI
//! loop, not this process, and nothing here ever ticks a UI client (clients
//! only receive frames via their own mpsc + waker path).

pub(crate) mod agent_error_cache;
pub(crate) mod agent_open;
pub(crate) mod approval_effects;
pub(crate) mod calendar_api;
pub(crate) mod ci_control_rows;
pub(crate) mod client;
pub(crate) mod control_publish;
pub(crate) mod cr1_rows;
pub(crate) mod cr2_rows;
pub(crate) mod fork;
mod git_facts_watch;
mod health;
pub(crate) mod in_process;
pub(crate) mod inbox;
pub(crate) mod info_rows;
#[cfg(feature = "iroh")]
pub(crate) mod iroh_advert;
pub(crate) mod launch_catalog;
pub(crate) mod lead_caps;
mod lead_run;
pub(crate) mod lifecycle_record;
pub(crate) mod native_actions;
pub(crate) mod native_connections;
pub(crate) mod native_rows;
pub(crate) mod outage;
pub(crate) mod pipeline_reaper;
pub(crate) mod pipeline_retry;
pub(crate) mod plugins_status;
pub(crate) mod pr_queue_rows;
pub(crate) mod producers;
pub(crate) mod pty_diagnostics;
pub(crate) mod queue_workers;
pub(crate) mod record;
pub(crate) mod search_rows;
pub(crate) mod seatbelt_log;
pub(crate) mod service;
pub(crate) mod session;
pub(crate) mod share_service;
pub(crate) mod stage_executor;
pub(crate) mod stage_land;
pub(crate) mod stage_launch;
#[cfg(test)]
pub(crate) mod support;
pub(crate) mod tombstone;
pub(crate) mod tui_seed;
pub(crate) mod view_calendar;
pub(crate) mod view_config;
pub(crate) mod view_containers;
pub(crate) mod view_db_watch;
pub(crate) mod view_metrics;
pub(crate) mod view_notifications;
pub(crate) mod view_pipeline;
pub(crate) mod view_plugins;
pub(crate) mod view_review;
pub(crate) mod view_shares;
pub(crate) mod view_usage;
pub(crate) mod view_weather;
pub(crate) mod views;
pub(crate) mod workers;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use tokio::sync::{broadcast, mpsc};

use thegn_core::config::Config;
use thegn_core::control::plan_leases;
use thegn_core::control_wire::{EventFrame, LeaseEventKind};
use thegn_core::db::Db;
use thegn_core::store::{ControlStore, DaemonRow};

use service::DaemonService;
use session::{IdleTransition, SessionMsg};

/// Registry capability marker for daemons that participate in the THE-55
/// per-worktree open fence. A migration refuses an older daemon: it could
/// otherwise accept a matching session after migration's initial listing.
pub(crate) const SESSION_MIGRATION_FENCE_VERSION_SUFFIX: &str = "+session-migration-fence-v1";

/// Heartbeat cadence; discovery treats rows fresher than
/// [`thegn_svc::control::client::DAEMON_HEARTBEAT_TTL_MS`] as live.
const HEARTBEAT_SECS: u64 = 15;

/// The daemon mostly multiplexes session actors and control sockets; blocking
/// filesystem/process work uses Tokio's separate blocking pool. Keep the idle
/// async worker floor independent of the host's available CPU count.
const DAEMON_RUNTIME_WORKERS: usize = 4;

/// Bound concurrent blocking jobs as well as async workers. Git, database and
/// process operations can queue behind this limit instead of creating hundreds
/// of idle Tokio blocking threads.
const DAEMON_RUNTIME_BLOCKING_THREADS: usize = 16;

/// How long in-flight control requests get to finish once shutdown fires.
/// Long enough for a slow Git or provider call to answer; an unresponsive
/// control peer still cannot hold the daemon open past it (THE-3659).
const CONTROL_DRAIN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// Maximum registry rows handled per scope during one startup sweep (THE-295).
const MAX_SCOPE_REGISTRY_ROWS: usize = 256;

/// Local-only endpoint used to confirm that a Unix socket belongs to this
/// state directory. This is intentionally absent from the TCP control API.
pub(crate) const SCOPE_PATH: &str = "/daemon/scope";

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| thegn_core::time_policy::saturating_i64(d.as_millis()))
        .unwrap_or(0)
}

use thegn_core::util::hostname;

/// The daemon's scope key: the canonical state dir it serves.
pub(crate) fn scope_key() -> String {
    scope_key_for(&thegn_core::util::xdg_state_home().join("thegn"))
}

/// Current and pre-upgrade registry scopes for this state dir. The legacy
/// spelling is available only for UTF-8 paths; those paths were lossless under
/// the old scheme, so it cannot alias a distinct state dir.
pub(crate) fn scope_aliases() -> Vec<String> {
    let state_dir = thegn_core::util::xdg_state_home().join("thegn");
    let mut aliases = vec![scope_key_for(&state_dir)];
    if let Some(legacy) = state_dir.to_str() {
        aliases.push(legacy.to_owned());
    }
    aliases
}

fn scope_key_for(state_dir: &std::path::Path) -> String {
    thegn_core::config_daemon::state_scope_identity(state_dir)
}

/// The unix-only `GET /daemon/scope` route: the daemon's state scope plus the
/// release channel it runs on (so a dev CLI can spot a stable daemon that
/// strips dev-only config at load) and the address of its Lead listener.
fn scope_router(scope: String, channel: &str) -> axum::Router {
    let channel = channel.to_owned();
    axum::Router::new().route(
        SCOPE_PATH,
        axum::routing::get(move || {
            let scope = scope.clone();
            let channel = channel.clone();
            async move {
                // `lead_listener`: where THIS daemon's Lead listener is bound
                // (null when it serves none), so a client can tell it from a
                // stale published address that another service now answers.
                axum::Json(serde_json::json!({
                    "scope": scope,
                    "channel": channel,
                    "lead_listener": lead_caps::listener::bound_addr().map(|a| a.to_string()),
                }))
            }
        }),
    )
}

/// The control socket a daemon-hosted `thegn` was handed explicitly: the
/// daemon exports `THEGN_CONTROL_SOCKET` (with `THEGN_SESSION_ID`) to every
/// session it hosts, so a `thegn` running in one talks to THAT daemon instead of
/// re-deriving a socket from inherited `XDG_*` — which only matches by accident
/// of env inheritance and, when it does not (a sandbox, a different runtime
/// dir), starts a second daemon. Both variables are required, so a stray
/// `THEGN_CONTROL_SOCKET` in an interactive shell never redirects a TUI, and
/// the path must be absolute. Pure for tests.
pub(crate) fn hosted_control_socket(
    session_id: Option<&str>,
    control_socket: Option<&str>,
) -> Option<PathBuf> {
    let (session_id, control_socket) = (session_id?, control_socket?);
    if session_id.is_empty() || control_socket.is_empty() {
        return None;
    }
    let path = PathBuf::from(control_socket);
    path.is_absolute().then_some(path)
}

fn env_control_socket() -> Option<PathBuf> {
    hosted_control_socket(
        std::env::var("THEGN_SESSION_ID").ok().as_deref(),
        std::env::var("THEGN_CONTROL_SOCKET").ok().as_deref(),
    )
}

/// Resolve the control-socket path: the explicit one a hosting daemon handed
/// this process ([`hosted_control_socket`]), else config + env.
pub(crate) fn socket_path(dcfg: &thegn_core::config::DaemonConfig) -> PathBuf {
    env_control_socket().unwrap_or_else(|| socket_path_derived(dcfg))
}

/// Resolve the control-socket path from config + env (the pure helper lives in
/// core; this binds the ambient env).
fn socket_path_derived(dcfg: &thegn_core::config::DaemonConfig) -> PathBuf {
    let state_dir = thegn_core::util::xdg_state_home().join("thegn");
    let uid = effective_uid();
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR").ok();
    #[cfg(unix)]
    if dcfg.socket.is_empty() && runtime_dir.as_deref().is_none_or(str::is_empty) {
        let state_key = thegn_core::config_daemon::state_endpoint_key(&state_dir);
        let predictable = private_tmp_socket_path_with_key(uid, &state_key);
        let natural = match short_runtime_dir() {
            Some(private) => private.join(format!("thegn-{state_key}.sock")),
            None => predictable.clone(),
        };
        let max = thegn_core::config_daemon::max_socket_path_len(cfg!(target_os = "linux"));
        let socket = thegn_core::config_daemon::resolve_socket_path(
            natural,
            short_runtime_dir().as_deref(),
            max,
            cfg!(windows),
        );
        if is_implicit_private_tmp_fallback(dcfg, &socket, &predictable) {
            return private_tmp_socket_resolved(&state_dir, uid, &state_key, &predictable);
        }
        return socket;
    }
    socket_path_for(
        dcfg,
        runtime_dir.as_deref(),
        &state_dir,
        uid,
        short_runtime_dir(),
    )
}

/// Compose must not make the live daemon control directory reachable.
pub(crate) fn compose_guard(
    dcfg: &thegn_core::config::DaemonConfig,
) -> thegn_core::sandbox_compose::ComposeGuard {
    let extra = socket_path(dcfg)
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(std::path::Path::to_path_buf)
        .into_iter()
        .collect::<Vec<_>>();
    thegn_core::sandbox_compose::ComposeGuard::for_host(&extra)
}

/// Whether pane startup can safely route to a daemon endpoint. This deliberately
/// performs only metadata checks and a legacy connect probe; it never creates a
/// directory on the UI thread.
pub(crate) fn daemon_socket_usable(dcfg: &thegn_core::config::DaemonConfig) -> bool {
    let socket = socket_path(dcfg);
    static PROBES: std::sync::OnceLock<Mutex<HashMap<PathBuf, bool>>> = std::sync::OnceLock::new();
    let cache = PROBES.get_or_init(|| Mutex::new(HashMap::new()));
    let guard = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(usable) = guard.get(&socket) {
        return *usable;
    }
    drop(guard);
    let legacy = thegn_core::config_daemon::legacy_socket_path(
        &thegn_core::util::xdg_state_home().join("thegn"),
    );
    let usable = {
        #[cfg(unix)]
        {
            let private_tmp = if dcfg.socket.is_empty()
                && std::env::var("XDG_RUNTIME_DIR").map_or(true, |dir| dir.is_empty())
            {
                socket.clone()
            } else {
                PathBuf::new()
            };
            socket_usable_decision(
                legacy_socket_state(),
                &socket,
                &legacy,
                &private_tmp,
                // A socket the hosting daemon named is as explicit as config.
                !dcfg.socket.is_empty() || env_control_socket().is_some(),
                &live_dir_meta,
            )
        }
        #[cfg(not(unix))]
        {
            legacy_socket_state() != LegacySocketState::Live && socket != legacy
        }
    };
    cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(socket, usable);
    usable
}

#[cfg(unix)]
#[derive(Clone, Copy)]
struct DirMeta {
    is_dir: bool,
    is_symlink: bool,
    owned: bool,
    mode: u32,
}

#[cfg(unix)]
fn socket_usable_decision(
    legacy_state: LegacySocketState,
    socket: &std::path::Path,
    legacy: &std::path::Path,
    private_tmp: &std::path::Path,
    explicit: bool,
    probe: &dyn Fn(&std::path::Path) -> Option<DirMeta>,
) -> bool {
    if legacy_state == LegacySocketState::Live || socket == legacy {
        return false;
    }
    if explicit {
        return true;
    }
    let Some(parent) = socket.parent() else {
        return false;
    };
    if parent
        .parent()
        .and_then(std::path::Path::file_name)
        .is_some_and(|name| name == "thegn")
    {
        return runtime_socket_parent_usable(parent, probe);
    }
    if let Some(metadata) = probe(parent) {
        let parent_usable = metadata.is_dir
            && !metadata.is_symlink
            && metadata.owned
            && metadata.mode & 0o777 == 0o700;
        return parent_usable || socket == private_tmp;
    }
    if socket == private_tmp {
        return probe(std::path::Path::new("/tmp")).is_some_and(|metadata| {
            metadata.is_dir && !metadata.is_symlink && metadata.mode & 0o1000 != 0
        });
    }
    false
}

#[cfg(unix)]
fn runtime_socket_parent_usable(
    parent: &std::path::Path,
    probe: &dyn Fn(&std::path::Path) -> Option<DirMeta>,
) -> bool {
    // Runtime sockets have three directory levels below XDG_RUNTIME_DIR:
    // `thegn/<scope-key>/daemon.sock`. Check every existing ancestor in that
    // layout, even when the private per-scope leaf already exists.
    let mut ancestor = Some(parent);
    let mut found = false;
    let mut has_private_anchor = false;
    for depth in 0..3 {
        let Some(path) = ancestor else { break };
        if let Some(metadata) = probe(path) {
            found = true;
            if !metadata.is_dir || metadata.is_symlink || !metadata.owned {
                return false;
            }
            if depth == 0 || depth == 2 {
                if metadata.mode & 0o777 != 0o700 {
                    return false;
                }
                has_private_anchor = true;
            } else if metadata.mode & 0o022 != 0 {
                return false;
            }
        }
        ancestor = path.parent();
    }
    found && has_private_anchor
}

fn effective_uid() -> u32 {
    #[cfg(unix)]
    {
        unsafe { libc::geteuid() }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

fn private_tmp_socket_path(state_dir: &std::path::Path, euid: u32) -> PathBuf {
    private_tmp_socket_path_with_key(
        euid,
        &thegn_core::config_daemon::state_endpoint_key(state_dir),
    )
}

fn private_tmp_socket_path_with_key(euid: u32, state_key: &str) -> PathBuf {
    std::path::Path::new("/tmp")
        .join(format!("thegn-{euid}-{state_key}"))
        .join("daemon.sock")
}

#[cfg(unix)]
fn is_implicit_private_tmp_fallback(
    dcfg: &thegn_core::config::DaemonConfig,
    socket: &std::path::Path,
    predictable: &std::path::Path,
) -> bool {
    dcfg.socket.is_empty() && socket == predictable
}

#[cfg(unix)]
fn relocated_private_tmp(
    predictable: &std::path::Path,
    euid: u32,
    state_key: &str,
    locator: Option<&str>,
    probe: &dyn Fn(&std::path::Path) -> Option<DirMeta>,
) -> PathBuf {
    let Some(parent) = predictable.parent() else {
        return predictable.to_path_buf();
    };
    let Some(tmp_root) = parent.parent() else {
        return predictable.to_path_buf();
    };
    if probe(parent).is_none_or(|meta| {
        meta.is_dir && !meta.is_symlink && meta.owned && meta.mode & 0o777 == 0o700
    }) {
        return predictable.to_path_buf();
    }
    if let Some(name) = locator.filter(|name| fallback_name_ok(name, euid, state_key)) {
        let relocated = tmp_root.join(name);
        if probe(&relocated).is_some_and(|meta| {
            meta.is_dir && !meta.is_symlink && meta.owned && meta.mode & 0o777 == 0o700
        }) {
            return relocated.join("daemon.sock");
        }
    }
    predictable.to_path_buf()
}

#[cfg(unix)]
fn fallback_name_ok(name: &str, euid: u32, state_key: &str) -> bool {
    let prefix = format!("thegn-{euid}-{state_key}-");
    let bytes = name.as_bytes();
    let prefix_bytes = prefix.as_bytes();
    bytes.starts_with(prefix_bytes)
        && bytes.len() == prefix_bytes.len() + 32
        && bytes[prefix_bytes.len()..]
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
}

/// True for a private control-runtime dir name of ANOTHER state key of this
/// user: `thegn-<euid>-<32 hex key>-<32 hex suffix>`, key != `own_key`.
#[cfg(unix)]
fn fallback_name_other_key(name: &str, euid: u32, own_key: &str) -> bool {
    let prefix = format!("thegn-{euid}-");
    let Some(rest) = name.strip_prefix(prefix.as_str()) else {
        return false;
    };
    let bytes = rest.as_bytes();
    let is_hex = |part: &[u8]| {
        part.iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
    };
    bytes.len() == 32 + 1 + 32
        && bytes[32] == b'-'
        && is_hex(&bytes[..32])
        && is_hex(&bytes[33..])
        && rest.get(..32) != Some(own_key)
}

#[cfg(unix)]
fn read_tmp_fallback_locator_at(path: &std::path::Path) -> Option<String> {
    use std::io::Read as _;

    let mut file = thegn_core::fsperm::open_regular_file_nofollow(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !thegn_core::fsperm::owned_by_current_user(&metadata)
        || thegn_core::fsperm::mode_bits_from_metadata(&metadata) != Some(0o600)
    {
        return None;
    }
    let mut bytes = Vec::new();
    std::io::Read::take(&mut file, 129)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > 128 {
        return None;
    }
    let mut value = String::from_utf8(bytes).ok()?;
    if value.ends_with('\n') {
        value.pop();
    }
    Some(value)
}

#[cfg(unix)]
fn live_dir_meta(path: &std::path::Path) -> Option<DirMeta> {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let metadata = if path == std::path::Path::new("/tmp") {
        std::fs::metadata(path).ok()?
    } else {
        std::fs::symlink_metadata(path).ok()?
    };
    Some(DirMeta {
        is_dir: metadata.is_dir(),
        is_symlink: metadata.file_type().is_symlink(),
        owned: metadata.uid() == effective_uid(),
        mode: metadata.permissions().mode(),
    })
}

#[cfg(unix)]
fn private_tmp_socket_resolved(
    state_dir: &std::path::Path,
    euid: u32,
    state_key: &str,
    predictable: &std::path::Path,
) -> PathBuf {
    private_tmp_socket_resolved_with(
        euid,
        state_key,
        predictable,
        || read_tmp_fallback_locator_at(&state_dir.join("run").join("tmp-fallback-dir")),
        &live_dir_meta,
    )
}

#[cfg(unix)]
fn private_tmp_socket_resolved_with(
    euid: u32,
    state_key: &str,
    predictable: &std::path::Path,
    read_locator: impl FnOnce() -> Option<String>,
    probe: &dyn Fn(&std::path::Path) -> Option<DirMeta>,
) -> PathBuf {
    let Some(parent) = predictable.parent() else {
        return predictable.to_path_buf();
    };
    if probe(parent).is_none_or(|meta| {
        meta.is_dir && !meta.is_symlink && meta.owned && meta.mode & 0o777 == 0o700
    }) {
        return predictable.to_path_buf();
    }
    let locator = read_locator();
    relocated_private_tmp(predictable, euid, state_key, locator.as_deref(), probe)
}

#[cfg(unix)]
/// The client stops waiting for a spawned daemon after this, so a longer
/// allocation-lock wait only leaves a wedged daemon behind.
const ALLOC_LOCK_WAIT: std::time::Duration = client::SPAWN_WAIT_DEADLINE;

#[cfg(unix)]
fn allocate_private_tmp_fallback_in(
    tmp_root: &std::path::Path,
    state_dir: &std::path::Path,
    euid: u32,
) -> Result<PathBuf> {
    allocate_private_tmp_fallback_within(tmp_root, state_dir, euid, ALLOC_LOCK_WAIT)
}

#[cfg(unix)]
#[allow(deprecated)]
fn lock_allocation_file_within(
    lock: &std::fs::File,
    lock_path: &std::path::Path,
    wait: std::time::Duration,
) -> Result<()> {
    let deadline = std::time::Instant::now().checked_add(wait).ok_or_else(|| {
        anyhow::anyhow!(
            "daemon allocation lock wait is too large for {}",
            lock_path.display()
        )
    })?;
    let mut backoff = std::time::Duration::from_millis(5);
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(error).with_context(|| {
                    format!("lock daemon allocation file {}", lock_path.display())
                });
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                let now = std::time::Instant::now();
                if now >= deadline {
                    anyhow::bail!(
                        "daemon allocation lock {} is held by another thegn process (waited {:?}); stop the stuck daemon or retry",
                        lock_path.display(),
                        wait
                    );
                }
                std::thread::sleep(backoff.min(deadline.saturating_duration_since(now)));
                backoff = (backoff * 2).min(std::time::Duration::from_millis(50));
            }
        }
    }
}

#[cfg(unix)]
fn tmp_fallback_socket_live(socket: &std::path::Path) -> bool {
    fallback_socket_probe_result_is_live(connect_unix_socket_with_timeout(
        socket,
        std::time::Duration::from_millis(50),
    ))
}

#[cfg(unix)]
fn fallback_socket_probe_result_is_live(result: std::io::Result<()>) -> bool {
    match result {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => legacy_socket_decision(true, Some(error.kind())) == LegacySocketState::Live,
    }
}

/// Connect to a candidate socket without letting stale-runtime reclamation
/// hold the state allocation lock behind a full listener backlog.
#[cfg(unix)]
fn connect_unix_socket_with_timeout(
    path: &std::path::Path,
    timeout: std::time::Duration,
) -> std::io::Result<()> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;

    let path_bytes = path.as_os_str().as_bytes();
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if path_bytes.is_empty()
        || path_bytes.len() >= address.sun_path.len()
        || path_bytes.contains(&0)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Unix socket path does not fit sockaddr_un",
        ));
    }
    for (slot, byte) in address.sun_path.iter_mut().zip(path_bytes) {
        *slot = *byte as libc::c_char;
    }
    let address_start = &address as *const libc::sockaddr_un as usize;
    let path_start = address.sun_path.as_ptr() as usize;
    let address_len = path_start - address_start + path_bytes.len() + 1;
    let family_start = &address.sun_family as *const libc::sa_family_t as usize;
    if family_start > address_start {
        // BSD sockaddr_un variants store sun_len in the first byte.
        unsafe { (address_start as *mut u8).write(address_len as u8) };
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;

    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    let descriptor_flags = unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_GETFD) };
    if descriptor_flags < 0
        || unsafe {
            libc::fcntl(
                socket.as_raw_fd(),
                libc::F_SETFD,
                descriptor_flags | libc::FD_CLOEXEC,
            )
        } < 0
    {
        return Err(std::io::Error::last_os_error());
    }
    let flags = unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_GETFL) };
    if flags < 0
        || unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
    {
        return Err(std::io::Error::last_os_error());
    }

    let connected = unsafe {
        libc::connect(
            socket.as_raw_fd(),
            &address as *const libc::sockaddr_un as *const libc::sockaddr,
            address_len as libc::socklen_t,
        )
    };
    if connected == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    let pending = error.raw_os_error().is_some_and(|code| {
        code == libc::EINPROGRESS || code == libc::EAGAIN || code == libc::EWOULDBLOCK
    });
    if !pending {
        return Err(error);
    }

    let deadline = std::time::Instant::now() + timeout;
    let mut poll_fd = libc::pollfd {
        fd: socket.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out probing Unix socket",
            ));
        }
        let timeout_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        let ready = unsafe { libc::poll(&mut poll_fd, 1, timeout_ms) };
        if ready == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out probing Unix socket",
            ));
        }
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        let mut socket_error: libc::c_int = 0;
        let mut error_len = std::mem::size_of_val(&socket_error) as libc::socklen_t;
        let result = unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                &mut socket_error as *mut libc::c_int as *mut libc::c_void,
                &mut error_len,
            )
        };
        if result < 0 {
            return Err(std::io::Error::last_os_error());
        }
        return if socket_error == 0 {
            Ok(())
        } else {
            Err(std::io::Error::from_raw_os_error(socket_error))
        };
    }
}

/// Idle floor before a dir of another state key may be reclaimed: protects a
/// state that is mid-allocation or mid-start under ITS OWN allocation lock,
/// which this process does not hold.
#[cfg(unix)]
const FOREIGN_RECLAIM_MIN_IDLE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
/// Cap on foreign dirs examined per allocation: bounds how long this process holds
/// its own allocation lock probing sockets.
#[cfg(unix)]
const FOREIGN_RECLAIM_MAX_EXAMINED: usize = 64;

/// Which private control-runtime dirs a reclaim pass may consider.
#[cfg(unix)]
enum ReclaimScope<'a> {
    OwnKey {
        state_key: &'a str,
        keep: Option<&'a str>,
    },
    OtherKeys {
        own_key: &'a str,
        min_idle: std::time::Duration,
        max_examined: usize,
    },
}

#[cfg(unix)]
fn reclaim_stale_tmp_fallback_siblings(
    tmp_root: &std::path::Path,
    euid: u32,
    state_key: &str,
    keep: Option<&str>,
    socket_live: &dyn Fn(&std::path::Path) -> bool,
) -> usize {
    reclaim_stale_tmp_fallback_dirs(
        tmp_root,
        euid,
        &ReclaimScope::OwnKey { state_key, keep },
        socket_live,
    )
}

#[cfg(unix)]
fn reclaim_stale_tmp_fallback_dirs(
    tmp_root: &std::path::Path,
    euid: u32,
    scope: &ReclaimScope<'_>,
    socket_live: &dyn Fn(&std::path::Path) -> bool,
) -> usize {
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};

    let entries = match std::fs::read_dir(tmp_root) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::debug!(target: "thegn::daemon", path = %tmp_root.display(), %error, "could not list private control-runtime siblings");
            return 0;
        }
    };
    let mut removed = 0;
    let mut examined = 0_usize;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::debug!(target: "thegn::daemon", %error, "could not inspect private control-runtime sibling");
                continue;
            }
        };
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let candidate = match scope {
            ReclaimScope::OwnKey { state_key, keep } => {
                fallback_name_ok(&name, euid, state_key) && Some(name.as_str()) != *keep
            }
            ReclaimScope::OtherKeys { own_key, .. } => {
                fallback_name_other_key(&name, euid, own_key)
            }
        };
        if !candidate {
            continue;
        }
        if let ReclaimScope::OtherKeys { max_examined, .. } = scope {
            if examined >= *max_examined {
                break;
            }
            examined += 1;
        }
        let dir = entry.path();
        if !live_dir_meta(&dir).is_some_and(|meta| {
            meta.is_dir && !meta.is_symlink && meta.owned && meta.mode & 0o777 == 0o700
        }) {
            tracing::debug!(target: "thegn::daemon", path = %dir.display(), "keeping unverified private control-runtime sibling");
            continue;
        }
        if let ReclaimScope::OtherKeys { min_idle, .. } = scope {
            // Newest of the dir and its socket mtime; any error keeps the dir.
            let mtime = |path: &std::path::Path| {
                std::fs::symlink_metadata(path).and_then(|meta| meta.modified())
            };
            let newest = match mtime(&dir) {
                Ok(dir_time) => match mtime(&dir.join("daemon.sock")) {
                    Ok(sock_time) => Ok(dir_time.max(sock_time)),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(dir_time),
                    Err(error) => Err(error),
                },
                Err(error) => Err(error),
            };
            let newest = match newest {
                Ok(time) => time,
                Err(error) => {
                    tracing::debug!(target: "thegn::daemon", path = %dir.display(), %error, "could not age private control-runtime dir of another state");
                    continue;
                }
            };
            let idle = std::time::SystemTime::now()
                .duration_since(newest)
                .unwrap_or(std::time::Duration::ZERO);
            if idle < *min_idle {
                tracing::debug!(target: "thegn::daemon", path = %dir.display(), "keeping recently active private control-runtime dir of another state");
                continue;
            }
        }

        let contents = match std::fs::read_dir(&dir) {
            Ok(contents) => contents,
            Err(error) => {
                tracing::debug!(target: "thegn::daemon", path = %dir.display(), %error, "could not inspect private control-runtime sibling");
                continue;
            }
        };
        let mut socket_path = None;
        let mut socket_identity = None;
        let mut lock_path = None;
        let mut safe = true;
        for child in contents {
            let child = match child {
                Ok(child) => child,
                Err(error) => {
                    tracing::debug!(target: "thegn::daemon", path = %dir.display(), %error, "could not inspect private control-runtime entry");
                    safe = false;
                    break;
                }
            };
            let child_name = child.file_name();
            let child_path = child.path();
            let socket_name = std::ffi::OsStr::new("daemon.sock");
            let lock_name = std::ffi::OsStr::new("daemon.sock.lock");
            let metadata = match std::fs::symlink_metadata(&child_path) {
                Ok(metadata) => metadata,
                Err(error) => {
                    tracing::debug!(target: "thegn::daemon", path = %child_path.display(), %error, "could not inspect private control-runtime entry");
                    safe = false;
                    break;
                }
            };
            if child_name == socket_name
                && metadata.file_type().is_socket()
                && socket_path.is_none()
            {
                socket_identity = Some((metadata.dev(), metadata.ino()));
                socket_path = Some(child_path);
                continue;
            }
            if child_name == lock_name
                && metadata.is_file()
                && !metadata.file_type().is_symlink()
                && metadata.nlink() == 1
                && thegn_core::fsperm::owned_by_current_user(&metadata)
                && lock_path.replace(child_path).is_none()
            {
                continue;
            }
            safe = false;
            break;
        }
        if !safe {
            tracing::debug!(target: "thegn::daemon", path = %dir.display(), "keeping private control-runtime sibling with unverified contents");
            continue;
        }
        let socket = dir.join("daemon.sock");
        if socket_live(&socket) {
            tracing::debug!(target: "thegn::daemon", path = %dir.display(), "keeping live private control-runtime sibling");
            continue;
        }

        let (lock, lock_identity) = match lock_path.as_ref() {
            Some(path) => {
                let file = match thegn_core::fsperm::open_regular_file_nofollow(path) {
                    Ok(file) => file,
                    Err(error) => {
                        tracing::debug!(target: "thegn::daemon", path = %path.display(), %error, "keeping private control-runtime sibling with an unopenable lock");
                        continue;
                    }
                };
                let metadata = match file.metadata() {
                    Ok(metadata) => metadata,
                    Err(error) => {
                        tracing::debug!(target: "thegn::daemon", path = %path.display(), %error, "keeping private control-runtime sibling with an unreadable lock");
                        continue;
                    }
                };
                if !metadata.is_file()
                    || metadata.nlink() != 1
                    || !thegn_core::fsperm::owned_by_current_user(&metadata)
                {
                    tracing::debug!(target: "thegn::daemon", path = %path.display(), "keeping private control-runtime sibling with an unowned lock");
                    continue;
                }
                let identity = (metadata.dev(), metadata.ino());
                match file.try_lock() {
                    Ok(()) => (Some(file), Some(identity)),
                    Err(error) => {
                        tracing::debug!(target: "thegn::daemon", path = %path.display(), %error, "keeping private control-runtime sibling with a held lock");
                        continue;
                    }
                }
            }
            None => (None, None),
        };

        if let Some(path) = socket_path.as_ref() {
            match std::fs::symlink_metadata(path) {
                Ok(metadata)
                    if metadata.file_type().is_socket()
                        && Some((metadata.dev(), metadata.ino())) == socket_identity
                        && !socket_live(path) =>
                {
                    if let Err(error) = std::fs::remove_file(path) {
                        tracing::debug!(target: "thegn::daemon", path = %path.display(), %error, "could not remove stale private control socket");
                        continue;
                    }
                }
                _ => {
                    tracing::debug!(target: "thegn::daemon", path = %path.display(), "keeping changed private control socket entry");
                    continue;
                }
            }
        }
        if let Some(path) = lock_path.as_ref() {
            match std::fs::symlink_metadata(path) {
                Ok(metadata)
                    if metadata.is_file()
                        && !metadata.file_type().is_symlink()
                        && metadata.nlink() == 1
                        && thegn_core::fsperm::owned_by_current_user(&metadata)
                        && Some((metadata.dev(), metadata.ino())) == lock_identity =>
                {
                    if let Err(error) = std::fs::remove_file(path) {
                        tracing::debug!(target: "thegn::daemon", path = %path.display(), %error, "could not remove stale private control lock");
                        continue;
                    }
                }
                _ => {
                    tracing::debug!(target: "thegn::daemon", path = %path.display(), "keeping changed private control lock entry");
                    continue;
                }
            }
        }
        match std::fs::remove_dir(&dir) {
            Ok(()) => {
                removed += 1;
                tracing::debug!(target: "thegn::daemon", path = %dir.display(), "reclaimed dead private control-runtime sibling");
            }
            Err(error) => {
                tracing::debug!(target: "thegn::daemon", path = %dir.display(), %error, "could not remove private control-runtime sibling");
            }
        }
        drop(lock);
    }
    removed
}

#[cfg(unix)]
fn allocate_private_tmp_fallback_within(
    tmp_root: &std::path::Path,
    state_dir: &std::path::Path,
    euid: u32,
    wait: std::time::Duration,
) -> Result<PathBuf> {
    allocate_private_tmp_fallback_within_using_suffixes(tmp_root, state_dir, euid, wait, || {
        let mut random = [0_u8; 16];
        getrandom::fill(&mut random).with_context(|| {
            format!(
                "draw random private control-runtime suffix under {}",
                tmp_root.display()
            )
        })?;
        Ok(random)
    })
}

#[cfg(unix)]
fn allocate_private_tmp_fallback_within_using_suffixes(
    tmp_root: &std::path::Path,
    state_dir: &std::path::Path,
    euid: u32,
    wait: std::time::Duration,
    mut next_suffix: impl FnMut() -> Result<[u8; 16]>,
) -> Result<PathBuf> {
    let _run =
        thegn_core::fsperm::ensure_private_dir_beneath(state_dir, std::path::Path::new("run"))
            .with_context(|| {
                format!(
                    "create or verify private locator directory under {}",
                    state_dir.display()
                )
            })?;
    let run_dir = state_dir.join("run");
    let locator = run_dir.join("tmp-fallback-dir");
    let lock_path = run_dir.join("daemon-alloc.lock");
    let lock = match thegn_core::fsperm::create_owner_only_exclusive(&lock_path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let file =
                thegn_core::fsperm::open_regular_file_nofollow(&lock_path).with_context(|| {
                    format!(
                        "open private daemon allocation lock {}",
                        lock_path.display()
                    )
                })?;
            let metadata = file.metadata().with_context(|| {
                format!("inspect daemon allocation lock {}", lock_path.display())
            })?;
            if !thegn_core::fsperm::owned_by_current_user(&metadata)
                || thegn_core::fsperm::mode_bits_from_metadata(&metadata) != Some(0o600)
            {
                anyhow::bail!(
                    "daemon allocation lock {} is not an owner-only regular file",
                    lock_path.display()
                );
            }
            file
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("create daemon allocation lock {}", lock_path.display()));
        }
    };
    lock_allocation_file_within(&lock, &lock_path, wait)?;

    let state_key = thegn_core::config_daemon::state_endpoint_key(state_dir);
    let current = read_tmp_fallback_locator_at(&locator);
    let keep = current
        .as_deref()
        .filter(|name| fallback_name_ok(name, euid, &state_key));
    reclaim_stale_tmp_fallback_siblings(
        tmp_root,
        euid,
        &state_key,
        keep,
        &tmp_fallback_socket_live,
    );
    reclaim_stale_tmp_fallback_dirs(
        tmp_root,
        euid,
        &ReclaimScope::OtherKeys {
            own_key: &state_key,
            min_idle: FOREIGN_RECLAIM_MIN_IDLE,
            max_examined: FOREIGN_RECLAIM_MAX_EXAMINED,
        },
        &tmp_fallback_socket_live,
    );
    if let Some(name) = current {
        let candidate = tmp_root.join(&name);
        if fallback_name_ok(&name, euid, &state_key)
            && live_dir_meta(&candidate).is_some_and(|meta| {
                meta.is_dir && !meta.is_symlink && meta.owned && meta.mode & 0o777 == 0o700
            })
        {
            return Ok(candidate.join("daemon.sock"));
        }
    }
    if std::fs::symlink_metadata(&locator).is_ok() {
        match std::fs::remove_file(&locator) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "remove stale private control-runtime locator {}",
                        locator.display()
                    )
                });
            }
        }
    }

    let mut allocated = None;
    for attempt in 0..2 {
        let random = next_suffix()?;
        let suffix = random
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let name = format!("thegn-{euid}-{state_key}-{suffix}");
        let dir = tmp_root.join(&name);
        match std::fs::create_dir(&dir) {
            Ok(()) => {
                if let Err(error) = thegn_core::fsperm::restrict_dir_to_owner(&dir) {
                    if let Err(cleanup) = std::fs::remove_dir(&dir) {
                        tracing::debug!(target: "thegn::daemon", path = %dir.display(), %cleanup, "failed to remove unverified private control-runtime directory");
                    }
                    return Err(error).with_context(|| {
                        format!(
                            "restrict private control-runtime directory {}",
                            dir.display()
                        )
                    });
                }
                if !live_dir_meta(&dir).is_some_and(|meta| {
                    meta.is_dir && !meta.is_symlink && meta.owned && meta.mode & 0o777 == 0o700
                }) {
                    if let Err(error) = std::fs::remove_dir(&dir) {
                        tracing::debug!(target: "thegn::daemon", path = %dir.display(), %error, "failed to remove unverified private control-runtime directory");
                    }
                    anyhow::bail!(
                        "verify private control-runtime directory {} after chmod",
                        dir.display()
                    );
                }
                allocated = Some((name, dir));
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && attempt == 0 => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("create private control-runtime directory {}", dir.display())
                });
            }
        }
    }
    let Some((name, dir)) = allocated else {
        anyhow::bail!(
            "create private control-runtime directory under {}: random-name collision after retry",
            tmp_root.display()
        );
    };

    let mut random = [0_u8; 16];
    if let Err(error) = getrandom::fill(&mut random) {
        if let Err(cleanup) = std::fs::remove_dir(&dir) {
            tracing::debug!(target: "thegn::daemon", path = %dir.display(), %cleanup, "failed to remove unpublished private control-runtime directory");
        }
        return Err(error).with_context(|| {
            format!(
                "draw private locator temporary suffix under {}",
                run_dir.display()
            )
        });
    }
    let temp_locator = run_dir.join(format!(
        "tmp-fallback-dir-{}.tmp",
        random
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    ));
    let publication = (|| -> std::io::Result<()> {
        let mut file = thegn_core::fsperm::create_owner_only_exclusive(&temp_locator)?;
        std::io::Write::write_all(&mut file, format!("{name}\n").as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temp_locator, &locator)
    })();
    match publication {
        Ok(()) => {
            if let Err(error) = std::fs::remove_file(&temp_locator) {
                tracing::debug!(target: "thegn::daemon", path = %temp_locator.display(), %error, "failed to remove temporary private control-runtime locator");
            }
            Ok(dir.join("daemon.sock"))
        }
        Err(error) => {
            if let Err(cleanup) = std::fs::remove_file(&temp_locator)
                && cleanup.kind() != std::io::ErrorKind::NotFound
            {
                tracing::debug!(target: "thegn::daemon", path = %temp_locator.display(), %cleanup, "failed to remove temporary private control-runtime locator");
            }
            if let Err(cleanup) = std::fs::remove_dir(&dir) {
                tracing::debug!(target: "thegn::daemon", path = %dir.display(), %cleanup, "failed to remove unpublished private control-runtime directory");
            }
            Err(error).with_context(|| {
                format!(
                    "publish private control-runtime locator {}",
                    locator.display()
                )
            })
        }
    }
}

#[cfg(unix)]
fn allocate_private_tmp_fallback(state_dir: &std::path::Path, euid: u32) -> Result<PathBuf> {
    allocate_private_tmp_fallback_in(std::path::Path::new("/tmp"), state_dir, euid)
}

fn socket_path_for(
    dcfg: &thegn_core::config::DaemonConfig,
    runtime_dir: Option<&str>,
    state_dir: &std::path::Path,
    euid: u32,
    private_runtime_dir: Option<PathBuf>,
) -> PathBuf {
    let natural = dcfg.socket_path(runtime_dir, state_dir);
    // An explicit `[daemon] socket` is the user's word — never relocate it.
    // (They may be pointing two thegns at one daemon deliberately.)
    if !dcfg.socket.is_empty() {
        return natural;
    }
    let natural = if runtime_dir.is_none_or(str::is_empty) {
        match private_runtime_dir {
            Some(private) => thegn_core::config_daemon::short_socket_path(&private, state_dir),
            None => private_tmp_socket_path(state_dir, euid),
        }
    } else {
        natural
    };
    let max = thegn_core::config_daemon::max_socket_path_len(cfg!(target_os = "linux"));
    thegn_core::config_daemon::resolve_socket_path(
        natural,
        short_runtime_dir().as_deref(),
        max,
        cfg!(windows),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LegacySocketState {
    Absent,
    Stale,
    Live,
}

#[cfg(unix)]
const LEGACY_CONNECT_DEADLINE: std::time::Duration = std::time::Duration::from_millis(250);

#[cfg(unix)]
static LEGACY_CONNECT_IN_FLIGHT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(unix)]
fn legacy_connect_error(path: &std::path::Path) -> Option<std::io::ErrorKind> {
    use std::sync::mpsc;
    if LEGACY_CONNECT_IN_FLIGHT
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .is_err()
    {
        return Some(std::io::ErrorKind::TimedOut);
    }
    let path = path.to_path_buf();
    let (tx, rx) = mpsc::sync_channel(1);
    let spawned = thegn_core::thread_name::try_spawn_named("thegn-legacy", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
        let result = std::os::unix::net::UnixStream::connect(path).map(|_| ());
        let result = result.map_err(|error| error.kind());
        // The receiver may have reached its deadline before this probe finished.
        let _send_result = tx.send(result);
        LEGACY_CONNECT_IN_FLIGHT.store(false, std::sync::atomic::Ordering::Release);
    });
    if spawned.is_err() {
        LEGACY_CONNECT_IN_FLIGHT.store(false, std::sync::atomic::Ordering::Release);
        return Some(std::io::ErrorKind::Other);
    }
    match rx.recv_timeout(LEGACY_CONNECT_DEADLINE) {
        Ok(Ok(())) => None,
        Ok(Err(kind)) => Some(kind),
        Err(mpsc::RecvTimeoutError::Timeout) => Some(std::io::ErrorKind::TimedOut),
        Err(mpsc::RecvTimeoutError::Disconnected) => Some(std::io::ErrorKind::Other),
    }
}

pub(crate) fn legacy_socket_decision(
    exists: bool,
    error: Option<std::io::ErrorKind>,
) -> LegacySocketState {
    if !exists {
        LegacySocketState::Absent
    } else {
        match error {
            None => LegacySocketState::Live,
            Some(std::io::ErrorKind::ConnectionRefused) => LegacySocketState::Stale,
            Some(_) => LegacySocketState::Live,
        }
    }
}

#[cfg(unix)]
fn legacy_runtime_socket_should_remove(
    exists: bool,
    is_socket: bool,
    error: Option<std::io::ErrorKind>,
) -> bool {
    exists && is_socket && legacy_socket_decision(exists, error) == LegacySocketState::Stale
}

pub(crate) fn legacy_socket_state() -> LegacySocketState {
    let legacy = thegn_core::config_daemon::legacy_socket_path(
        &thegn_core::util::xdg_state_home().join("thegn"),
    );
    let exists = std::fs::symlink_metadata(&legacy).is_ok();
    #[cfg(unix)]
    let connect_error = legacy_connect_error(&legacy);
    #[cfg(not(unix))]
    let connect_error = Some(std::io::ErrorKind::Other);
    legacy_socket_decision(exists, connect_error)
}

#[cfg(unix)]
fn validate_private_fallback_parent(socket: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let Some(parent) = socket.parent() else {
        anyhow::bail!("private fallback socket has no parent directory");
    };
    match std::fs::symlink_metadata(parent) {
        Ok(metadata)
            if metadata.is_dir()
                && !metadata.file_type().is_symlink()
                && metadata.uid() == effective_uid()
                && metadata.permissions().mode() & 0o777 == 0o700 =>
        {
            Ok(())
        }
        Ok(_) => anyhow::bail!(
            "private fallback directory {} already exists with the wrong owner or mode; move it aside before starting the daemon",
            parent.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error)
            .with_context(|| format!("inspect private fallback directory {}", parent.display())),
    }
}

pub(crate) fn reconcile_legacy_socket(_dcfg: &thegn_core::config::DaemonConfig) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt as _;
        // The shared runtime endpoint belongs to no single state scope. Clean
        // it independently so state-dir legacy handling cannot skip it.
        reconcile_legacy_runtime_socket();
        let legacy = thegn_core::config_daemon::legacy_socket_path(
            &thegn_core::util::xdg_state_home().join("thegn"),
        );
        if (!_dcfg.socket.is_empty() && socket_path(_dcfg) == legacy)
            || legacy_socket_state() != LegacySocketState::Stale
        {
            return;
        }
        match std::fs::symlink_metadata(&legacy) {
            Ok(md) if md.file_type().is_socket() => {
                if let Err(error) = std::fs::remove_file(&legacy) {
                    tracing::warn!(path = %legacy.display(), %error, "could not remove stale legacy daemon socket");
                }
            }
            Ok(_) => {
                tracing::warn!(path = %legacy.display(), "legacy daemon endpoint is not a socket; leaving it untouched")
            }
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                tracing::warn!(path = %legacy.display(), %error, "could not inspect legacy daemon endpoint");
            }
            Err(_) => {}
        }
    }
}

#[cfg(unix)]
fn reconcile_legacy_runtime_socket() {
    use std::os::unix::fs::FileTypeExt as _;
    // A live socket may belong to another scope, so only remove it when a
    // connect proves that it is stale; this cleanup never blocks this daemon.
    if let Some(runtime_legacy) = thegn_core::config_daemon::legacy_runtime_socket_path(
        std::env::var("XDG_RUNTIME_DIR").ok().as_deref(),
    ) {
        let metadata = std::fs::symlink_metadata(&runtime_legacy);
        let exists = metadata.is_ok();
        let is_socket = metadata.as_ref().is_ok_and(|md| md.file_type().is_socket());
        let connect_error = if is_socket {
            legacy_connect_error(&runtime_legacy)
        } else {
            None
        };
        if legacy_runtime_socket_should_remove(exists, is_socket, connect_error) {
            if let Err(error) = std::fs::remove_file(&runtime_legacy) {
                tracing::warn!(path = %runtime_legacy.display(), %error, "could not remove stale legacy runtime daemon socket");
            }
        } else if exists && !is_socket {
            tracing::warn!(path = %runtime_legacy.display(), "legacy runtime daemon endpoint is not a socket; leaving it untouched");
        }
    }
}

/// A short, private directory to host the control socket when the natural path
/// would overflow `sun_path`.
///
/// This is the hole in the fallback chain that made macOS fragile: Linux has
/// `$XDG_RUNTIME_DIR` (`/run/user/<uid>`, short and 0700 by spec), macOS has no
/// XDG runtime dir at all, so thegn fell back to the *state* dir — whose depth
/// is exactly what overflows. `$TMPDIR` on macOS is the OS-created per-user
/// `/var/folders/<…>/T` (mode 0700, owned by the login user), which is the
/// direct analogue.
///
/// Vetted, not trusted: `$TMPDIR` is attacker-settable in a hostile environment,
/// and the local control plane can grant same-EUID peers implicit admin
/// ([`thegn_core::config::ServeConfig::local_admin`]). A world-writable or
/// foreign-owned directory would still permit endpoint replacement or daemon
/// impersonation. Require a real directory, owned by us, with no group or other
/// access. Anything less ⇒ `None` ⇒ no relocation, and the caller degrades to
/// in-process panes instead.
fn short_runtime_dir() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mut candidates = Vec::new();
        let uid = unsafe { libc::geteuid() };
        if cfg!(target_os = "linux") {
            candidates.push(PathBuf::from(format!("/run/user/{uid}")));
        } else if let Some(tmpdir) = std::env::var_os("TMPDIR") {
            candidates.push(PathBuf::from(tmpdir));
        }
        candidates.into_iter().find(|dir| {
            let Ok(md) = std::fs::symlink_metadata(dir) else {
                return false;
            };
            md.is_dir()
                && !md.file_type().is_symlink()
                && md.uid() == uid
                && md.permissions().mode() & 0o777 == 0o700
        })
    }
    #[cfg(not(unix))]
    {
        // Windows endpoints are hashed pipe names — length is never a problem.
        None
    }
}

/// `thegn serve` options: expose the daemon to remote thin clients.
pub(crate) struct ServeOpts {
    /// TCP bind override (defaults to `[serve] bind`).
    pub bind: Option<String>,
    /// Skip minting + printing the startup pairing URL.
    pub no_pair_url: bool,
    /// Dedicated trusted CLI escape hatch for plaintext non-loopback serving.
    pub unsafe_allow_plaintext_non_loopback: bool,
    /// Trusted CLI override for the client-facing host.
    pub advertise_host: Option<String>,
    /// Trusted CLI override for the client-facing port.
    pub advertise_port: Option<u16>,
    /// Which Iroh control listener to start, if any.
    #[cfg(feature = "iroh")]
    pub iroh_listen: IrohListen,
}

#[cfg(feature = "iroh")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum IrohListen {
    #[default]
    Off,
    Direct,
    Relay,
}

#[cfg(feature = "iroh")]
impl IrohListen {
    pub(crate) fn from_flags(direct: bool, relay: bool) -> Self {
        if relay {
            Self::Relay
        } else if direct {
            Self::Direct
        } else {
            Self::Off
        }
    }
}

#[cfg(feature = "iroh")]
impl From<thegn_core::config_daemon::ServeIrohListen> for IrohListen {
    fn from(listen: thegn_core::config_daemon::ServeIrohListen) -> Self {
        match listen {
            thegn_core::config_daemon::ServeIrohListen::Off => Self::Off,
            thegn_core::config_daemon::ServeIrohListen::Direct => Self::Direct,
            thegn_core::config_daemon::ServeIrohListen::Relay => Self::Relay,
        }
    }
}

#[cfg(feature = "iroh")]
fn relay_policy_from_config(
    config: &thegn_core::config_daemon::ServeIrohConfig,
) -> Result<thegn_svc::control::iroh::RelayPolicy> {
    use thegn_core::config_daemon::ServeRelayMode;
    use thegn_svc::control::iroh::RelayPolicy;

    let diagnostics = config.diagnostics();
    anyhow::ensure!(
        diagnostics.errors.is_empty(),
        "{}",
        diagnostics.errors.join("; ")
    );
    match config.relay {
        ServeRelayMode::Off => Err(anyhow::anyhow!("thegn-refusal:iroh-relay-off").context(
            "thegn serve --iroh-relay needs a relay policy, but `serve.iroh.relay` is \"off\"; set `serve.iroh.relay` to \"custom\" (with `serve.iroh.relay_urls`) or \"n0\", or use `--iroh-direct` for direct-only",
        )),
        ServeRelayMode::Custom => {
            let urls = config
                .relay_urls
                .iter()
                .enumerate()
                .map(|(index, value)| {
                    anyhow::ensure!(
                        thegn_core::control_invite::is_valid_relay_url(value),
                        "serve.iroh.relay_urls[{index}] must be HTTPS without credentials, query, or fragment"
                    );
                    value
                        .parse::<iroh::RelayUrl>()
                        .with_context(|| format!("serve.iroh.relay_urls[{index}]"))
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(RelayPolicy::Custom(urls))
        }
        ServeRelayMode::N0 => Ok(RelayPolicy::N0),
    }
}

/// Serve the Iroh control listener until shutdown. If it stops before that, log
/// it and set `stopped`, which fails `/ready`. It is not rebound.
#[cfg(feature = "iroh")]
async fn run_iroh_listener(
    endpoint: iroh::Endpoint,
    state: thegn_svc::control::http::ControlState,
    stopped: Arc<std::sync::atomic::AtomicBool>,
) {
    let shutdown = state.shutdown.clone();
    tokio::select! {
        biased;
        () = shutdown.cancelled() => {}
        result = thegn_svc::control::iroh::serve(endpoint, state) => {
            if let Err(error) = result {
                stopped.store(true, std::sync::atomic::Ordering::Release);
                tracing::warn!(target: "thegn::daemon", error = %format!("{error:#}"), "Iroh control listener exited");
            }
        }
    }
}

/// The `/ready` daemon check: every control listener is up and the daemon
/// admits sessions.
fn daemon_check(
    shutting_down: bool,
    control_serving: bool,
    iroh_stopped: bool,
    accepting: bool,
) -> health::Check {
    if shutting_down {
        return health::Check::failed("serve is shutting down");
    }
    if !control_serving {
        return health::Check::failed("control listeners are still starting");
    }
    if iroh_stopped {
        return health::Check::failed("Iroh control listener stopped; restart serve");
    }
    if !accepting {
        return health::Check::failed("daemon is not accepting sessions");
    }
    health::Check::ready()
}

/// The `/ready` reason while no configured relay is connected. It names each
/// custom relay by host and port only: the health listener is unauthenticated,
/// and config validation already refuses URLs that carry credentials.
#[cfg(feature = "iroh")]
fn relay_not_connected_reason(policy: &thegn_svc::control::iroh::RelayPolicy) -> String {
    use thegn_svc::control::iroh::RelayPolicy;

    let relays = match policy {
        RelayPolicy::Custom(urls) => urls
            .iter()
            .map(|url| {
                format!(
                    "{}:{}",
                    url.host_str().unwrap_or("unknown"),
                    url.port_or_known_default().unwrap_or(443)
                )
            })
            .collect::<Vec<_>>()
            .join(", "),
        RelayPolicy::N0 => "n0 public relays".to_string(),
        RelayPolicy::Disabled => "relays disabled".to_string(),
    };
    format!("configured Iroh relay is not connected ({relays})")
}

fn registry_control_origin(
    transport: &thegn_core::config_daemon::ServeTransportPolicy,
    actual_bind_port: u16,
) -> String {
    transport.advertised_origin(actual_bind_port)
}

/// Invitation options printed with the server image's admin wrapper: enough to
/// drive the server from a desktop client, never `admin`.
#[cfg(feature = "iroh")]
const ADMIN_WRAPPER_INVITE_SUFFIX: &str =
    " --scope read,write,git,exec --label desktop --ttl-mins 10 --out /data/tmp/desktop.invite";

/// `THEGN_ADMIN_WRAPPER`: the server image's admin entrypoint, one command name
/// or path. Unset or blank means there is no wrapper.
#[cfg(feature = "iroh")]
fn admin_wrapper_from_env() -> Option<String> {
    std::env::var("THEGN_ADMIN_WRAPPER")
        .ok()
        .filter(|value| !value.trim().is_empty())
}

#[cfg(feature = "iroh")]
fn direct_invitation_command(
    executable: &std::path::Path,
    profile: &str,
    peer_id: &str,
    addresses: &[String],
    relay_urls: &[String],
    admin_wrapper: Option<&str>,
) -> String {
    let (program, suffix) = match admin_wrapper {
        Some(wrapper) => (shell_quote_arg(wrapper), ADMIN_WRAPPER_INVITE_SUFFIX),
        None => (
            format!(
                "THEGN_CHANNEL=dev {}",
                shell_quote_arg(&executable.display().to_string())
            ),
            " --scope read --out invite.json",
        ),
    };
    let mut command = format!(
        "{program} --profile {} pair direct new --endpoint-id {}",
        shell_quote_arg(profile),
        shell_quote_arg(peer_id)
    );
    for address in addresses {
        command.push_str(" --address ");
        command.push_str(&shell_quote_arg(address));
    }
    for relay_url in relay_urls {
        command.push_str(" --relay-url ");
        command.push_str(&shell_quote_arg(relay_url));
    }
    command.push_str(suffix);
    command
}

#[cfg(feature = "iroh")]
fn shell_quote_arg(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Print the peer id, addresses and invitation command of the Iroh listener.
#[cfg(feature = "iroh")]
fn announce_iroh_control(
    address: &iroh::EndpointAddr,
    policy: &thegn_svc::control::iroh::RelayPolicy,
) -> Result<()> {
    let addresses: Vec<String> = address.ip_addrs().map(ToString::to_string).collect();
    let relay_urls: Vec<String> = address.relay_urls().map(ToString::to_string).collect();
    if *policy == thegn_svc::control::iroh::RelayPolicy::Disabled {
        thegn_core::outln!("direct Iroh control peer: {}", address.id);
    } else {
        thegn_core::outln!("Iroh control peer: {} (relay mode)", address.id);
    }
    for address in &addresses {
        thegn_core::outln!("  direct address: {address}");
    }
    for relay_url in &relay_urls {
        thegn_core::outln!("  relay URL: {relay_url}");
    }
    if !addresses.is_empty() || !relay_urls.is_empty() {
        thegn_core::outln!(
            "create a protected direct invitation: {}",
            direct_invitation_command(
                &std::env::current_exe().context("resolve current CLI executable")?,
                &thegn_core::profile::name(),
                &address.id.to_string(),
                &addresses,
                &relay_urls,
                admin_wrapper_from_env().as_deref(),
            )
        );
    }
    Ok(())
}

/// Publish the live Iroh address so `pair phone` can use the running daemon.
#[cfg(feature = "iroh")]
fn publish_iroh_advert_for(
    db: &Arc<Mutex<thegn_core::db::Db>>,
    daemon_id: &str,
    scope: &str,
    address: &iroh::EndpointAddr,
) {
    let advert = iroh_advert::ServingIroh {
        daemon_id: daemon_id.to_owned(),
        endpoint_id: address.id.to_string(),
        addresses: address.ip_addrs().map(ToString::to_string).collect(),
        relay_urls: address.relay_urls().map(ToString::to_string).collect(),
    };
    let db = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Err(error) = iroh_advert::publish(&db, scope, &advert) {
        tracing::warn!(target: "thegn::daemon", %error, "could not publish the Iroh control endpoint; `thegn pair phone` will need --endpoint-id");
    }
}

/// `[lead] token_ttl_secs` for a listener's sliding Lead-token refresh; `0`
/// (no slide) without a configured Lead.
fn lead_token_ttl_secs(cfg: &Config) -> u64 {
    cfg.lead.as_ref().map_or(0, |lead| lead.token_ttl_secs)
}

fn device_token_secs(cfg: &Config) -> (u64, u64) {
    (
        u64::from(cfg.serve.device_token_idle_days) * 86_400,
        u64::from(cfg.serve.device_token_max_days) * 86_400,
    )
}

/// Environment variable the server image uses to supply its packaged browser
/// bundle as a fallback: it applies only when `serve.browser_bundle_dir` is
/// empty, so configuration (including the `off` disable value) always wins.
const PACKAGED_BROWSER_BUNDLE_ENV: &str = "THEGN_SERVE_PACKAGED_BROWSER_BUNDLE_DIR";

/// Pick the browser bundle directory: an explicit `serve.browser_bundle_dir`
/// wins, `off` disables serving, and an empty value falls back to the packaged
/// bundle (if any). Whichever path is selected must exist as a directory.
fn configured_browser_bundle_dir(
    configured: &str,
    packaged: Option<&str>,
) -> Result<Option<PathBuf>> {
    let selected = match configured.trim() {
        "" => match packaged.filter(|path| !path.trim().is_empty()) {
            Some(path) => path,
            None => return Ok(None),
        },
        value if value.eq_ignore_ascii_case("off") => return Ok(None),
        _ => configured,
    };
    let path = std::fs::canonicalize(selected)
        .with_context(|| format!("serve.browser_bundle_dir cannot be opened: {selected}"))
        .map_err(|error| error.context("thegn-refusal:browser-bundle-open"))?;
    let metadata = std::fs::metadata(&path)
        .with_context(|| format!("inspect serve.browser_bundle_dir: {}", path.display()))?;
    if !metadata.is_dir() {
        return Err(anyhow::anyhow!(
            "serve.browser_bundle_dir must name an existing directory: {}",
            path.display()
        )
        .context("thegn-refusal:browser-bundle-not-directory"));
    }
    Ok(Some(path))
}

fn with_browser_bundle(app: axum::Router, bundle: Option<PathBuf>) -> axum::Router {
    match bundle {
        Some(dir) => {
            app.fallback_service(tower::service_fn(move |request: axum::extract::Request| {
                let dir = dir.clone();
                async move {
                    use tower::ServiceExt as _;

                    tower_http::services::ServeDir::new(dir)
                        .oneshot(request)
                        .await
                        .map(|response| response.map(axum::body::Body::new))
                }
            }))
        }
        None => app,
    }
}

#[cfg(feature = "iroh")]
fn direct_control_secret() -> Result<[u8; 32]> {
    const ACCOUNT: &str = "iroh-control-node";
    let decode = |value: &str| -> Option<[u8; 32]> {
        let value = value.trim().as_bytes();
        if value.len() != 64 || !value.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        let mut bytes = [0; 32];
        for (index, byte) in bytes.iter_mut().enumerate() {
            let pair = std::str::from_utf8(&value[index * 2..index * 2 + 2]).ok()?;
            *byte = u8::from_str_radix(pair, 16).ok()?;
        }
        Some(bytes)
    };
    if let Some(existing) = crate::secret::resolve_stored(ACCOUNT) {
        return decode(&existing).context("stored direct Iroh control identity is malformed");
    }
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).context("generate direct Iroh control identity")?;
    let encoded: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let secret_ref = crate::secret::store(ACCOUNT, &encoded)
        .context("persist direct Iroh control identity in keyring or owner-only secret file")?;
    crate::secret::resolve(&secret_ref)
        .as_deref()
        .and_then(decode)
        .context("verify persisted direct Iroh control identity")
}

/// Entry point for the hidden `thegn daemon` subcommand: builds the runtime
/// and serves until shutdown. Exits 0 immediately if another daemon already
/// owns the socket.
pub(crate) fn run_blocking(cfg: &Config, socket_override: Option<PathBuf>) -> Result<()> {
    let rt = daemon_runtime()?;
    let result = rt.block_on(run(cfg, socket_override, None));
    rt.shutdown_timeout(std::time::Duration::from_secs(1));
    result
}

/// Entry point for `thegn serve` (foreground): the daemon runtime + a TCP
/// listener (HTTP/WS, bearer-token auth) + a printed pairing URL.
pub(crate) fn serve_blocking(cfg: &Config, opts: ServeOpts) -> Result<()> {
    let rt = daemon_runtime()?;
    let result = rt.block_on(run(cfg, None, Some(opts)));
    rt.shutdown_timeout(std::time::Duration::from_secs(1));
    result
}

fn validate_startup_socket_path(
    socket_override: Option<&std::path::Path>,
    daemon: &thegn_core::config::DaemonConfig,
) -> Result<PathBuf> {
    let socket = socket_override
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| socket_path(daemon));
    thegn_svc::ipc::validate_control_socket_path(&socket)?;
    Ok(socket)
}

fn daemon_runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(DAEMON_RUNTIME_WORKERS)
        .max_blocking_threads(DAEMON_RUNTIME_BLOCKING_THREADS)
        .enable_all()
        .build()
        .context("daemon runtime")
}

async fn run(
    cfg: &Config,
    socket_override: Option<PathBuf>,
    serve: Option<ServeOpts>,
) -> Result<()> {
    // Reject an unservable endpoint before opening the daemon DB or touching
    // the registry. In particular, `--socket` is a lossless PathBuf input.
    validate_startup_socket_path(socket_override.as_deref(), &cfg.daemon)?;
    #[cfg(feature = "iroh")]
    let iroh_policy = serve
        .as_ref()
        .map(|opts| match opts.iroh_listen {
            IrohListen::Off => Ok(None),
            IrohListen::Direct => Ok(Some(thegn_svc::control::iroh::RelayPolicy::Disabled)),
            IrohListen::Relay => relay_policy_from_config(&cfg.serve.iroh).map(Some),
        })
        .transpose()?
        .flatten();
    let shutdown_signal = crate::platform::register_shutdown_signal();
    // The daemon is its own process: it writes its OWN file (`thegn-daemon.log`,
    // via `Role::Daemon`) so it never shares one rotation state machine with the
    // compositor, and it honors `[log]` + `THEGN_LOG_*` like the host. It loads
    // config first, so dir/rotation come straight from config (env still wins) —
    // fixing the old pinned-5MB×5 default. The WARN+ in-memory ring is always on
    // (zero I/O until a crash) so a headless daemon panic (`proc=daemon`) leaves
    // a crash report even though its stdio is nulled and `THEGN_LOG` is unset.
    // `thegn serve` additionally mirrors to stderr when stderr is not a TTY
    // (container logs).
    thegn_core::diagnostics::set_ring_capacity(cfg.diagnostics.ring_size);
    thegn_core::diagnostics::configure_crash(
        cfg.diagnostics.crash_reports,
        cfg.diagnostics.crash_retention,
    );
    crate::diag::register_identity(crate::channel_state::current().as_str());
    {
        let mut log = cfg.log.clone();
        log.file = cfg.log.file || std::env::var_os("THEGN_LOG").is_some();
        let role = if serve.is_some() {
            // Serve logs WARN+ unless `[log] level`, `THEGN_LOG_LEVEL` or
            // `THEGN_LOG` says otherwise; plain daemon keeps `cfg.log` as is.
            log = thegn_core::log_trace::serve_log_config(
                &log,
                thegn_core::config::LogConfig::level_configured(
                    crate::config_source::path(),
                    &crate::config_source::overrides(),
                ),
            );
            thegn_core::log_trace::Role::Serve
        } else {
            thegn_core::log_trace::Role::Daemon
        };
        thegn_core::log_trace::install(role, &log);
        crate::channel_state::warn_ignored_env();
    }
    let serve_transport = serve
        .as_ref()
        .map(|options| {
            let mut effective = cfg.serve.clone();
            if let Some(host) = &options.advertise_host {
                effective.advertise_host = host.clone();
            }
            if let Some(port) = options.advertise_port {
                effective.advertise_port = port;
            }
            effective.resolve_transport(
                options.bind.as_deref(),
                options.unsafe_allow_plaintext_non_loopback,
            )
        })
        .transpose()
        .map_err(anyhow::Error::msg)
        .context("invalid remote control transport")?;
    let browser_bundle_dir = if serve.is_some() {
        configured_browser_bundle_dir(
            &cfg.serve.browser_bundle_dir,
            std::env::var(PACKAGED_BROWSER_BUNDLE_ENV).ok().as_deref(),
        )?
    } else {
        None
    };
    let health_bind = if serve.is_some() {
        cfg.serve.health_bind_addr().map_err(anyhow::Error::msg)?
    } else {
        None
    };
    // The pane daemon and `thegn serve` are long-lived sweep owners.
    thegn_core::db::enable_semantic_sweep();
    let db: service::SharedDb = Arc::new(Mutex::new(Db::open()?));
    let state_dir = thegn_core::util::xdg_state_home().join("thegn");
    let scope = scope_key_for(&state_dir);
    let legacy_scope = state_dir.to_str();
    {
        let db = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // Before any sweep deletes them: a row whose process is gone was never
        // torn down (THE-4618).
        lifecycle_record::record_vanished(
            &dead_scope_rows(&*db, &scope, legacy_scope, pid_alive),
            now_ms(),
        );
        if let Some(reason) =
            startup_registry_block_after_sweep(&*db, &scope, legacy_scope, pid_alive)?
        {
            anyhow::bail!(reason);
        }
    }
    let has_socket_override = socket_override.is_some();
    let sock = socket_override.unwrap_or_else(|| socket_path(&cfg.daemon));
    #[cfg(unix)]
    let mut sock = sock;
    #[cfg(unix)]
    if sock
        == private_tmp_socket_path(
            &thegn_core::util::xdg_state_home().join("thegn"),
            effective_uid(),
        )
        && let Err(validation_error) = validate_private_fallback_parent(&sock)
    {
        let old_parent = sock.parent().map(std::path::Path::to_path_buf);
        match allocate_private_tmp_fallback(
            &thegn_core::util::xdg_state_home().join("thegn"),
            effective_uid(),
        ) {
            Ok(relocated) => {
                if let Some(old_parent) = old_parent {
                    tracing::warn!(target: "thegn::daemon", path = %old_parent.display(), "private control fallback directory is owned by another user or has the wrong mode; using a private sibling");
                }
                sock = relocated;
            }
            Err(allocation_error) => {
                return Err(allocation_error).with_context(|| {
                    format!("{validation_error:#}; unable to relocate private control fallback")
                });
            }
        }
    }
    if !has_socket_override && cfg.daemon.socket.is_empty() {
        reconcile_legacy_socket(&cfg.daemon);
        if legacy_socket_state() == LegacySocketState::Live {
            let legacy = thegn_core::config_daemon::legacy_socket_path(
                &thegn_core::util::xdg_state_home().join("thegn"),
            );
            anyhow::bail!(
                "legacy daemon is still live at {}; detach its panes, then run `thegn daemon stop` before starting a new daemon",
                legacy.display()
            );
        }
    }
    let legacy = thegn_core::config_daemon::legacy_socket_path(
        &thegn_core::util::xdg_state_home().join("thegn"),
    );
    if !has_socket_override
        && cfg.daemon.socket.is_empty()
        && std::env::var("XDG_RUNTIME_DIR")
            .map(|value| value.is_empty())
            .unwrap_or(true)
        && sock == legacy
    {
        anyhow::bail!(
            "no secure private runtime directory is available for the control socket; set XDG_RUNTIME_DIR or an explicit [daemon] socket"
        );
    }
    // A relative or non-UTF-8 socket path cannot be served faithfully: the
    // registry stores the endpoint as text, and on Windows a relative path
    // hashes to one pipe name whatever the cwd. Refuse it, naming the value.
    thegn_svc::ipc::validate_control_socket_path(&sock)?;
    if let Some(parent) = sock.parent() {
        thegn_svc::ipc::prepare_control_directory(parent, cfg.serve.local_admin).map_err(
            |error| {
                if let Some(refusal) = control_socket_parent_refusal(parent) {
                    refusal
                } else {
                    anyhow::Error::new(error)
                        .context(format!("harden control directory {}", parent.display()))
                }
            },
        )?;
    }
    // Pre-check the `sun_path` bound. The compositor degrades to in-process
    // panes on this (see `handlers::startup::daemon_active`), but a DIRECT
    // `thegn daemon` / `thegn serve` must fail loudly and say why: std's own
    // bind error is a bare "path must be shorter than SUN_LEN" naming neither
    // the limit nor the path.
    {
        use thegn_core::config_daemon::{check_socket_path_len, max_socket_path_len};
        let max = max_socket_path_len(cfg!(target_os = "linux"));
        if let Err(too_long) = check_socket_path_len(&sock, max, cfg!(windows)) {
            anyhow::bail!(
                "control socket path is {} bytes, over this platform's {}-byte limit: {}\n\
                 Set [daemon] socket (or --socket) to a shorter path.",
                too_long.len,
                too_long.max,
                sock.display()
            );
        }
    }
    let ep = thegn_svc::ipc::IpcEndpoint::for_socket_path(&sock);

    // The endpoint is the lock (unix socket / Windows named pipe — see
    // `thegn_svc::ipc`). A connectable endpoint ⇒ a live daemon ⇒ exit 0
    // (the spawn race's loser); a stale socket file is unlinked in the seam.
    let listener = match thegn_svc::ipc::IpcListener::bind_exclusive_with_hardening(
        &ep,
        cfg.serve.local_admin,
    )
    .await
    .with_context(|| format!("bind {}", ep.display()))?
    {
        thegn_svc::ipc::BindOutcome::Bound(l) => l,
        thegn_svc::ipc::BindOutcome::AlreadyRunning => {
            // `thegn daemon` (the compositor's pane-daemon ensure): the spawn
            // race's loser exits 0 quietly — a live daemon on the socket is the
            // whole point. But `thegn serve` needs to OPEN a TCP listener, which
            // the AlreadyRunning path never reaches; returning Ok here means serve
            // silently no-ops (exit 0, no listener) whenever a pane daemon already
            // holds the socket — the common case after any TUI use. Surface it.
            if serve.is_some() {
                anyhow::bail!(
                    "a pane daemon already owns {} — stop it (or set [daemon] enabled = false) \
                     before running `thegn serve`, or point serve at a different [daemon] socket",
                    ep.display()
                );
            }
            tracing::info!(target: "thegn::daemon", "daemon already running on {}", ep.display());
            return Ok(());
        }
    };
    // Remember which socket file this daemon bound: once the listener closes,
    // a client can spawn a successor that rebinds the same path, and teardown
    // must not unlink that successor's socket.
    let bound_socket = BoundSocketFile::capture(&sock);

    let daemon_id = {
        let mut b = [0u8; 8];
        getrandom::fill(&mut b).expect("csprng for daemon id");
        b.iter().map(|x| format!("{x:02x}")).collect::<String>()
    };

    // Boot sweep: previous daemons for this scope whose pid is gone left
    // meaningless registry rows and leases (their PTYs died with them).
    //
    // No session-pid reaping is needed even though daemon-persistent bwrap
    // panes drop `--die-with-parent`: when a daemon process dies (graceful OR
    // SIGKILL), the kernel closes every fd it held — including each session's
    // PTY master AND the reader thread's cloned fd — which hangs up the tty and
    // delivers SIGHUP to the child. bwrap is PID 1 of its unshared namespace,
    // so its death collapses the whole namespace. The guarantee `--die-with-
    // parent` used to give (die with the forking process) is preserved by the
    // tty hangup; what it wrongly added — dying with the forking *thread* — is
    // what we shed. Per-session teardown while the daemon lives is handled by
    // the actor's explicit child-terminate (see `SessionActor::run`).
    //
    // Our registry row is kept in scope for the daemon's lifetime: serve mode
    // re-puts it with `tcp_addr` filled in, WITHOUT re-reading it from the DB
    // (a transient SQLITE_BUSY read there used to become a guaranteed panic).
    let mut daemon_row = DaemonRow {
        daemon_id: daemon_id.clone(),
        pid: std::process::id() as i64,
        scope: scope.clone(),
        // The endpoint's stable string form: the socket path on unix, the
        // `\\.\pipe\…` name on Windows. Discovery classifies by prefix.
        endpoint: ep.display(),
        tcp_addr: None,
        control_origin: None,
        hostname: hostname(),
        version: format!(
            "{}{}",
            env!("CARGO_PKG_VERSION"),
            SESSION_MIGRATION_FENCE_VERSION_SUFFIX
        ),
        started_at: now_ms(),
        heartbeat_at: now_ms(),
    };
    {
        let db = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // A capped boot sweep removes dead rows from the newest window; older rows are swept by a later start.
        let rows = scoped_registry_rows(&*db, &scope, legacy_scope)
            .map(|registry| registry.rows)
            .unwrap_or_default();
        for stale in boot_sweep_targets(&rows, &scope, legacy_scope, pid_alive) {
            let _ = db.clear_daemon_leases(&stale); // best-effort: cache write: the daemon row is bookkeeping; the sweep below derives from live state
            let _ = db.del_daemon(&stale); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
        }
        // The session map below is created empty, so no hand raised by a
        // previous incarnation can still be up (THE-68).
        // best-effort: the table is disposable derived state.
        let _ = thegn_core::store::NotificationStore::clear_all_session_attention(&*db);
        // Same empty map: resolve the inbox rows those dead sessions (or a
        // since-removed worktree) left behind, so an old backlog clears on
        // upgrade (THE-2732). Daemon boot, not a render loop.
        if let Err(error) = db.resolve_orphan_attention(|_| false) {
            tracing::warn!(target: "thegn::daemon", %error, "attention backlog sweep failed");
        }
        // Same empty map: stamp the dispatch runs a previous daemon hosted, so
        // the stage executor's start-up reconcile below does not read their
        // dead workers as live (THE-4042).
        pipeline_reaper::reconcile_epochs(&db, &daemon_id, &[]);
    }

    let (events, _) = broadcast::channel::<Arc<EventFrame>>(1024);
    let (idle_tx, idle_rx) = mpsc::unbounded_channel::<IdleTransition>();
    let shutdown = tokio_util::sync::CancellationToken::new();
    let seatbelt_log = seatbelt_log::SeatbeltLogSupervisor::start();
    let svc = Arc::new(DaemonService {
        daemon_id: daemon_id.clone(),
        sessions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        shared_layouts: Arc::new(std::sync::Mutex::new(HashMap::new())),
        layout_owners: Arc::new(std::sync::Mutex::new(HashMap::new())),
        layout_admissions: Arc::new(std::sync::Mutex::new(HashMap::new())),
        actor_tasks: Arc::new(tokio::sync::Mutex::new(Vec::new())),
        shutdown_serial: tokio::sync::Mutex::new(()),
        launch_admission: tokio::sync::Mutex::new(()),
        launch_preparations: service::LaunchPreparationLocks::new(),
        accepting: std::sync::atomic::AtomicBool::new(true),
        session_opens: std::sync::atomic::AtomicU64::new(0),
        tombs: Arc::new(tokio::sync::Mutex::new(
            thegn_core::graveyard::Graveyard::new(
                tombstone::MAX_TOMBSTONES,
                tombstone::TOMBSTONE_TTL_MS,
            ),
        )),
        native_ids: std::sync::Mutex::new(std::collections::HashMap::new()),
        spawning_relaunches: Arc::new(std::sync::Mutex::new(HashMap::new())),
        launches: std::sync::Mutex::new(stage_launch::LaunchRegistry::default()),
        views: views::ViewHub::new(events.clone()),
        events: events.clone(),
        db: db.clone(),
        grace_ms: thegn_core::time_policy::duration_millis(effective_lease_grace_secs(
            cfg.daemon.lease_grace_secs,
            serve.is_some(),
        )),
        idle_tx,
        shutdown: shutdown.clone(),
        seatbelt_log,
        config: std::sync::Arc::new(cfg.clone()),
        profile_root: thegn_core::profile::active().root,
        endpoint: std::sync::RwLock::new(ep.display()),
        workers: Default::default(),
        shares: Default::default(),
        lifecycle: Default::default(),
    });
    lifecycle_record::append(&svc.lifecycle.start(
        &daemon_id,
        daemon_row.pid,
        &daemon_row.version,
        daemon_row.started_at,
    ));
    // The view publisher builds topics through the service it lives in.
    svc.views
        .bind(Arc::new(views::ServiceBuilder(Arc::downgrade(&svc))));

    // Register cloud worker runtimes; only local work happens here. `body` runs
    // each recovery pass in the background, since it waits on the provider's
    // network API. Provider construction is gated by the resolved channel in
    // provider_factory.
    let mut pending_recovery = Vec::new();
    for (environment, env_config) in &cfg.env {
        if env_config.placement != thegn_core::config::PlacementMode::AgentOnly {
            continue;
        }
        let Some(provider) =
            crate::provider_factory::worker_provider_for(env_config.provider.provider.trim())
        else {
            continue;
        };
        let opened = tokio::task::spawn_blocking(thegn_core::db::Db::open).await;
        let ledger_db = match opened {
            Ok(Ok(db)) => db,
            Ok(Err(error)) => {
                tracing::warn!(target: "thegn::worker", environment, %error, "could not open worker recovery ledger");
                continue;
            }
            Err(error) => {
                tracing::warn!(target: "thegn::worker", environment, %error, "worker recovery database task failed");
                continue;
            }
        };
        let provider_account = if env_config.provider.api_key_env.trim().is_empty() {
            "default"
        } else {
            env_config.provider.api_key_env.trim()
        };
        let runtime = thegn_svc::worker::WorkerRuntime::new_scoped(
            thegn_svc::worker::WorkerLedger::new(ledger_db),
            provider,
            environment.clone(),
            provider_account,
        )
        .with_limits(thegn_core::worker_budget::WorkerLimits::from_config(
            &cfg.workers,
            env_config.provider.max_active,
        ));
        // THE-2878: the `workers.*` verbs act through this runtime.
        svc.workers.begin_recovery(environment);
        svc.workers.insert(environment.clone(), runtime.clone());
        pending_recovery.push((environment.clone(), runtime));
    }

    // The socket is bound: from here on every exit, including a startup error
    // (`thegn serve --bind` on a port in use, a failed registry or pairing
    // write), must run teardown or a dead endpoint stays discoverable until
    // the heartbeat TTL and producer leases wait out theirs.
    let body = async {
        // Keep the first registry write inside teardown coverage: a failed
        // write still owns the socket bound above and must release it.
        {
            let db = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            db.put_daemon(&daemon_row)?;
        }
        for (env, runtime) in pending_recovery {
            tokio::spawn(workers::recover_env(
                svc.clone(),
                env,
                runtime,
                Default::default(),
            ));
        }
        // The resource ceiling has to be published *in this process*: the daemon is
        // spawned detached from `current_exe`, so `main.rs`/`run.rs` publishing it
        // in the compositor does nothing for the sessions the daemon owns. Without
        // this, a session opened straight against the control API escapes every cap.
        thegn_core::sandbox_cpucap::publish_background_limits(
            thegn_core::sandbox::SandboxLimits::from(&cfg.sandbox.limits),
        );
        if let Err(error) = control_publish::prepare_run_dir(&state_dir) {
            tracing::warn!(target: "thegn::daemon", path = %state_dir.display(), %error, "could not create the private control locator directory; it stays write-protected from sandboxes");
        }
        control_publish::publish(&sock, &state_dir);
        // Warm the scope probe off the runtime's worker threads: it spawns a real
        // `systemd-run … true`, and no control-API request should ever pay for it.
        tokio::task::spawn_blocking(|| {
            let usable = thegn_core::sandbox_cpucap::warm_scope_probe();
            tracing::debug!(target: "thegn::daemon", scope_usable = usable, "cpu-cap probe warmed");
        });

        // SIGTERM/SIGINT (console-close on Windows) → the same graceful-shutdown
        // path as the shutdown RPC, so `kill <daemon>` still deregisters and
        // unlinks the socket.
        let signalled = svc.clone();
        crate::platform::spawn_shutdown_notifier(shutdown.clone(), async move {
            let signal = shutdown_signal.await;
            signalled
                .lifecycle
                .cause(lifecycle_record::Reason::from_signal(signal));
        });
        // Heartbeat (registry freshness for discovery).
        tokio::spawn(heartbeat_loop(db.clone(), daemon_id.clone()));
        // Lease bookkeeping: idle/busy transitions + expiry reaping.
        tokio::spawn(lease_loop(
            svc.clone(),
            idle_rx,
            lease_reaper_enabled(serve.is_some()),
        ));
        // Idle-exit: leave no orphan daemon behind an unused state dir. `thegn
        // serve` is exempt — its TCP listener exists precisely for thin clients
        // that haven't connected yet, and self-terminating would tear the control
        // plane down under them.
        if let Some(window) = idle_exit_window(cfg.daemon.idle_exit_secs, serve.is_some()) {
            tokio::spawn(idle_exit_loop(svc.clone(), shutdown.clone(), window));
        }
        tokio::spawn(server_maintenance(svc.clone(), shutdown.clone()));
        if serve.is_some() {
            tokio::spawn(server_calendar_reminders(cfg.clone(), shutdown.clone()));
        }

        // The push command inbox (off by default): a phone-initiated command
        // surface hosted here so it survives UI detach. A no-op unless
        // `[notifications.push.inbox]` is enabled and validly configured.
        inbox::spawn(
            cfg,
            svc.clone(),
            db.clone(),
            shutdown.clone(),
            format!("{} thegn {}", hostname(), env!("CARGO_PKG_VERSION")),
        );
        // Transport-error retry observer (THE-86): relaunches headless pipeline
        // workers killed by a transport failure. Event-driven; zero timers while
        // idle.
        pipeline_retry::spawn(svc.clone(), svc.events.subscribe());
        // Roster self-heal: a worker that committed its handoff and died before
        // filing its report used to leave a `running` row nobody would close until
        // a human ran `dispatch reap`. Slow timer, blocking work off the runtime.
        pipeline_reaper::spawn(svc.clone());
        // Selected-job recovery: settle attempts a crash left behind for the
        // configured `[jobs] runner`. One pass on the blocking pool; inert (no
        // thread, no I/O) with no runner configured.
        crate::selected_runner::spawn_startup_reconcile(cfg);
        let live_sessions = automation_live_sessions(&svc);
        crate::automation_runtime::subscribe_daemon_events(
            svc.events.subscribe(),
            cfg,
            live_sessions,
        );
        // `schedule_due` producer (THE-2193): spawns nothing unless an enabled
        // rule has a schedule.
        crate::automation_schedule::spawn(cfg);
        // The stage executor (b155): event-driven; `install` returns at once with
        // the supervisor off or no `[[pipeline.stages]]` (idle invariant).
        crate::daemon::stage_executor::install(svc.clone(), Arc::new(cfg.clone()));
        // Headless producers (THE-2208): `install` returns at once unless
        // `[daemon] headless_producers` is on AND a rule or queue needs one. A
        // server also drives an enabled PR queue (THE-3713): it has no UI to.
        crate::daemon::producers::install(svc.clone(), Arc::new(cfg.clone()), serve.is_some());
        // The schedulers above read `view_config::current`; start the watcher so
        // a file edit reaches them with no subscriber (THE-4109).
        view_config::follow_schedulers(&svc);
        // Answered approvals fire their effects through this handle (b155).
        approval_effects::install(&svc);
        // Lead tool surface (THE-2172): hand the event sender to the opt-in Notice
        // feed so automation runs can publish without a service handle.
        lead_caps::feed::install_global(svc.events.clone());

        let input_idempotency = thegn_svc::control::idempotency::InputIdempotency::default();
        let state = thegn_svc::control::http::ControlState {
            api: svc.clone(),
            store: db.clone() as Arc<Mutex<dyn ControlStore + Send>>,
            shutdown: shutdown.clone(),
            local_admin: cfg.serve.local_admin,
            daemon_euid: thegn_svc::ipc::effective_uid(),
            require_approval: cfg.serve.require_approval,
            server_label: format!("{} thegn {}", hostname(), env!("CARGO_PKG_VERSION")),
            // The unix-socket listener is local-only; browsers never dial it, so no
            // CORS is applied here (the allowlist rides the TCP listener below).
            cors_origins: Vec::new(),
            event_streams: Default::default(),
            input_idempotency: input_idempotency.clone(),
            lead_listener: false,
            lead_token_ttl_secs: lead_token_ttl_secs(cfg),
            device_token_idle_secs: device_token_secs(cfg).0,
            device_token_max_secs: device_token_secs(cfg).1,
        };
        let app = thegn_svc::control::http::router(state).merge(scope_router(
            scope_key(),
            crate::channel_state::current().as_str(),
        ));
        let app = thegn_svc::control::http::normalize_assembled_router(app);

        // The health listener starts before the control listeners, so `/ready`
        // stays 503 until the end of startup sets this.
        let control_serving = Arc::new(std::sync::atomic::AtomicBool::new(false));
        // Set when the Iroh control listener ends outside shutdown.
        let iroh_stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));

        // Serve mode: one policy-controlled TCP listener for HTTP/WS/SSE,
        // with bearer tokens REQUIRED (never local_admin on TCP). Native transport
        // is plaintext: direct mode is loopback-only; declared TLS termination and
        // tunnel modes also keep the backend loopback and advertise their actual
        // public scheme. Non-loopback plaintext requires the explicit unsafe flag.
        if let Some(opts) = serve {
            let transport = serve_transport.expect("serve transport resolved with serve options");
            let bind = transport.bind;
            use axum::serve::ListenerExt as _;
            let tcp = tokio::net::TcpListener::bind(bind)
                .await
                .with_context(|| format!("bind {bind}"))?;
            let actual = tcp.local_addr().context("serve local_addr")?;
            let tcp = tcp.tap_io(|stream| {
                if let Err(error) = crate::platform::configure_tcp_stream(stream) {
                    tracing::warn!(target: "thegn::daemon", %error, "failed to configure accepted control TCP socket");
                }
            });
            // Preserve the actual bound socket for status/discovery contracts, and
            // persist the exact client-facing origin after every CLI override has
            // been applied. Route-to-host provisioning runs in another process and
            // must not reconstruct this from its static config (which would lose
            // `serve --advertise-host/--advertise-port`).
            daemon_row.tcp_addr = Some(actual.to_string());
            daemon_row.control_origin = Some(registry_control_origin(&transport, actual.port()));
            daemon_row.heartbeat_at = now_ms();
            {
                let db = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                db.put_daemon(&daemon_row)
                    .context("record serve addresses in the daemon registry")?;
            }
            let tcp_host_policy =
                thegn_svc::control::ws_policy::HostPolicy::new([transport.advertise_host.clone()]);
            let tcp_state = thegn_svc::control::http::ControlState {
                api: svc.clone(),
                store: db.clone() as Arc<Mutex<dyn ControlStore + Send>>,
                shutdown: shutdown.clone(),
                local_admin: false,
                daemon_euid: None,
                // With `[lead]` configured every code redeemed here parks for
                // operator approval: a pairing code the Lead read out of a pane
                // snapshot must not mint a working token (the snapshot
                // pairing-code hole, b155).
                require_approval: cfg.serve.require_approval || cfg.lead.is_some(),
                server_label: format!("{} thegn {}", hostname(), env!("CARGO_PKG_VERSION")),
                // Browser-hosted thin clients opt in per `[serve] cors_origins`
                // (empty = no cross-origin access; a wildcard is refused at config
                // validation).
                cors_origins: cfg.serve.cors_origins.clone(),
                // DNS-rebinding defence: a request's Host must be an IP literal,
                // localhost, or the host this daemon advertises.
                event_streams: thegn_svc::control::http::EventStreamMetrics::with_host_policy(
                    tcp_host_policy.clone(),
                ),
                input_idempotency: input_idempotency.clone(),
                lead_listener: false,
                lead_token_ttl_secs: lead_token_ttl_secs(cfg),
                device_token_idle_secs: device_token_secs(cfg).0,
                device_token_max_secs: device_token_secs(cfg).1,
            };
            #[cfg(feature = "iroh")]
            let direct_state = tcp_state.clone();
            let tcp_app = thegn_svc::control::http::router(tcp_state);
            let tcp_app = with_browser_bundle(tcp_app, browser_bundle_dir);
            let tcp_app = thegn_svc::control::http::normalize_assembled_router(tcp_app);
            let tcp_app = thegn_svc::control::http::apply_host_policy(tcp_app, tcp_host_policy);
            // The health listener starts before the Iroh setup, so `/ready` can
            // report a relay that is down at boot. The probe reads "not
            // connected" until the endpoint below is bound.
            #[cfg(feature = "iroh")]
            let relay_endpoint = Arc::new(std::sync::OnceLock::<iroh::Endpoint>::new());
            #[cfg(feature = "iroh")]
            let relay_probe = {
                let not_connected = iroh_policy
                    .as_ref()
                    .filter(|policy| **policy != thegn_svc::control::iroh::RelayPolicy::Disabled)
                    .map(relay_not_connected_reason);
                let relay_endpoint = relay_endpoint.clone();
                health::probe(move || {
                    use iroh::Watcher as _;
                    let Some(not_connected) = &not_connected else {
                        return health::Check::disabled();
                    };
                    let connected = relay_endpoint.get().is_some_and(|endpoint| {
                        let mut watcher = endpoint.home_relay_status();
                        watcher.get().iter().any(|status| status.is_connected())
                    });
                    if connected {
                        health::Check::ready()
                    } else {
                        health::Check::failed(not_connected.as_str())
                    }
                })
            };
            #[cfg(not(feature = "iroh"))]
            let relay_probe = health::probe(health::Check::disabled);
            if let Some(health_bind) = health_bind {
                let db_probe = health::db_probe(db.clone());
                let daemon_probe = {
                    let svc = svc.clone();
                    let shutdown = shutdown.clone();
                    let control_serving = control_serving.clone();
                    let iroh_stopped = iroh_stopped.clone();
                    health::probe(move || {
                        use std::sync::atomic::Ordering::Acquire;
                        daemon_check(
                            shutdown.is_cancelled(),
                            control_serving.load(Acquire),
                            iroh_stopped.load(Acquire),
                            svc.accepting.load(Acquire),
                        )
                    })
                };
                let health_listener = tokio::net::TcpListener::bind(health_bind)
                    .await
                    .with_context(|| format!("bind serve.health_bind {health_bind}"))?;
                let health_actual = health_listener
                    .local_addr()
                    .context("serve health local_addr")?;
                let health_app = health::router(health::HealthState::new(
                    db_probe,
                    daemon_probe,
                    relay_probe,
                ));
                let shutdown_health = shutdown.clone();
                tokio::spawn(async move {
                    if let Err(error) = axum::serve(health_listener, health_app)
                        .with_graceful_shutdown(shutdown_health.cancelled_owned())
                        .await
                    {
                        tracing::warn!(target: "thegn::daemon", %error, "serve health listener exited");
                    }
                });
                thegn_core::outln!(
                    "health probe listening on {health_actual} (GET /health, /ready)"
                );
            }
            #[cfg(feature = "iroh")]
            if let Some(policy) = iroh_policy {
                use thegn_svc::control::iroh as control_iroh;

                let endpoint =
                    control_iroh::bind_control(direct_control_secret()?, &policy).await?;
                relay_endpoint.get_or_init(|| endpoint.clone());
                if policy == control_iroh::RelayPolicy::N0 {
                    thegn_core::outln!(
                        "WARNING: serve.iroh.relay = \"n0\" uses n0's public third-party relays; they see connection metadata (IP addresses, timing, volume) but not content"
                    );
                }
                match control_iroh::control_address(&endpoint, &policy).await {
                    Ok(address) => {
                        publish_iroh_advert_for(
                            &db,
                            &daemon_row.daemon_id,
                            &daemon_row.scope,
                            &address,
                        );
                        announce_iroh_control(&address, &policy)?;
                    }
                    // A relay outage degrades serve instead of ending it: local
                    // admin, TCP and direct peers keep working, and the endpoint
                    // keeps dialing the relay.
                    Err(error) if error.is::<control_iroh::RelayUnreachable>() => {
                        tracing::warn!(target: "thegn::daemon", %error, "Iroh relay unreachable at startup; serving without it");
                        thegn_core::outln!(
                            "WARNING: {error}; serving without the relay until it connects"
                        );
                        let endpoint = endpoint.clone();
                        let shutdown = shutdown.clone();
                        let db = db.clone();
                        let daemon_id = daemon_row.daemon_id.clone();
                        let scope = daemon_row.scope.clone();
                        tokio::spawn(async move {
                            let announced = tokio::select! {
                                () = shutdown.cancelled_owned() => return,
                                address = control_iroh::control_address_when_online(&endpoint, &policy) => {
                                    address.and_then(|address| {
                                        publish_iroh_advert_for(&db, &daemon_id, &scope, &address);
                                        announce_iroh_control(&address, &policy)
                                    })
                                }
                            };
                            match announced {
                                Ok(()) => {
                                    tracing::info!(target: "thegn::daemon", "Iroh relay connected after startup");
                                }
                                Err(error) => {
                                    tracing::warn!(target: "thegn::daemon", error = %format!("{error:#}"), "could not announce the Iroh control address");
                                }
                            }
                        });
                    }
                    Err(error) => return Err(error),
                }
                tokio::spawn(run_iroh_listener(
                    endpoint,
                    direct_state,
                    iroh_stopped.clone(),
                ));
            }
            let shutdown_tcp = shutdown.clone();
            tokio::spawn(async move {
                if let Err(e) = axum::serve(tcp, tcp_app)
                    .with_graceful_shutdown(shutdown_tcp.cancelled_owned())
                    .await
                {
                    tracing::warn!(target: "thegn::daemon", error = %e, "control-plane TCP server exited");
                }
            });

            let advertised = transport.advertised_origin(actual.port());
            thegn_core::outln!(
                "thegn control backend listening on {actual} (HTTP/WS; scoped tokens required)"
            );
            thegn_core::outln!(
                "remote transport: {} · advertised {advertised} · WebSocket {}",
                transport.exposure.as_str(),
                transport.websocket_scheme(),
            );
            if transport.exposure == thegn_core::config::ServeExposure::UnsafePlaintext {
                thegn_core::outln!(
                    "WARNING: explicit unsafe plaintext non-loopback exposure is enabled; bearer credentials and terminal traffic are observable in transit"
                );
            }
            #[cfg(feature = "iroh")]
            let print_startup_pair_url = !opts.no_pair_url && opts.iroh_listen == IrohListen::Off;
            #[cfg(not(feature = "iroh"))]
            let print_startup_pair_url = !opts.no_pair_url;
            if print_startup_pair_url {
                let now = now_ms();
                let minted = thegn_svc::control::auth::mint(
                    thegn_core::control::TokenKind::PairingCode,
                    thegn_core::control::ScopeSet::parse("read"),
                    "serve startup",
                    None,
                    Some(now.saturating_add(15 * 60_000)),
                    now,
                );
                {
                    let db = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    db.put_pairing(&minted.row)?;
                }
                let url = thegn_core::control::PairingUrl {
                    host: transport.advertise_host.clone(),
                    port: transport.advertise_port(actual.port()),
                    code: minted.token,
                    secure: transport.http_scheme() == "https",
                    fp: None,
                };
                thegn_core::outln!("pair a client (single-use, read scope, 15 min):");
                thegn_core::outln!("  note: {}", thegn_svc::control::READ_SCOPE_NOTICE);
                thegn_core::outln!("  {}", url.encode());
                thegn_core::outln!("  {}", url.web_form());
                thegn_core::outln!(
                    "mint more with `thegn pair new --scope read,git` · approve/revoke with `thegn pair`"
                );
            }
        }

        // The Lead's dedicated loopback listener (THE-2171): bearer tokens only,
        // never implicit admin. `lead_caps::listener::spawn` starts nothing unless
        // `[lead]` is configured, so the idle invariant holds without it.
        let lead_state = thegn_svc::control::http::ControlState {
            api: svc.clone(),
            store: db.clone() as Arc<Mutex<dyn ControlStore + Send>>,
            shutdown: shutdown.clone(),
            local_admin: false,
            daemon_euid: None,
            require_approval: false,
            server_label: format!("{} thegn {}", hostname(), env!("CARGO_PKG_VERSION")),
            cors_origins: Vec::new(),
            // DNS-rebinding defence: this listener is loopback-only, so a request's
            // Host must be an IP literal or localhost. No advertised hostname is
            // added (an empty policy), unlike the TCP listener's.
            event_streams: thegn_svc::control::http::EventStreamMetrics::with_host_policy(
                thegn_svc::control::ws_policy::HostPolicy::default(),
            ),
            input_idempotency: input_idempotency.clone(),
            lead_listener: false,
            lead_token_ttl_secs: lead_token_ttl_secs(cfg),
            device_token_idle_secs: device_token_secs(cfg).0,
            device_token_max_secs: device_token_secs(cfg).1,
        };
        lead_caps::listener::spawn(cfg, lead_state, db.clone());

        tracing::info!(target: "thegn::daemon", %daemon_id, "pane daemon serving on {}", ep.display());
        let serve = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<thegn_svc::ipc::IpcConnectInfo>(),
        )
        .with_graceful_shutdown(shutdown.clone().cancelled_owned());
        let mut serve = std::pin::pin!(std::future::IntoFuture::into_future(serve));
        // Every startup step that can fail is done, and every control socket is bound.
        control_serving.store(true, std::sync::atomic::Ordering::Release);
        // The drain deadline starts at shutdown, not at startup: serving runs
        // until cancellation, then open control connections get
        // CONTROL_DRAIN_DEADLINE to finish.
        tokio::select! {
            result = &mut serve => result.context("daemon serve"),
            () = shutdown.cancelled() => {
                match tokio::time::timeout(CONTROL_DRAIN_DEADLINE, serve).await {
                    Ok(result) => result.context("daemon serve"),
                    Err(_) => {
                        tracing::warn!(
                            target: "thegn::daemon",
                            deadline = ?CONTROL_DRAIN_DEADLINE,
                            "control connections did not drain before shutdown deadline"
                        );
                        Ok(())
                    }
                }
            }
        }
    };
    with_daemon_teardown(body, &svc, bound_socket).await
}

/// Run the daemon's post-bind body, then retire everything the daemon
/// published, whatever the body returned: sessions, headless producer leases,
/// the registry row and its leases, and the control socket file.
async fn with_daemon_teardown(
    body: impl std::future::Future<Output = Result<()>>,
    svc: &DaemonService,
    bound_socket: BoundSocketFile,
) -> Result<()> {
    let result = body.await;

    // Stop child producer tasks before sweeping their leases. A blocking tick
    // that finishes during session cleanup must not renew a lease afterwards.
    svc.shutdown.cancel();
    // Signal and idle-exit paths notify the listener directly; this final
    // coordinator call ensures they share the same actor/process teardown as
    // the shutdown RPC before registry/lease state is retired.
    svc.shutdown_sessions().await;
    // Written before the row goes, so a kill from here on is not "vanished".
    if let Some(record) = svc.lifecycle.exit(now_ms()) {
        lifecycle_record::append(&record);
    }
    // The service's merge-queue workers (THE-3713) saw the cancel through
    // their probe; give a running gate or fold a bounded time to stop.
    match tokio::task::spawn_blocking(|| {
        queue_workers::wait_idle(std::time::Duration::from_secs(10))
    })
    .await
    {
        Ok(true) => {}
        Ok(false) => tracing::warn!(
            target: "thegn::daemon",
            "a merge-queue worker was still running at shutdown; its queue row keeps the transient status"
        ),
        Err(error) => {
            tracing::debug!(target: "thegn::daemon", %error, "merge-queue worker wait failed")
        }
    }
    // Give back the headless producer leases (THE-2208) so a UI resumes
    // polling at once instead of after the TTL. A no-op when not installed.
    let _ = tokio::task::spawn_blocking(crate::daemon::producers::release_all).await; // best-effort: lease: an unreleased lease lapses after its TTL

    // Cleanup: registry row + socket file. Leases stay only if sessions do —
    // a graceful shutdown killed them, so sweep ours.
    {
        let db = svc
            .db
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = db.clear_daemon_leases(&svc.daemon_id); // best-effort: cache write: the daemon row is bookkeeping; the sweep below derives from live state
        let _ = db.del_daemon(&svc.daemon_id); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
    }
    // best-effort: unlink the unix socket file, but only while it is still the
    // one this daemon bound (checked under the binders' lock); on Windows
    // `sock` is only the pipe-name seed (no fs entry), so there is nothing to
    // remove.
    let _ = tokio::task::spawn_blocking(move || bound_socket.remove_if_unchanged()).await;
    result
}

/// The socket file a daemon bound, identified by inode and change time so
/// teardown can tell it apart from a successor bound at the same path.
struct BoundSocketFile {
    path: PathBuf,
    #[cfg(unix)]
    identity: Option<(u64, u64, i64, i64)>,
}

impl BoundSocketFile {
    fn capture(path: &std::path::Path) -> Self {
        Self {
            path: path.to_path_buf(),
            #[cfg(unix)]
            identity: Self::identity_of(path),
        }
    }

    #[cfg(unix)]
    fn identity_of(path: &std::path::Path) -> Option<(u64, u64, i64, i64)> {
        use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
        let metadata = std::fs::symlink_metadata(path).ok()?;
        metadata.file_type().is_socket().then(|| {
            (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            )
        })
    }

    /// Unlink the socket only while the path still names the bound file.
    /// Returns whether it was removed.
    fn remove_if_unchanged(&self) -> bool {
        #[cfg(unix)]
        {
            let Some(identity) = self.identity else {
                return false;
            };
            match thegn_svc::ipc::remove_bound_unix_socket_if_unchanged(&self.path, identity) {
                Ok(removed) => removed,
                Err(error) => {
                    tracing::debug!(target: "thegn::daemon", path = %self.path.display(), %error, "could not remove control socket under bind lock");
                    false
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = &self.path;
            false
        }
    }
}

fn control_socket_parent_refusal(parent: &std::path::Path) -> Option<anyhow::Error> {
    let is_symlink = std::fs::symlink_metadata(parent)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false);
    is_symlink.then(|| {
        crate::public_refusal(
            "control socket parent must not be a symlink; move [daemon] socket into a private directory",
        )
    })
}

/// Liveness of a registry row's pid for the pre-registration sweep and purge:
/// this daemon has no row yet, so one under our own pid is a predecessor's
/// (THE-4631).
fn pid_alive(pid: i64) -> bool {
    DaemonRow::other_process_alive(pid, std::process::id(), crate::platform::pid_alive)
}

/// Boot-sweep decision (pure): which registry rows a starting daemon removes —
/// SAME-scope rows whose pid is gone (their PTYs died with the process, so the
/// row and its leases are meaningless). Rows for other scopes belong to other
/// state dirs' daemons and are never touched, dead or alive.
fn boot_sweep_targets(
    rows: &[DaemonRow],
    scope: &str,
    legacy_scope: Option<&str>,
    pid_alive: impl Fn(i64) -> bool,
) -> Vec<String> {
    rows.iter()
        .filter(|r| {
            (r.scope == scope || Some(r.scope.as_str()) == legacy_scope) && !pid_alive(r.pid)
        })
        .map(|r| r.daemon_id.clone())
        .collect()
}

/// Registry rows of this state directory whose process is gone, from the same
/// bounded windows the startup sweeps delete from.
fn dead_scope_rows(
    store: &dyn ControlStore,
    scope: &str,
    legacy_scope: Option<&str>,
    pid_alive: impl Fn(i64) -> bool,
) -> Vec<DaemonRow> {
    let cutoff = now_ms().saturating_sub(thegn_svc::control::client::DAEMON_HEARTBEAT_TTL_MS);
    // A failed read loses the vanished evidence, never the start.
    let unreadable = |error: &dyn std::fmt::Display| {
        tracing::debug!(target: "thegn::daemon", %error, "could not read dead daemon rows");
    };
    let mut rows = match scoped_registry_rows(store, scope, legacy_scope) {
        Ok(registry) => registry.rows,
        Err(error) => {
            unreadable(&error);
            Vec::new()
        }
    };
    for candidate in [Some(scope), legacy_scope.filter(|legacy| *legacy != scope)]
        .into_iter()
        .flatten()
    {
        match store.expired_daemons_in_scope(candidate, cutoff, MAX_SCOPE_REGISTRY_ROWS) {
            Ok(expired) => rows.extend(expired),
            Err(error) => unreadable(&error),
        }
    }
    rows.retain(|row| !pid_alive(row.pid));
    rows
}

/// The registry rows a starting daemon decides on: its own scope plus the legacy path scope (THE-295 slice f).
struct ScopedRegistry {
    rows: Vec<DaemonRow>,
    legacy_truncated: bool,
}

fn scoped_registry_rows(
    store: &dyn ControlStore,
    scope: &str,
    legacy_scope: Option<&str>,
) -> anyhow::Result<ScopedRegistry> {
    let mut current = store.daemons_in_scope_newest(scope, MAX_SCOPE_REGISTRY_ROWS + 1)?;
    current.truncate(MAX_SCOPE_REGISTRY_ROWS);
    let mut rows = current;
    let mut legacy_truncated = false;
    if let Some(legacy) = legacy_scope.filter(|legacy| *legacy != scope) {
        let mut legacy_rows = store.daemons_in_scope_newest(legacy, MAX_SCOPE_REGISTRY_ROWS + 1)?;
        legacy_truncated = legacy_rows.len() > MAX_SCOPE_REGISTRY_ROWS;
        legacy_rows.truncate(MAX_SCOPE_REGISTRY_ROWS);
        rows.extend(legacy_rows);
    }
    Ok(ScopedRegistry {
        rows,
        legacy_truncated,
    })
}

fn startup_registry_block(
    registry: &ScopedRegistry,
    legacy_scope: Option<&str>,
    pid_alive: impl Fn(i64) -> bool,
) -> Option<&'static str> {
    if live_legacy_scope_daemon(&registry.rows, legacy_scope, pid_alive) {
        Some(
            "a pre-upgrade daemon is still registered for this state directory (pid alive); stop it with `thegn daemon stop` before starting a new daemon",
        )
    } else if registry.legacy_truncated {
        Some(
            "the daemon registry still has more legacy rows for this state directory than a start can check; retry startup to sweep the next batch of stale rows, and stop any old daemon that is still running",
        )
    } else {
        None
    }
}

fn startup_registry_block_after_sweep(
    store: &dyn ControlStore,
    scope: &str,
    legacy_scope: Option<&str>,
    pid_alive: impl Fn(i64) -> bool,
) -> anyhow::Result<Option<&'static str>> {
    purge_expired_scope_rows(store, scope, legacy_scope, &pid_alive)?;
    let registry = scoped_registry_rows(store, scope, legacy_scope)?;
    if registry.legacy_truncated {
        for stale in boot_sweep_targets(&registry.rows, scope, legacy_scope, &pid_alive) {
            if let Err(error) = store.clear_daemon_leases(&stale) {
                tracing::debug!(daemon_id = %stale, %error, "failed to clear leases for a stale daemon registry row");
            }
            if let Err(error) = store.del_daemon(&stale) {
                tracing::debug!(daemon_id = %stale, %error, "failed to delete a stale daemon registry row");
            }
        }
        let registry = scoped_registry_rows(store, scope, legacy_scope)?;
        return Ok(startup_registry_block(&registry, legacy_scope, pid_alive));
    }
    Ok(startup_registry_block(&registry, legacy_scope, pid_alive))
}

/// Expired heartbeat rows are outside the registry's liveness window. Remove a
/// bounded oldest-first batch per scope so stale history cannot permanently
/// consume the newest-first startup window.
fn purge_expired_scope_rows(
    store: &dyn ControlStore,
    scope: &str,
    legacy_scope: Option<&str>,
    pid_alive: &dyn Fn(i64) -> bool,
) -> anyhow::Result<()> {
    let cutoff = now_ms().saturating_sub(thegn_svc::control::client::DAEMON_HEARTBEAT_TTL_MS);
    for candidate_scope in [Some(scope), legacy_scope.filter(|legacy| *legacy != scope)]
        .into_iter()
        .flatten()
    {
        let expired =
            store.expired_daemons_in_scope(candidate_scope, cutoff, MAX_SCOPE_REGISTRY_ROWS)?;
        for row in expired.into_iter().filter(|row| !pid_alive(row.pid)) {
            store.clear_daemon_leases(&row.daemon_id)?;
            store.del_daemon(&row.daemon_id)?;
        }
    }
    Ok(())
}

fn live_legacy_scope_daemon(
    rows: &[DaemonRow],
    legacy_scope: Option<&str>,
    pid_alive: impl Fn(i64) -> bool,
) -> bool {
    legacy_scope.is_some_and(|legacy_scope| {
        rows.iter()
            .any(|row| row.scope == legacy_scope && pid_alive(row.pid))
    })
}

/// Idle-exit policy (pure): a plain pane daemon with a nonzero window runs the
/// janitor; `0` disables it; serve mode ALWAYS disables it — the TCP control
/// plane must outlive "no sessions yet" (`[daemon] idle_exit_secs` docs).
fn idle_exit_window(idle_exit_secs: u64, serve_mode: bool) -> Option<std::time::Duration> {
    (!serve_mode && idle_exit_secs > 0).then(|| std::time::Duration::from_secs(idle_exit_secs))
}

/// A daemon service owns relay-session expiry when running in server mode.
fn lease_reaper_enabled(serve_mode: bool) -> bool {
    !serve_mode
}

fn effective_lease_grace_secs(configured_secs: u64, serve_mode: bool) -> u64 {
    if serve_mode { 0 } else { configured_secs }
}

/// Provider maintenance normally starts from UI hydration. A server has no UI,
/// so it owns the same self-throttled passes while its listener is running.
///
/// The merged-worktree sweep rides the same tick (THE-3713): with no UI there
/// is no launch to trigger it, so the daemon collects landed worktrees whose
/// grace period is up. It skips the tick that fires at startup, which a UI
/// launching alongside covers with its own launch sweep.
///
/// Cadences need a restart; everything a pass reads follows a config reload
/// (THE-4109): each pass reads `view_config::current`.
async fn server_maintenance(
    svc: Arc<DaemonService>,
    shutdown: tokio_util::sync::CancellationToken,
) {
    let cfg = view_config::current(&svc);
    let mut tick = tokio::time::interval(cfg.lifecycle.reaper_interval());
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut startup_tick = true;
    let mut disk_tick = tokio::time::interval(std::time::Duration::from_secs(
        cfg.disk.scan_interval_secs.max(1),
    ));
    let mut loc_tick = tokio::time::interval(std::time::Duration::from_secs(
        cfg.loc.scan_interval_secs.max(1),
    ));
    disk_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loc_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tick.tick() => {
                let pass_cfg = view_config::current(&svc);
                let sweep = (!std::mem::take(&mut startup_tick))
                    .then(|| queue_workers::WorkerCtx::of(&svc));
                let pass = tokio::task::spawn_blocking(move || {
                    crate::vps_reaper::tick(&pass_cfg);
                    crate::fly_reaper::tick(&pass_cfg);
                    crate::vercel_reaper::tick(&pass_cfg);
                    crate::sprites_reaper::tick(&pass_cfg);
                    crate::worker_reaper::tick(&pass_cfg);
                    if let Some(ctx) = sweep {
                        queue_workers::sweep_due(&ctx);
                    }
                }).await;
                if let Err(error) = pass {
                    tracing::warn!(target: "thegn::daemon", %error, "provider maintenance worker failed");
                }
                svc.views.poke(&thegn_core::view::TopicId::Status);
            }
            _ = disk_tick.tick() => {
                let cfg = view_config::current(&svc);
                crate::measure::disk::spawn_scan(
                    cfg.disk.clone(),
                    thegn_core::disk_reclaim::Policy {
                        idle_days: cfg.disk.idle_clean_days,
                        on_low_disk: cfg.disk.reclaim_on_low_disk,
                        free_warn_pct: cfg.stats.disk_free_warn,
                        free_critical_pct: cfg.stats.disk_free_critical,
                    },
                    None,
                    None,
                );
                svc.views.poke(&thegn_core::view::TopicId::Status);
            }
            _ = loc_tick.tick() => {
                let cfg = view_config::current(&svc);
                crate::measure::loc::spawn_scan(
                    cfg.loc.clone(),
                    None,
                    false,
                    None,
                );
            }
        }
    }
}

async fn server_calendar_reminders(cfg: Config, shutdown: tokio_util::sync::CancellationToken) {
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_checked_ms = chrono::Utc::now().timestamp_millis();
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tick.tick() => {
                if !cfg.calendar.reminders_enabled || !cfg.calendar.has_active_accounts() {
                    last_checked_ms = chrono::Utc::now().timestamp_millis();
                    continue;
                }
                let to_ms = chrono::Utc::now().timestamp_millis();
                let window = crate::hydrate_calendar::ReminderWindow {
                    generation: 0,
                    from_ms: last_checked_ms,
                    to_ms,
                };
                let calendar = cfg.calendar.clone();
                let pass_shutdown = shutdown.clone();
                let passed = tokio::task::spawn_blocking(move || {
                    if pass_shutdown.is_cancelled() {
                        return false;
                    }
                    let db = match thegn_core::db::Db::open() {
                        Ok(db) => db,
                        Err(error) => {
                            tracing::warn!(target: "thegn::calendar", %error, "headless reminder database open failed");
                            return false;
                        }
                    };
                    let due = match crate::hydrate_calendar::due_reminders(&db, &calendar, window) {
                        Ok(due) => due,
                        Err(error) => {
                            tracing::warn!(target: "thegn::calendar", %error, "headless reminder evaluation failed");
                            return false;
                        }
                    };
                    for reminder in &due.reminders {
                        if pass_shutdown.is_cancelled() {
                            return false;
                        }
                        crate::handlers::calendar::raise_reminder_headless_on(
                            &db,
                            reminder,
                            to_ms,
                        );
                    }
                    true
                }).await.unwrap_or_else(|error| {
                    tracing::warn!(target: "thegn::calendar", %error, "headless reminder worker failed");
                    false
                });
                if passed {
                    last_checked_ms = to_ms;
                }
            }
        }
    }
}

/// One heartbeat write. Recovers a poisoned lock: the DB is a cache, so one
/// panicking holder must not silence discovery for the daemon's lifetime.
fn heartbeat_once(db: &service::SharedDb, daemon_id: &str, now: i64) {
    let db = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let _ = db.touch_daemon_heartbeat(daemon_id, now); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
}

async fn heartbeat_loop(db: service::SharedDb, daemon_id: String) {
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(HEARTBEAT_SECS));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let db = db.clone();
        let id = daemon_id.clone();
        // best-effort: a missed heartbeat only delays discovery
        let _ = tokio::task::spawn_blocking(move || {
            heartbeat_once(&db, &id, now_ms());
        })
        .await;
    }
}

/// Retry delay after a failed lease read or reap. Without it a transient
/// database error would leave the loop with no wake deadline, so a timed lease
/// would outlive its grace until some unrelated session transition.
const LEASE_RETRY_MS: i64 = 5_000;

fn lease_retry_at(failed_at: i64) -> i64 {
    failed_at.saturating_add(LEASE_RETRY_MS)
}

/// One lease-supervision pass: reap the relay leases that are due and return
/// them with the next wake deadline. A store error is logged and turns into a
/// bounded retry deadline instead of an empty plan.
fn lease_pass(
    store: &dyn ControlStore,
    daemon_id: &str,
    now: i64,
    failure_clock: impl Fn() -> i64,
) -> (Vec<thegn_core::store::LeaseRow>, Option<i64>) {
    let leases = match store.leases(daemon_id) {
        Ok(leases) => leases,
        Err(error) => {
            tracing::warn!(target: "thegn::daemon", %error, "could not read relay leases; retrying");
            return (Vec::new(), Some(lease_retry_at(failure_clock())));
        }
    };
    let plan = plan_leases(&leases, now);
    if plan.reap.is_empty() {
        return (Vec::new(), plan.next_wake_at);
    }
    match store.reap_expired_leases(daemon_id, now) {
        Ok(due) => (due, plan.next_wake_at),
        Err(error) => {
            tracing::warn!(target: "thegn::daemon", %error, "could not reap expired relay leases; retrying");
            let retry_at = lease_retry_at(failure_clock());
            let wake = plan.next_wake_at.map_or(retry_at, |at| at.min(retry_at));
            (Vec::new(), Some(wake))
        }
    }
}

/// Lease supervision: consume idle/busy transitions from session actors and
/// reap sessions whose relay grace expired. Event-driven — sleeps until the
/// earliest pending expiry or the next transition, never polls.
async fn lease_loop(
    svc: Arc<DaemonService>,
    mut idle_rx: mpsc::UnboundedReceiver<IdleTransition>,
    reap_expired: bool,
) {
    loop {
        // Reclaim expired tombstones here rather than under a janitor of their
        // own. This loop already wakes on every session death — the actor sends
        // an `IdleTransition` as it tears down — so the sweep lands promptly
        // with no new timer, and without depending on `idle_exit_loop`, which
        // is not even spawned when `idle_exit_secs = 0`.
        svc.tombs.lock().await.sweep(now_ms());

        // Decide: reap what's due, then sleep until the next expiry (if any).
        let (due, next_wake_at) = if reap_expired {
            let db = Arc::clone(&svc.db);
            let daemon_id = svc.daemon_id.clone();
            let pass = tokio::task::spawn_blocking(move || {
                let db = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                lease_pass(&*db, &daemon_id, now_ms(), now_ms)
            })
            .await;
            match pass {
                Ok(pass) => pass,
                Err(error) => {
                    tracing::warn!(target: "thegn::daemon", %error, "lease supervision worker failed; retrying");
                    (Vec::new(), Some(lease_retry_at(now_ms())))
                }
            }
        } else {
            (Vec::new(), None)
        };
        for lease in due {
            // Reap the PTY: the grace period ended with no client returning.
            let tx = svc
                .sessions
                .lock()
                .await
                .get(&lease.session_id)
                .map(|e| e.msg_tx.clone());
            let Some(tx) = tx else { continue };
            let (reply, result) = tokio::sync::oneshot::channel();
            if tx
                .send(SessionMsg::ReapExpiredLease { reply })
                .await
                .is_err()
                || !result.await.unwrap_or(false)
            {
                continue;
            }
            // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
            let _ = svc.events.send(Arc::new(EventFrame::Lease {
                session: lease.session_id.clone(),
                kind: LeaseEventKind::Reaped,
                expires_at: lease.expires_at,
            }));
            tracing::info!(target: "thegn::daemon", session = %lease.session_id, "relay lease expired; session reaped");
        }

        let sleep_until = next_wake_at.map(|at| {
            let delta = (at - now_ms()).max(0) as u64;
            tokio::time::Instant::now() + std::time::Duration::from_millis(delta)
        });
        tokio::select! {
            t = idle_rx.recv() => match t {
                Some(IdleTransition { session, idle: true }) => svc.on_session_idle(&session).await,
                Some(IdleTransition { session, idle: false }) => svc.on_session_busy(&session).await,
                None => return, // service gone
            },
            _ = async {
                match sleep_until {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }
            } => {}
        }
    }
}

/// Exit when the daemon has had no live sessions for `idle_exit`. Never
/// spawned in serve mode (see [`idle_exit_window`]). Coarse check (10s
/// cadence, capped at the idle window) — this is a janitor, not a hot path.
async fn idle_exit_loop(
    svc: Arc<DaemonService>,
    shutdown: tokio_util::sync::CancellationToken,
    idle_exit: std::time::Duration,
) {
    let cadence = idle_exit.min(std::time::Duration::from_secs(10));
    let mut idle_since: Option<tokio::time::Instant> = None;
    let mut seen_opens = svc.session_opens.load(std::sync::atomic::Ordering::Acquire);
    loop {
        tokio::time::sleep(cadence).await;
        // A session admitted since the last sample is use even if it already
        // exited: sampling `sessions.len()` alone misses one that opened and
        // closed between two samples.
        let opens = svc.session_opens.load(std::sync::atomic::Ordering::Acquire);
        let opened_since_sample = opens != seen_opens;
        seen_opens = opens;
        // LIVE sessions only. Tombstones deliberately do not count: a daemon
        // holding nothing but corpses has no work left, and letting them keep
        // it alive would defeat idle-exit for the whole tombstone TTL.
        // An armed schedule or producer is work too: without it the default
        // `idle_exit_secs` would reap the daemon and silently stop cron rules
        // and headless polling.
        let busy = opened_since_sample
            || daemon_busy(
                svc.sessions.lock().await.len(),
                schedule_or_producer_armed()
                    || svc.shares.holds_daemon()
                    // Startup worker recovery is work: exiting would abandon it.
                    || svc.workers.any_recovering(),
            );
        if busy {
            idle_since = None;
            continue;
        }
        let since = *idle_since.get_or_insert_with(tokio::time::Instant::now);
        if since.elapsed() >= idle_exit && close_admission_if_idle(&svc, seen_opens).await {
            svc.lifecycle.cause(lifecycle_record::Reason::Idle);
            tracing::info!(target: "thegn::daemon", "idle for {:?}; exiting", idle_exit);
            shutdown.cancel();
            return;
        }
    }
}

fn schedule_or_producer_armed() -> bool {
    crate::automation_schedule::armed() || crate::daemon::producers::armed_any()
}

/// Idle-exit's fence against a racing open: recheck idleness under the same
/// registration locks session admission holds (`actor_tasks`, then
/// `sessions`), and close the `accepting` gate before releasing them. An open
/// that registered after the last sample makes this return `false`; one that
/// arrives later is refused with "daemon is shutting down" instead of being
/// admitted and then killed by `shutdown_sessions`.
async fn close_admission_if_idle(svc: &DaemonService, seen_opens: u64) -> bool {
    let _registration = svc.actor_tasks.lock().await;
    let sessions = svc.sessions.lock().await;
    let still_idle = sessions.is_empty()
        && svc.session_opens.load(std::sync::atomic::Ordering::Acquire) == seen_opens
        && !schedule_or_producer_armed()
        && !svc.shares.holds_daemon()
        && !svc.workers.any_recovering();
    if still_idle {
        svc.accepting
            .store(false, std::sync::atomic::Ordering::Release);
    }
    still_idle
}

/// The idle-exit predicate: live sessions, an armed automation schedule, an
/// armed headless producer, or a share or forward the service supervises
/// (exiting would take a published URL down).
fn daemon_busy(sessions: usize, schedule_or_producer_armed: bool) -> bool {
    sessions > 0 || schedule_or_producer_armed
}

/// The session lifecycle the automation runtime reads: live session ids and the
/// exits still held as tombstones. Shared by the daemon and in-process hosts.
pub(crate) fn automation_live_sessions(
    svc: &DaemonService,
) -> crate::automation_runtime::LiveSessions {
    let sessions = Arc::clone(&svc.sessions);
    let tombs = Arc::clone(&svc.tombs);
    Arc::new(move || {
        let sessions = Arc::clone(&sessions);
        let tombs = Arc::clone(&tombs);
        Box::pin(async move {
            let live = sessions.lock().await.keys().cloned().collect();
            let exited = tombs
                .lock()
                .await
                .iter(thegn_core::util::now_ms())
                .map(|(id, tomb)| {
                    (
                        id.to_string(),
                        crate::automation_runtime::SessionExitFacts {
                            code: tomb.exit_code,
                            worktree: tomb.meta.worktree.clone(),
                        },
                    )
                })
                .collect();
            crate::automation_runtime::SessionLifecycle { live, exited }
        })
    })
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn startup_rejects_non_utf8_socket_override_before_registration() {
        use std::os::unix::ffi::OsStrExt as _;

        let path = std::path::Path::new(std::ffi::OsStr::from_bytes(b"/tmp/thegn-\xff.sock"));
        let error = super::validate_startup_socket_path(
            Some(path),
            &thegn_core::config::DaemonConfig::default(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("not valid UTF-8"), "{error}");
    }

    #[cfg(windows)]
    #[test]
    fn startup_rejects_relative_config_socket_before_pipe_name_derivation() {
        let daemon = thegn_core::config::DaemonConfig {
            socket: "relative-daemon.sock".into(),
            ..thegn_core::config::DaemonConfig::default()
        };
        let error = super::validate_startup_socket_path(None, &daemon).unwrap_err();
        assert!(
            error.to_string().contains("relative-daemon.sock"),
            "{error}"
        );
        assert!(error.to_string().contains("is relative"), "{error}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn serve_startup_bind_failure_runs_real_daemon_cleanup() {
        use thegn_core::store::ControlStore as _;

        let _state = crate::daemon::support::IsolatedState::new();
        let temp = tempfile::tempdir().expect("tempdir");
        let socket = temp.path().join("daemon.sock");
        let producer_db = Db::open().expect("isolated database");
        assert!(
            producer_db
                .try_acquire_producer_lease(
                    thegn_core::producer_lease::ProducerKind::Tracker,
                    thegn_core::producer_lease::DAEMON_HOLDER,
                    i64::from(std::process::id()),
                    super::now_ms(),
                    60_000,
                )
                .expect("seed daemon producer lease")
        );
        drop(producer_db);
        let occupied = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("reserve TCP port");
        let bind = occupied.local_addr().expect("occupied address").to_string();
        let config = thegn_core::config::Config::default();
        let result = super::run(
            &config,
            Some(socket.clone()),
            Some(super::ServeOpts {
                bind: Some(bind),
                no_pair_url: true,
                unsafe_allow_plaintext_non_loopback: false,
                advertise_host: None,
                advertise_port: None,
                #[cfg(feature = "iroh")]
                iroh_listen: super::IrohListen::Off,
            }),
        )
        .await;

        assert!(result.is_err(), "the occupied TCP port must fail startup");
        assert!(!socket.exists(), "run cleanup removes its bound socket");
        let db = Db::open().expect("isolated database");
        assert!(db.daemons().expect("daemon rows").is_empty());
        assert!(db.producer_leases().expect("producer leases").is_empty());
    }

    /// THE-4112, through the production entry point: a provider whose
    /// inventory takes 10 s must not delay the daemon's first answer, must not
    /// let a 1 s idle-exit window abandon the recovery, and the recorded
    /// worker is still reattached once the inventory answers.
    #[cfg(unix)]
    #[tokio::test]
    async fn slow_worker_inventory_does_not_block_startup_or_idle_exit_and_still_reattaches() {
        use std::time::Duration;
        use thegn_core::config::{DaemonConfig, EnvConfig, EnvProviderConfig, PlacementMode};
        use thegn_core::worker::{BillingClass, WorkerSpec};
        use thegn_svc::control::client::{ControlAddr, ControlClient};
        use thegn_svc::worker::fake::FakeWorkerProvider;
        use thegn_svc::worker::{WorkerLedger, WorkerProvider, WorkerRuntime};

        const PROVIDER: &str = "fake-worker-slow-inventory";
        let _state = crate::testenv::IsolatedState::new();
        let temp = tempfile::tempdir().expect("tempdir");
        let socket = temp.path().join("daemon.sock");
        let fake = FakeWorkerProvider::new();
        let provider: std::sync::Arc<dyn WorkerProvider> = std::sync::Arc::new(fake.clone());
        let _injected = crate::provider_factory::inject_worker_provider(PROVIDER, provider.clone());

        // The previous daemon recorded a worker; its runtime (and drivers) die
        // with this thread's runtime, as they would with the process.
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("seed runtime");
            runtime.block_on(async {
                let ledger = WorkerLedger::new(Db::open().expect("worker ledger"));
                let worker = WorkerRuntime::new_scoped(ledger, provider, "cloud", "default");
                let spec = WorkerSpec {
                    env: "cloud".into(),
                    prompt: "go".into(),
                    model: None,
                    effort: None,
                    budget_usd: None,
                    max_turns: None,
                    timeout_secs: None,
                    bundle_ref: None,
                    output_branch: None,
                    billing: BillingClass::Included,
                };
                worker
                    .spawn("cloud", spec, "wt/slow", "abc", "worker:slow")
                    .await
                    .expect("record a worker");
            });
        })
        .join()
        .expect("seed thread");
        let polls_before = fake.status_calls();
        fake.set_inventory_delay(Duration::from_secs(10));

        let config = thegn_core::config::Config {
            env: std::collections::BTreeMap::from([(
                "cloud".to_string(),
                EnvConfig {
                    placement: PlacementMode::AgentOnly,
                    provider: EnvProviderConfig {
                        provider: PROVIDER.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )]),
            daemon: DaemonConfig {
                idle_exit_secs: 1,
                ..Default::default()
            },
            ..Default::default()
        };
        let started = std::time::Instant::now();
        let daemon = std::thread::spawn({
            let socket = socket.clone();
            move || super::run_blocking(&config, Some(socket))
        });

        // A real control probe answers well inside the 3 s a spawning client
        // waits, long before the 10 s inventory returns.
        let client = ControlClient::new(ControlAddr::Unix(socket));
        while client.health().await.is_err() {
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "the daemon must answer a probe while the provider inventory is slow"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            fake.status_calls(),
            polls_before,
            "no worker is driven before the inventory answers"
        );

        // Recovery outlasts the 1 s idle window (the idle loop would have
        // exited by now): the daemon must stay up for it.
        tokio::time::sleep(Duration::from_secs(5).saturating_sub(started.elapsed())).await;
        assert!(!daemon.is_finished(), "idle exit abandoned the recovery");
        assert!(client.health().await.is_ok());

        // The recorded worker is reattached once the inventory answers.
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while fake.status_calls() == polls_before {
            assert!(
                std::time::Instant::now() < deadline,
                "the recorded worker was never reattached"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        // Normal idle exit resumes once the recovery pass is over.
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !daemon.is_finished() {
            assert!(
                std::time::Instant::now() < deadline,
                "the idle daemon never exited after recovery"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        daemon
            .join()
            .expect("daemon thread")
            .expect("the daemon exits cleanly");
    }

    #[test]
    fn browser_bundle_selection_prefers_config_and_honours_off() {
        let packaged = tempfile::tempdir().unwrap();
        let own = tempfile::tempdir().unwrap();
        let packaged_str = packaged.path().to_str().unwrap();
        let own_str = own.path().to_str().unwrap();
        let canon = |p: &std::path::Path| std::fs::canonicalize(p).unwrap();

        // Default: nothing configured -> the packaged fallback is served.
        assert_eq!(
            super::configured_browser_bundle_dir("", Some(packaged_str)).unwrap(),
            Some(canon(packaged.path()))
        );
        // No fallback supplied -> serving stays off.
        assert_eq!(
            super::configured_browser_bundle_dir("", None).unwrap(),
            None
        );
        // A configured directory beats the fallback.
        assert_eq!(
            super::configured_browser_bundle_dir(own_str, Some(packaged_str)).unwrap(),
            Some(canon(own.path()))
        );
        // `off` disables serving even with a fallback.
        assert_eq!(
            super::configured_browser_bundle_dir("off", Some(packaged_str)).unwrap(),
            None
        );
        // An invalid configured or packaged path refuses startup.
        let missing = packaged.path().join("missing");
        let missing_str = missing.to_str().unwrap();
        assert!(super::configured_browser_bundle_dir(missing_str, Some(packaged_str)).is_err());
        assert!(super::configured_browser_bundle_dir("", Some(missing_str)).is_err());
    }

    #[tokio::test]
    async fn assembled_router_normalizes_fallback_and_serves_browser_assets() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt as _;

        let bundle = tempfile::tempdir().unwrap();
        std::fs::write(bundle.path().join("index.html"), "browser bundle").unwrap();
        let app = axum::Router::new();
        let app = super::with_browser_bundle(app, Some(bundle.path().to_path_buf()));
        let app = thegn_svc::control::http::normalize_assembled_router(app);

        let asset = app
            .clone()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(asset.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(asset.into_body(), 64 * 1024)
            .await
            .unwrap();
        assert_eq!(bytes.as_ref(), b"browser bundle");

        let unknown = app
            .oneshot(
                Request::builder()
                    .uri("/v1/not-a-route")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
        let bytes = axum::body::to_bytes(unknown.into_body(), 64 * 1024)
            .await
            .unwrap();
        let error: thegn_svc::control::ErrorBody = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(error.code, thegn_svc::control::ControlErrorCode::NotFound);
    }

    /// Retirement regression for THE-3967: the control service no longer
    /// answers `POST /thegn.control.v1.Control/Me` as gRPC. Over both the Unix
    /// and TCP listeners, with and without the browser-bundle fallback, the
    /// request gets an ordinary HTTP error, never a gRPC success or status.
    #[cfg(unix)]
    #[tokio::test]
    async fn retired_grpc_service_is_refused_on_unix_and_tcp_listeners() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        const REQUEST: &[u8] = b"POST /thegn.control.v1.Control/Me HTTP/1.1\r\n\
            Host: localhost\r\n\
            Content-Type: application/grpc\r\n\
            TE: trailers\r\n\
            Content-Length: 5\r\n\
            Connection: close\r\n\r\n\0\0\0\0\0";

        fn assert_plain_http_refusal(label: &str, raw: &[u8]) {
            let text = String::from_utf8_lossy(raw).to_ascii_lowercase();
            let status_line = text.lines().next().unwrap_or_default().to_owned();
            assert!(
                status_line.starts_with("http/1.1 4"),
                "{label}: expected an HTTP 4xx refusal, got {status_line:?}"
            );
            assert!(
                !text.contains("grpc-status"),
                "{label}: the retired service must not answer a gRPC status"
            );
            assert!(
                !text.contains("content-type: application/grpc"),
                "{label}: the retired service must not answer a gRPC frame"
            );
        }

        let temp = tempfile::tempdir().unwrap();
        let bundle = temp.path().join("bundle");
        std::fs::create_dir(&bundle).unwrap();
        std::fs::write(bundle.join("index.html"), "browser bundle").unwrap();

        for (name, bundle) in [("plain", None), ("browser bundle", Some(bundle))] {
            let app = super::with_browser_bundle(axum::Router::new(), bundle);
            let app = thegn_svc::control::http::normalize_assembled_router(app);

            let socket = temp.path().join(format!("{}.sock", name.replace(' ', "-")));
            let unix =
                thegn_svc::ipc::IpcListener::Unix(tokio::net::UnixListener::bind(&socket).unwrap());
            let unix_app = app.clone();
            let unix_server = tokio::spawn(async move {
                axum::serve(
                    unix,
                    unix_app
                        .into_make_service_with_connect_info::<thegn_svc::ipc::IpcConnectInfo>(),
                )
                .await
                .unwrap();
            });
            let mut stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
            stream.write_all(REQUEST).await.unwrap();
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).await.unwrap();
            assert_plain_http_refusal(&format!("unix/{name}"), &raw);
            unix_server.abort();
            assert!(unix_server.await.unwrap_err().is_cancelled());

            let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = tcp.local_addr().unwrap();
            let tcp_server = tokio::spawn(async move {
                axum::serve(tcp, app).await.unwrap();
            });
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            stream.write_all(REQUEST).await.unwrap();
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).await.unwrap();
            assert_plain_http_refusal(&format!("tcp/{name}"), &raw);
            tcp_server.abort();
            assert!(tcp_server.await.unwrap_err().is_cancelled());
        }
    }

    #[test]
    fn daemon_runtime_uses_the_configured_async_worker_floor() {
        let runtime = super::daemon_runtime().expect("build daemon runtime");
        assert_eq!(
            runtime.metrics().num_workers(),
            super::DAEMON_RUNTIME_WORKERS
        );
    }

    /// Run `body` with the process umask set to `mask`, restoring it after.
    #[cfg(unix)]
    fn with_umask<T>(mask: u32, body: impl FnOnce() -> T) -> T {
        // SAFETY: umask is process-global; the env lock the callers hold keeps
        // the other ENV_LOCK-respecting tests out for the whole span.
        let previous = unsafe { libc::umask(mask as libc::mode_t) };
        let out = body();
        unsafe { libc::umask(previous) };
        out
    }

    /// The runtime socket directories come out `0700` whatever the umask, and
    /// pass the compositor's own check. Under `umask 002` the intermediate
    /// `thegn` directory used to be `0775` and the daemon was silently skipped.
    #[cfg(unix)]
    #[test]
    fn runtime_socket_directories_are_private_under_any_umask() {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        for mask in [0o022, 0o002, 0o000, 0o077] {
            let _env = crate::daemon::support::EnvVarGuard::set(&[]);
            let root = tempfile::tempdir().unwrap();
            let runtime = root.path().join("xdg");
            with_umask(mask, || {
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&runtime)
                    .unwrap();
            });
            let parent = runtime.join("thegn").join("scope-key");
            with_umask(mask, || {
                thegn_svc::ipc::prepare_control_directory(&parent, true).unwrap();
            });
            for dir in [runtime.join("thegn"), parent.clone()] {
                let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o700, "{} under umask {mask:03o}", dir.display());
            }
            assert!(
                runtime_socket_parent_usable(&parent, &live_dir_meta),
                "umask {mask:03o}: the compositor must accept the daemon's socket location"
            );
        }
    }

    /// A `thegn` runtime directory an earlier run left group-writable (the
    /// pre-fix state, so every affected machine has one) is repaired in place.
    #[cfg(unix)]
    #[test]
    fn an_existing_too_open_runtime_directory_is_repaired() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join("xdg");
        // Only `$XDG_RUNTIME_DIR/thegn` is ever repaired, so the fixture must
        // be the configured runtime root.
        let _env = crate::daemon::support::EnvVarGuard::set(&[(
            "XDG_RUNTIME_DIR",
            runtime.to_str().unwrap(),
        )]);
        let thegn = runtime.join("thegn");
        std::fs::create_dir_all(&thegn).unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&thegn, std::fs::Permissions::from_mode(0o775)).unwrap();
        let parent = thegn.join("scope-key");
        assert!(!runtime_socket_parent_usable(&parent, &live_dir_meta));
        thegn_svc::ipc::prepare_control_directory(&parent, true).unwrap();
        assert_eq!(
            std::fs::metadata(&thegn).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(runtime_socket_parent_usable(&parent, &live_dir_meta));
        // The runtime root itself is not ours to loosen or tighten here.
        assert_eq!(
            std::fs::metadata(&runtime).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    /// A daemon-hosted `thegn` uses the socket the daemon handed it, not one
    /// re-derived from its own (possibly different) `XDG_RUNTIME_DIR`.
    #[test]
    fn a_hosted_thegn_prefers_the_control_socket_it_was_handed() {
        assert_eq!(
            hosted_control_socket(Some("s1"), Some("/run/user/1000/thegn/k/daemon.sock")),
            Some(PathBuf::from("/run/user/1000/thegn/k/daemon.sock"))
        );
        // Both variables, and an absolute path, or it is not a hosted session.
        for (id, sock) in [
            (None, Some("/x/daemon.sock")),
            (Some("s1"), None),
            (Some(""), Some("/x/daemon.sock")),
            (Some("s1"), Some("")),
            (Some("s1"), Some("relative/daemon.sock")),
        ] {
            assert_eq!(hosted_control_socket(id, sock), None, "{id:?} {sock:?}");
        }

        let cfg = thegn_core::config::DaemonConfig::default();
        let other_runtime = tempfile::tempdir().unwrap();
        let _env = crate::daemon::support::IsolatedState::with_env(&[
            ("XDG_RUNTIME_DIR", other_runtime.path().to_str().unwrap()),
            ("THEGN_SESSION_ID", "s1"),
            (
                "THEGN_CONTROL_SOCKET",
                "/run/user/1000/thegn/hosting/daemon.sock",
            ),
        ]);
        assert_eq!(
            socket_path(&cfg),
            PathBuf::from("/run/user/1000/thegn/hosting/daemon.sock"),
            "a different XDG_RUNTIME_DIR must not redirect a hosted thegn to a second daemon"
        );
        assert_ne!(socket_path_derived(&cfg), socket_path(&cfg));
        assert!(
            daemon_socket_usable(&cfg),
            "the named socket is explicit, so the layout check does not veto it"
        );
    }
    use super::*;

    #[cfg(feature = "iroh")]
    #[test]
    fn relay_policy_from_config_maps_off_custom_n0() {
        use thegn_core::config_daemon::{ServeIrohConfig, ServeRelayMode};
        use thegn_svc::control::iroh::RelayPolicy;

        let off = ServeIrohConfig {
            relay: ServeRelayMode::Off,
            relay_urls: Vec::new(),
            ..ServeIrohConfig::default()
        };
        let error = super::relay_policy_from_config(&off).expect_err("off relay is refused");
        assert!(error.to_string().contains("serve.iroh.relay"), "{error}");
        assert!(error.to_string().contains("--iroh-direct"), "{error}");

        let custom = ServeIrohConfig {
            relay: ServeRelayMode::Custom,
            relay_urls: vec!["https://relay.example.test:3340".into()],
            ..ServeIrohConfig::default()
        };
        let RelayPolicy::Custom(urls) =
            super::relay_policy_from_config(&custom).expect("custom relay maps")
        else {
            panic!("custom relay policy expected");
        };
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0].host_str(), Some("relay.example.test"));

        let credentialed = ServeIrohConfig {
            relay: ServeRelayMode::Custom,
            relay_urls: vec!["https://user:secret@relay.example.test".into()],
            ..ServeIrohConfig::default()
        };
        let error = super::relay_policy_from_config(&credentialed)
            .expect_err("credentials in relay URLs are refused");
        assert!(error.to_string().contains("relay_urls[0]"));
        assert!(!error.to_string().contains("secret"));

        let empty_custom = ServeIrohConfig {
            relay: ServeRelayMode::Custom,
            relay_urls: Vec::new(),
            ..ServeIrohConfig::default()
        };
        let error =
            super::relay_policy_from_config(&empty_custom).expect_err("custom relay requires URLs");
        assert!(error.to_string().contains("relay_urls"), "{error}");

        let n0 = ServeIrohConfig {
            relay: ServeRelayMode::N0,
            relay_urls: Vec::new(),
            ..ServeIrohConfig::default()
        };
        assert_eq!(
            super::relay_policy_from_config(&n0).expect("n0 maps"),
            RelayPolicy::N0
        );

        let n0_with_url = ServeIrohConfig {
            relay: ServeRelayMode::N0,
            relay_urls: vec!["https://relay.example.test".into()],
            ..ServeIrohConfig::default()
        };
        let error =
            super::relay_policy_from_config(&n0_with_url).expect_err("n0 rejects custom URLs");
        assert!(error.to_string().contains("relay_urls"), "{error}");
    }

    #[cfg(feature = "iroh")]
    #[derive(Clone, Default)]
    struct WarnLog(Arc<std::sync::Mutex<Vec<u8>>>);

    #[cfg(feature = "iroh")]
    impl std::io::Write for WarnLog {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Run the Iroh listener on `endpoint` until `stop` ends it. Returns the
    /// `/ready` answers from before and after, and everything logged at WARN.
    /// The relay check is fixed to ready, so only the listener can fail them.
    #[cfg(feature = "iroh")]
    async fn ready_around_iroh_stop(
        endpoint: iroh::Endpoint,
        stop: impl AsyncFnOnce(iroh::Endpoint, tokio_util::sync::CancellationToken),
    ) -> ([(u16, serde_json::Value); 2], String) {
        use std::sync::atomic::{AtomicBool, Ordering::Acquire};
        use tower::ServiceExt as _;

        async fn ready(app: &axum::Router) -> (u16, serde_json::Value) {
            let request = axum::http::Request::get("/ready")
                .body(axum::body::Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            let status = response.status().as_u16();
            let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .unwrap();
            (status, serde_json::from_slice(&body).unwrap())
        }

        let log = WarnLog::default();
        let writer = log.clone();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::WARN)
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish(),
        );
        let (svc, _events) =
            super::service::tests::service_with_config(0, thegn_core::config::Config::default());
        let shutdown = tokio_util::sync::CancellationToken::new();
        let state = thegn_svc::control::http::ControlState {
            api: Arc::new(svc),
            store: Arc::new(std::sync::Mutex::new(Db::open_memory().unwrap())),
            shutdown: shutdown.clone(),
            local_admin: false,
            daemon_euid: None,
            require_approval: false,
            server_label: "test".into(),
            cors_origins: Vec::new(),
            event_streams: Default::default(),
            input_idempotency: Default::default(),
            lead_listener: false,
            lead_token_ttl_secs: 0,
            device_token_idle_secs: 0,
            device_token_max_secs: 0,
        };
        let stopped = Arc::new(AtomicBool::new(false));
        let app = super::health::router(super::health::HealthState::new(
            super::health::probe(super::health::Check::ready),
            super::health::probe({
                let stopped = stopped.clone();
                let shutdown = shutdown.clone();
                move || {
                    super::daemon_check(shutdown.is_cancelled(), true, stopped.load(Acquire), true)
                }
            }),
            super::health::probe(super::health::Check::ready),
        ));
        let listener = tokio::spawn(super::run_iroh_listener(endpoint.clone(), state, stopped));
        // Let the listener reach its accept loop first.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let before = ready(&app).await;
        stop(endpoint, shutdown).await;
        tokio::time::timeout(std::time::Duration::from_secs(10), listener)
            .await
            .expect("the listener task ends")
            .unwrap();
        let after = ready(&app).await;
        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        ([before, after], log)
    }

    /// THE-5403: a listener whose endpoint closed is logged and fails `/ready`,
    /// in direct mode and in relay mode.
    #[cfg(feature = "iroh")]
    #[tokio::test]
    async fn ready_fails_after_the_iroh_listener_stops_in_direct_and_relay_modes() {
        use thegn_svc::control::iroh::{RelayPolicy, bind_control};

        // Holds the port without ever accepting, so no relay is contacted.
        let dead_relay = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let relay_url = format!("https://{}", dead_relay.local_addr().unwrap());
        for (secret, policy) in [
            (51, RelayPolicy::Disabled),
            (52, RelayPolicy::Custom(vec![relay_url.parse().unwrap()])),
        ] {
            let endpoint = bind_control([secret; 32], &policy).await.unwrap();
            let ([before, after], log) =
                ready_around_iroh_stop(endpoint, async |endpoint, _| endpoint.close().await).await;
            assert_eq!(before.0, 200, "{policy:?}: {}", before.1);
            assert_eq!(after.0, 503, "{policy:?}: {}", after.1);
            assert_eq!(
                after.1["checks"]["daemon"]["reason"],
                "Iroh control listener stopped; restart serve",
                "{policy:?}"
            );
            assert_eq!(
                log.matches("Iroh control listener exited").count(),
                1,
                "{policy:?}: {log}"
            );
        }
    }

    #[cfg(feature = "iroh")]
    #[tokio::test]
    async fn normal_shutdown_logs_no_iroh_listener_warning() {
        use thegn_svc::control::iroh::{RelayPolicy, bind_control};

        let endpoint = bind_control([53; 32], &RelayPolicy::Disabled)
            .await
            .unwrap();
        let ([before, after], log) =
            ready_around_iroh_stop(endpoint, async |endpoint, shutdown| {
                shutdown.cancel();
                endpoint.close().await;
            })
            .await;
        assert_eq!(before.0, 200, "{}", before.1);
        assert_eq!(
            after.1["checks"]["daemon"]["reason"],
            "serve is shutting down"
        );
        assert!(!log.contains("Iroh control listener exited"), "{log}");
    }

    #[cfg(feature = "iroh")]
    #[test]
    fn relay_not_connected_reason_names_every_custom_relay_host_and_port() {
        use thegn_svc::control::iroh::RelayPolicy;

        let policy = RelayPolicy::Custom(vec![
            "https://relay-a.example.test".parse().unwrap(),
            "https://relay-b.example.test:3340".parse().unwrap(),
        ]);
        let reason = super::relay_not_connected_reason(&policy);
        assert!(
            reason.ends_with("(relay-a.example.test:443, relay-b.example.test:3340)"),
            "{reason}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn socket_parent_symlink_refusal_uses_filesystem_type_not_error_text() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        let link = temp.path().join("parent");
        std::fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let actual = control_socket_parent_refusal(&link).expect("symlink parent refusal");
        assert!(crate::user_error_message(&actual).contains("must not be a symlink"));

        let unrelated = temp.path().join("must not be a symlink");
        std::fs::create_dir(&unrelated).unwrap();
        assert!(control_socket_parent_refusal(&unrelated).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn fallback_socket_probe_detects_live_and_refused_endpoints() {
        use std::os::unix::net::UnixListener;

        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        assert!(tmp_fallback_socket_live(&socket));
        drop(listener);
        assert!(!tmp_fallback_socket_live(&socket));
    }

    #[cfg(unix)]
    #[test]
    fn fallback_socket_probe_timeout_preserves_candidate_as_live() {
        let timeout = std::io::Error::new(std::io::ErrorKind::TimedOut, "test probe timeout");
        assert!(fallback_socket_probe_result_is_live(Err(timeout)));
    }

    #[cfg(feature = "iroh")]
    #[test]
    fn direct_pair_startup_hint_uses_runnable_protected_invitation_command() {
        let command = direct_invitation_command(
            std::path::Path::new("/nix/store/dev package/bin/thegn-dev"),
            "work profile",
            "peer-id",
            &["192.0.2.7:4567".into(), "[fd00::1]:4568".into()],
            &[],
            None,
        );
        assert_eq!(
            command,
            "THEGN_CHANNEL=dev '/nix/store/dev package/bin/thegn-dev' --profile 'work profile' pair direct new --endpoint-id 'peer-id' --address '192.0.2.7:4567' --address '[fd00::1]:4568' --scope read --out invite.json"
        );
    }

    #[cfg(feature = "iroh")]
    #[test]
    fn direct_pair_startup_hint_includes_relays_for_relay_only_and_mixed_addresses() {
        let relay_urls = ["https://relay.example.com/".into()];
        let relay_only = direct_invitation_command(
            std::path::Path::new("thegn"),
            "default",
            "peer-id",
            &[],
            &relay_urls,
            None,
        );
        assert!(relay_only.contains("--relay-url 'https://relay.example.com/'"));
        let mixed = direct_invitation_command(
            std::path::Path::new("thegn"),
            "default",
            "peer-id",
            &["192.0.2.7:4567".into()],
            &relay_urls,
            None,
        );
        assert!(mixed.contains("--address '192.0.2.7:4567'"));
        assert!(mixed.contains("--relay-url 'https://relay.example.com/'"));
    }

    #[cfg(feature = "iroh")]
    #[test]
    fn direct_pair_startup_hint_uses_admin_wrapper_with_desktop_scopes() {
        let command = direct_invitation_command(
            std::path::Path::new("/nix/store/thegn/bin/thegn"),
            "default",
            "peer-id",
            &["192.0.2.7:4567".into()],
            &["https://relay.example.com/".into()],
            Some("/bin/thegn-admin"),
        );
        // The exact text also proves there is no store path and no `admin` scope.
        assert_eq!(
            command,
            "'/bin/thegn-admin' --profile 'default' pair direct new --endpoint-id 'peer-id' --address '192.0.2.7:4567' --relay-url 'https://relay.example.com/' --scope read,write,git,exec --label desktop --ttl-mins 10 --out /data/tmp/desktop.invite"
        );
    }

    #[cfg(unix)]
    #[test]
    fn teardown_keeps_a_successor_socket_bound_at_the_same_path() {
        use std::os::unix::net::UnixListener;

        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("daemon.sock");
        let old = UnixListener::bind(&socket).unwrap();
        let bound = BoundSocketFile::capture(&socket);
        // The old listener closes; a successor finds the stale file, unlinks
        // it and binds its own socket at the same path.
        drop(old);
        std::fs::remove_file(&socket).unwrap();
        // A real successor binds well after the old daemon did. The file system
        // may reuse the inode at once and its ctime is coarse (one clock tick),
        // so binding within the same tick would make the two files identical.
        std::thread::sleep(std::time::Duration::from_millis(50));
        let successor = UnixListener::bind(&socket).unwrap();

        assert!(!bound.remove_if_unchanged());
        assert!(
            std::os::unix::net::UnixStream::connect(&socket).is_ok(),
            "old daemon teardown must not strand the successor's socket"
        );

        let own = BoundSocketFile::capture(&socket);
        drop(successor);
        assert!(own.remove_if_unchanged());
        assert!(std::fs::symlink_metadata(&socket).is_err());
    }

    fn lease_test_db(dir: &std::path::Path) -> (Db, std::path::PathBuf) {
        let path = dir.join("leases.sqlite");
        (Db::open_at(&path).unwrap(), path)
    }

    /// THE-4162: a holder that panicked must not stop the heartbeat for good.
    #[test]
    fn heartbeat_survives_poisoned_db_lock() {
        let dir = tempfile::tempdir().unwrap();
        let (db, _path) = lease_test_db(dir.path());
        db.put_daemon(&row("d1", "s", 1)).unwrap();
        let shared: service::SharedDb = Arc::new(std::sync::Mutex::new(db));
        let holder = shared.clone();
        std::thread::spawn(move || {
            let _guard = holder.lock().unwrap();
            panic!("poison the daemon db lock");
        })
        .join()
        .unwrap_err();
        assert!(shared.is_poisoned());

        for now in [5_000, 6_000] {
            heartbeat_once(&shared, "d1", now);
            let db = shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(db.daemons().unwrap()[0].heartbeat_at, now);
        }
    }

    #[test]
    fn lease_pass_retries_when_the_lease_read_fails() {
        let dir = tempfile::tempdir().unwrap();
        let (db, path) = lease_test_db(dir.path());
        db.put_lease("s1", "d1", None, "relay", Some(2_000), 1_000)
            .unwrap();
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch("DROP TABLE session_leases")
            .unwrap();

        let (due, wake) = lease_pass(&db, "d1", 10_000, || 15_000);
        assert!(due.is_empty());
        assert_eq!(
            wake,
            Some(15_000 + LEASE_RETRY_MS),
            "a failed lease read must schedule a retry, not sleep without a deadline"
        );
    }

    #[test]
    fn lease_pass_retries_when_the_reap_fails() {
        let dir = tempfile::tempdir().unwrap();
        let (db, path) = lease_test_db(dir.path());
        db.put_lease("s1", "d1", None, "relay", Some(2_000), 1_000)
            .unwrap();
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER no_reap BEFORE DELETE ON session_leases \
                 BEGIN SELECT RAISE(ABORT, 'reap refused'); END",
            )
            .unwrap();

        let (due, wake) = lease_pass(&db, "d1", 10_000, || 15_000);
        assert!(due.is_empty());
        assert_eq!(wake, Some(15_000 + LEASE_RETRY_MS));
    }

    #[test]
    fn lease_pass_reaps_due_leases_and_wakes_for_the_next() {
        let dir = tempfile::tempdir().unwrap();
        let (db, _path) = lease_test_db(dir.path());
        db.put_lease("s1", "d1", None, "relay", Some(2_000), 1_000)
            .unwrap();
        db.put_lease("s2", "d1", None, "relay", Some(20_000), 1_000)
            .unwrap();

        let (due, wake) = lease_pass(&db, "d1", 10_000, || 10_000);
        assert_eq!(
            due.iter()
                .map(|l| l.session_id.as_str())
                .collect::<Vec<_>>(),
            ["s1"]
        );
        assert_eq!(wake, Some(20_000));
        let (due, wake) = lease_pass(&db, "d1", 10_000, || 10_000);
        assert!(due.is_empty());
        assert_eq!(wake, Some(20_000));
    }

    #[test]
    fn an_armed_schedule_or_producer_keeps_an_otherwise_idle_daemon_busy() {
        assert!(!daemon_busy(0, false));
        assert!(daemon_busy(0, true));
        assert!(daemon_busy(2, false));
        assert!(daemon_busy(1, true));
    }

    #[tokio::test]
    async fn daemon_shutdown_token_latches_before_graceful_shutdown_is_built() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind graceful-shutdown test listener");
        let shutdown = tokio_util::sync::CancellationToken::new();
        shutdown.cancel();

        let graceful = axum::serve(listener, axum::Router::new())
            .with_graceful_shutdown(shutdown.cancelled_owned());
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), graceful).await;
        assert!(
            matches!(result, Ok(Ok(()))),
            "a shutdown canceled before the graceful future is built must still stop serving"
        );
    }

    #[cfg(unix)]
    fn connect_test_app(scope: Option<String>, legacy: bool) -> axum::Router {
        let app = axum::Router::new().route(
            "/health",
            axum::routing::get(|| async { axum::Json(serde_json::json!({ "ok": true })) }),
        );
        let app = match scope {
            Some(scope) => app.merge(scope_router(
                scope,
                crate::channel_state::current().as_str(),
            )),
            None => app,
        };
        if legacy {
            legacy_grpc_fallback(app)
        } else {
            app
        }
    }

    /// What a pre-route daemon (built with tonic's gRPC fallback) answers for an
    /// unknown path: HTTP 200 with an empty, non-JSON body rather than a 404.
    #[cfg(unix)]
    fn legacy_grpc_fallback(app: axum::Router) -> axum::Router {
        app.fallback(|| async { ([(axum::http::header::CONTENT_TYPE, "application/grpc")], "") })
    }

    #[cfg(unix)]
    fn start_connect_test_daemon(
        socket: std::path::PathBuf,
        app: axum::Router,
    ) -> tokio::task::JoinHandle<()> {
        let listener =
            thegn_svc::ipc::IpcListener::Unix(tokio::net::UnixListener::bind(&socket).unwrap());
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<thegn_svc::ipc::IpcConnectInfo>(),
            )
            .await
            .unwrap();
        })
    }

    #[cfg(unix)]
    async fn stop_connect_test_daemon(server: tokio::task::JoinHandle<()>) {
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cli_connect_rejects_foreign_scope_and_accepts_matching_and_legacy_daemons() {
        use thegn_core::config::{Config, DaemonConfig};

        let state = crate::daemon::support::IsolatedState::with_runtime_dir();
        let foreign_socket = state.root().join("foreign.sock");
        let foreign_cfg = Config {
            daemon: DaemonConfig {
                socket: foreign_socket.display().to_string(),
                ..DaemonConfig::default()
            },
            ..Config::default()
        };

        let server = start_connect_test_daemon(
            foreign_socket,
            connect_test_app(Some("v1-foreign".into()), false),
        );
        let error = match crate::cmd::session::connect(&foreign_cfg).await {
            Ok(_) => panic!("CLI connect must refuse a foreign daemon scope"),
            Err(error) => error,
        };
        assert!(format!("{error:#}").contains("different state directory"));
        stop_connect_test_daemon(server).await;

        let local_socket = state.root().join("local.sock");
        let local_cfg = Config {
            daemon: DaemonConfig {
                socket: local_socket.display().to_string(),
                ..DaemonConfig::default()
            },
            ..Config::default()
        };
        let server =
            start_connect_test_daemon(local_socket, connect_test_app(Some(scope_key()), false));
        assert!(crate::cmd::session::connect(&local_cfg).await.is_ok());
        stop_connect_test_daemon(server).await;

        let legacy_socket = state.root().join("legacy.sock");
        let legacy_cfg = Config {
            daemon: DaemonConfig {
                socket: legacy_socket.display().to_string(),
                ..DaemonConfig::default()
            },
            ..Config::default()
        };
        let server = start_connect_test_daemon(legacy_socket, connect_test_app(None, true));
        assert!(crate::cmd::session::connect(&legacy_cfg).await.is_ok());
        stop_connect_test_daemon(server).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn roster_verification_rejects_foreign_and_unscoped_daemons() {
        use thegn_svc::control::client::{ControlAddr, ControlClient};

        let state = crate::daemon::support::IsolatedState::with_runtime_dir();
        let foreign_socket = state.root().join("foreign-roster.sock");
        let server = start_connect_test_daemon(
            foreign_socket.clone(),
            connect_test_app(Some("v1-foreign".into()), false),
        );
        let client = ControlClient::new(ControlAddr::Unix(foreign_socket));
        let scopes = scope_aliases();
        assert!(
            client::verify_local_daemon_for_roster(client, &scopes)
                .await
                .is_err(),
            "a foreign roster cannot prove local session absence"
        );
        stop_connect_test_daemon(server).await;

        let legacy_socket = state.root().join("legacy-roster.sock");
        let server = start_connect_test_daemon(legacy_socket.clone(), connect_test_app(None, true));
        let client = ControlClient::new(ControlAddr::Unix(legacy_socket));
        assert!(
            client::verify_local_daemon_for_roster(client, &scopes)
                .await
                .is_err(),
            "an unscoped legacy daemon cannot prove local session absence"
        );
        stop_connect_test_daemon(server).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_scope_endpoint_matches_and_refuses_foreign_state_directory() {
        use std::os::unix::fs::PermissionsExt as _;
        use thegn_svc::control::client::{ControlAddr, ControlClient};

        let temp = tempfile::Builder::new()
            .prefix("thegn-daemon-scope-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let socket = temp.path().join("daemon.sock");
        let listener =
            thegn_svc::ipc::IpcListener::Unix(tokio::net::UnixListener::bind(&socket).unwrap());
        let app = scope_router("v1-aaa".into(), "dev");
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<thegn_svc::ipc::IpcConnectInfo>(),
            )
            .await
            .unwrap();
        });
        let client = ControlClient::new(ControlAddr::Unix(socket));

        assert_eq!(
            client::check_daemon_scope(&client, &["v1-aaa".into()]).await,
            client::ScopeCheck::Match {
                scope: "v1-aaa".into(),
                channel: Some("dev".into()),
            }
        );
        assert_eq!(
            client::check_daemon_scope(&client, &["v1-bbb".into()]).await,
            client::ScopeCheck::Mismatch {
                scope: "v1-aaa".into(),
                channel: Some("dev".into()),
            }
        );
        let raw = client
            .call_raw("GET", SCOPE_PATH, None)
            .await
            .expect("scope route answers");
        assert_eq!(raw["channel"], serde_json::json!("dev"));
        assert_eq!(
            client::daemon_channel(&client).await.as_deref(),
            Some("dev")
        );

        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());

        // An older Unix app merged the HTTP router with tonic's router. Its
        // fallback returns HTTP 200 with an empty gRPC response for an
        // unknown path, so an older daemon reports a protocol parse error,
        // not an HTTP 404.
        let legacy_socket = temp.path().join("legacy-daemon.sock");
        let legacy_listener = thegn_svc::ipc::IpcListener::Unix(
            tokio::net::UnixListener::bind(&legacy_socket).unwrap(),
        );
        let legacy_app = legacy_grpc_fallback(axum::Router::new());
        let legacy_server = tokio::spawn(async move {
            axum::serve(
                legacy_listener,
                legacy_app.into_make_service_with_connect_info::<thegn_svc::ipc::IpcConnectInfo>(),
            )
            .await
            .unwrap();
        });
        let legacy_client = ControlClient::new(ControlAddr::Unix(legacy_socket));

        assert_eq!(
            client::check_daemon_scope(&legacy_client, &["v1-aaa".into()]).await,
            client::ScopeCheck::Unknown
        );

        legacy_server.abort();
        assert!(legacy_server.await.unwrap_err().is_cancelled());
    }

    #[cfg(unix)]
    #[test]
    fn raw_unix_state_paths_keep_endpoint_and_scope_identity_distinct() {
        use std::os::unix::ffi::OsStrExt as _;

        let first = std::path::Path::new(std::ffi::OsStr::from_bytes(b"/s/\xff"));
        let second = std::path::Path::new(std::ffi::OsStr::from_bytes(b"/s/\xfe"));
        assert_eq!(first.to_string_lossy(), second.to_string_lossy());
        assert_ne!(scope_key_for(first), scope_key_for(second));
        assert_ne!(
            private_tmp_socket_path(first, 1000),
            private_tmp_socket_path(second, 1000)
        );
        let short_dir = std::path::Path::new("/tmp");
        assert_ne!(
            thegn_core::config_daemon::short_socket_path(short_dir, first),
            thegn_core::config_daemon::short_socket_path(short_dir, second)
        );
    }

    #[cfg(unix)]
    #[test]
    fn private_tmp_socket_names_include_uid_and_state_hash_without_state_dir() {
        let a = private_tmp_socket_path(std::path::Path::new("/state/one"), 1000);
        let b = private_tmp_socket_path(std::path::Path::new("/state/two"), 1000);
        let other_uid = private_tmp_socket_path(std::path::Path::new("/state/one"), 1001);
        assert!(a.starts_with("/tmp"));
        assert!(a.to_string_lossy().contains("thegn-1000-"));
        assert_ne!(
            a, b,
            "distinct state dirs must not share a control directory"
        );
        assert_ne!(
            a, other_uid,
            "distinct effective uids must not share a control directory"
        );
        assert!(!a.starts_with("/state/one"));
    }

    #[cfg(unix)]
    #[test]
    fn missing_private_runtime_uses_uid_scoped_tmp_socket() {
        let state = std::path::Path::new("/isolated/state/thegn");
        let socket = socket_path_for(
            &thegn_core::config::DaemonConfig::default(),
            None,
            state,
            4242,
            None,
        );
        assert_eq!(socket, private_tmp_socket_path(state, 4242));
        assert!(socket.to_string_lossy().starts_with("/tmp/thegn-4242-"));
        assert!(!socket.starts_with(state));
    }

    #[cfg(unix)]
    #[test]
    fn runtime_sockets_are_scoped_to_the_state_root() {
        let config = thegn_core::config::DaemonConfig::default();
        let first = socket_path_for(
            &config,
            Some("/run/user/1000"),
            std::path::Path::new("/state/one"),
            1000,
            None,
        );
        let second = socket_path_for(
            &config,
            Some("/run/user/1000"),
            std::path::Path::new("/state/two"),
            1000,
            None,
        );
        let legacy =
            thegn_core::config_daemon::legacy_runtime_socket_path(Some("/run/user/1000")).unwrap();
        assert_ne!(first, second);
        assert_ne!(first, legacy);
        assert_ne!(second, legacy);
    }

    #[test]
    fn runtime_socket_key_is_the_shared_scope_identity() {
        let config = thegn_core::config::DaemonConfig::default();
        let state = std::path::Path::new("/state/one");
        let other = std::path::Path::new("/state/two");
        let socket = socket_path_for(&config, Some("/run/user/1000"), state, 1000, None);
        let key = thegn_core::config_daemon::state_endpoint_key(state);
        assert_eq!(
            socket,
            std::path::PathBuf::from("/run/user/1000")
                .join("thegn")
                .join(&key)
                .join("daemon.sock"),
            "the runtime endpoint must be keyed by the state identity"
        );
        let scope = scope_key_for(state);
        assert_eq!(
            key,
            &scope[3..35],
            "endpoint key and registry scope share one digest"
        );
        // The derived endpoint stays distinct per state root on every platform,
        // including the Windows named-pipe derivation.
        assert_ne!(
            thegn_svc::ipc::IpcEndpoint::for_socket_path(&socket),
            thegn_svc::ipc::IpcEndpoint::for_socket_path(&socket_path_for(
                &config,
                Some("/run/user/1000"),
                other,
                1000,
                None,
            )),
        );
    }

    #[cfg(unix)]
    #[test]
    fn existing_private_fallback_directory_must_have_private_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let td = tempfile::tempdir().unwrap();
        let parent = td.path().join("thegn-fallback");
        std::fs::create_dir(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let socket = parent.join("daemon.sock");
        assert!(validate_private_fallback_parent(&socket).is_err());
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(validate_private_fallback_parent(&socket).is_ok());
    }

    #[test]
    fn legacy_socket_decision_covers_absent_stale_and_live() {
        assert_eq!(
            legacy_socket_decision(true, Some(std::io::ErrorKind::ConnectionRefused)),
            LegacySocketState::Stale
        );
        assert_eq!(legacy_socket_decision(true, None), LegacySocketState::Live);
        assert_eq!(
            legacy_socket_decision(true, Some(std::io::ErrorKind::PermissionDenied)),
            LegacySocketState::Live
        );
        assert_eq!(
            legacy_socket_decision(true, Some(std::io::ErrorKind::WouldBlock)),
            LegacySocketState::Live
        );
        assert_eq!(
            legacy_socket_decision(false, Some(std::io::ErrorKind::ConnectionRefused)),
            LegacySocketState::Absent
        );
    }

    #[cfg(unix)]
    #[test]
    fn legacy_runtime_socket_cleanup_decision_only_removes_absent_or_stale_sockets() {
        assert!(!legacy_runtime_socket_should_remove(
            false,
            false,
            Some(std::io::ErrorKind::NotFound)
        ));
        assert!(legacy_runtime_socket_should_remove(
            true,
            true,
            Some(std::io::ErrorKind::ConnectionRefused)
        ));
        assert!(!legacy_runtime_socket_should_remove(true, true, None));
        assert!(!legacy_runtime_socket_should_remove(
            true,
            false,
            Some(std::io::ErrorKind::ConnectionRefused)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn socket_usable_decision_checks_legacy_private_tmp_and_runtime_paths() {
        let legacy = std::path::Path::new("/state/thegn/run/daemon.sock");
        let state = std::path::Path::new("/home/user/.local/state/thegn");
        let tmp_socket = private_tmp_socket_path(state, 1000);
        let hash = tmp_socket
            .parent()
            .and_then(std::path::Path::file_name)
            .and_then(std::ffi::OsStr::to_str)
            .and_then(|name| name.rsplit_once('-').map(|(_, hash)| hash))
            .unwrap();
        assert_eq!(hash.len(), 32);
        assert!(hash.bytes().all(|byte| byte.is_ascii_hexdigit()));
        let runtime_socket = std::path::Path::new(
            "/run/user/1000/thegn/0123456789abcdef0123456789abcdef/daemon.sock",
        );
        let absent = |_: &std::path::Path| None;
        assert!(!socket_usable_decision(
            LegacySocketState::Live,
            std::path::Path::new("/run/user/1000/thegn/daemon.sock"),
            legacy,
            &tmp_socket,
            false,
            &absent,
        ));
        assert!(!socket_usable_decision(
            LegacySocketState::Absent,
            legacy,
            legacy,
            &tmp_socket,
            false,
            &absent,
        ));

        let tmp_probe = |path: &std::path::Path| match path {
            p if p == std::path::Path::new("/tmp") => Some(DirMeta {
                is_dir: true,
                is_symlink: false,
                owned: false,
                mode: 0o1777,
            }),
            _ => None,
        };
        assert!(socket_usable_decision(
            LegacySocketState::Absent,
            &tmp_socket,
            legacy,
            &tmp_socket,
            false,
            &tmp_probe,
        ));

        let bad_mode_probe = |path: &std::path::Path| {
            (path == tmp_socket.parent().unwrap()).then_some(DirMeta {
                is_dir: true,
                is_symlink: false,
                owned: true,
                mode: 0o755,
            })
        };
        assert!(socket_usable_decision(
            LegacySocketState::Absent,
            &tmp_socket,
            legacy,
            &tmp_socket,
            false,
            &bad_mode_probe,
        ));
        let foreign_probe = |path: &std::path::Path| {
            (path == tmp_socket.parent().unwrap()).then_some(DirMeta {
                is_dir: true,
                is_symlink: false,
                owned: false,
                mode: 0o700,
            })
        };
        assert!(socket_usable_decision(
            LegacySocketState::Absent,
            &tmp_socket,
            legacy,
            &tmp_socket,
            false,
            &foreign_probe,
        ));

        let runtime_dir = std::path::Path::new("/run/user/1000");
        let runtime_parent = runtime_socket.parent().unwrap();
        let runtime_shared = runtime_parent.parent().unwrap();
        let runtime_probe = |path: &std::path::Path| {
            (path == runtime_dir).then_some(DirMeta {
                is_dir: true,
                is_symlink: false,
                owned: true,
                mode: 0o700,
            })
        };
        assert!(socket_usable_decision(
            LegacySocketState::Absent,
            runtime_socket,
            legacy,
            &tmp_socket,
            false,
            &runtime_probe,
        ));

        let secure_runtime_tree = |path: &std::path::Path| {
            [runtime_parent, runtime_shared, runtime_dir]
                .contains(&path)
                .then_some(DirMeta {
                    is_dir: true,
                    is_symlink: false,
                    owned: true,
                    mode: 0o700,
                })
        };
        assert!(socket_usable_decision(
            LegacySocketState::Absent,
            runtime_socket,
            legacy,
            &tmp_socket,
            false,
            &secure_runtime_tree,
        ));
        let public_but_not_writable_thegn = |path: &std::path::Path| {
            if path == runtime_shared {
                Some(DirMeta {
                    is_dir: true,
                    is_symlink: false,
                    owned: true,
                    mode: 0o755,
                })
            } else if path == runtime_dir {
                Some(DirMeta {
                    is_dir: true,
                    is_symlink: false,
                    owned: true,
                    mode: 0o700,
                })
            } else {
                None
            }
        };
        assert!(socket_usable_decision(
            LegacySocketState::Absent,
            runtime_socket,
            legacy,
            &tmp_socket,
            false,
            &public_but_not_writable_thegn,
        ));
        let group_writable_thegn = |path: &std::path::Path| {
            if path == runtime_shared {
                Some(DirMeta {
                    is_dir: true,
                    is_symlink: false,
                    owned: true,
                    mode: 0o775,
                })
            } else if path == runtime_dir {
                Some(DirMeta {
                    is_dir: true,
                    is_symlink: false,
                    owned: true,
                    mode: 0o700,
                })
            } else {
                None
            }
        };
        assert!(!socket_usable_decision(
            LegacySocketState::Absent,
            runtime_socket,
            legacy,
            &tmp_socket,
            false,
            &group_writable_thegn,
        ));
        let foreign_thegn = |path: &std::path::Path| {
            if path == runtime_shared {
                Some(DirMeta {
                    is_dir: true,
                    is_symlink: false,
                    owned: false,
                    mode: 0o700,
                })
            } else {
                secure_runtime_tree(path)
            }
        };
        assert!(!socket_usable_decision(
            LegacySocketState::Absent,
            runtime_socket,
            legacy,
            &tmp_socket,
            false,
            &foreign_thegn,
        ));
        let symlinked_thegn = |path: &std::path::Path| {
            if path == runtime_shared {
                Some(DirMeta {
                    is_dir: true,
                    is_symlink: true,
                    owned: true,
                    mode: 0o700,
                })
            } else {
                secure_runtime_tree(path)
            }
        };
        assert!(!socket_usable_decision(
            LegacySocketState::Absent,
            runtime_socket,
            legacy,
            &tmp_socket,
            false,
            &symlinked_thegn,
        ));
    }

    #[cfg(unix)]
    #[test]
    fn tmp_fallback_unusable_parent_is_usable_by_relocation() {
        let legacy = std::path::Path::new("/state/thegn/run/daemon.sock");
        let state = std::path::Path::new("/state/thegn");
        let socket = private_tmp_socket_path(state, 1000);
        let foreign_parent = |path: &std::path::Path| {
            (path == socket.parent().unwrap()).then_some(DirMeta {
                is_dir: true,
                is_symlink: false,
                owned: false,
                mode: 0o700,
            })
        };
        assert!(socket_usable_decision(
            LegacySocketState::Absent,
            &socket,
            legacy,
            &socket,
            false,
            &foreign_parent,
        ));
    }

    fn row(id: &str, scope: &str, pid: i64) -> DaemonRow {
        DaemonRow {
            daemon_id: id.into(),
            pid,
            scope: scope.into(),
            endpoint: format!("/run/{id}.sock"),
            tcp_addr: None,
            control_origin: None,
            hostname: "h".into(),
            version: "0".into(),
            started_at: 0,
            heartbeat_at: 0,
        }
    }

    #[test]
    fn daemon_registry_persists_effective_advertised_origin() {
        let serve = thegn_core::config::ServeConfig {
            topology: thegn_core::config::ServeTopology::TlsTerminated,
            advertise_host: "cli-override.example".into(),
            advertise_port: 8443,
            ..Default::default()
        };
        let transport = serve.resolve_transport(None, false).unwrap();
        assert_eq!(
            registry_control_origin(&transport, 5380),
            "https://cli-override.example:8443"
        );
    }

    /// The boot sweep removes exactly the same-scope rows whose pid is dead:
    /// a live same-scope daemon and any other scope's rows (even dead ones —
    /// their own next boot sweeps them) are kept.
    #[test]
    fn boot_sweep_removes_only_same_scope_dead_daemons() {
        let rows = vec![
            row("dead-same", "v1-scope-a", 11),
            row("alive-same", "v1-scope-a", 22),
            row("dead-legacy", "/scope/a", 44),
            row("dead-other", "/scope/b", 33),
        ];
        let alive = |pid: i64| pid == 22;
        assert_eq!(
            boot_sweep_targets(&rows, "v1-scope-a", Some("/scope/a"), alive),
            vec!["dead-same".to_string(), "dead-legacy".to_string()]
        );
        // Nothing dead in-scope ⇒ nothing swept.
        assert!(boot_sweep_targets(&rows, "v1-scope-c", Some("/scope/c"), alive).is_empty());
        // Invalid UTF-8 state paths cannot match rows from the lossy legacy scheme.
        assert!(boot_sweep_targets(&rows, "v1-scope-c", None, alive).is_empty());
    }

    /// A hard-stopped daemon's row can carry the pid its successor was handed.
    #[test]
    fn boot_sweep_treats_a_row_under_our_own_pid_as_dead() {
        let own = i64::from(std::process::id());
        let rows = vec![row("predecessor", "v1-scope-a", own)];
        assert_eq!(
            boot_sweep_targets(&rows, "v1-scope-a", None, pid_alive),
            vec!["predecessor".to_string()]
        );
        assert!(!live_legacy_scope_daemon(
            &rows,
            Some("v1-scope-a"),
            pid_alive
        ));
    }

    #[test]
    fn live_legacy_scope_row_blocks_startup() {
        let rows = vec![
            row("old-live", "/state/a", 22),
            row("old-dead", "/state/a", 11),
        ];
        let alive = |pid: i64| pid == 22;
        assert!(live_legacy_scope_daemon(&rows, Some("/state/a"), alive));
        assert!(!live_legacy_scope_daemon(&rows, Some("/state/b"), alive));
        assert!(!live_legacy_scope_daemon(&rows, None, alive));
    }

    fn scoped_registry_fixture() -> Db {
        let db = Db::open_memory().unwrap();
        for n in 0..3_000 {
            db.put_daemon(&row(
                &format!("other{n}"),
                &format!("/other/{n}"),
                30_000 + n,
            ))
            .unwrap();
        }
        db.put_daemon(&row("cur", "v1-scope-a", 11)).unwrap();
        db.put_daemon(&row("leg", "/scope/a", 22)).unwrap();
        db
    }

    #[test]
    fn scoped_registry_rows_reads_only_current_and_legacy_scopes() {
        let db = scoped_registry_fixture();
        let ids = |rows: Vec<DaemonRow>| {
            let mut ids = rows
                .into_iter()
                .map(|row| row.daemon_id)
                .collect::<Vec<_>>();
            ids.sort();
            ids
        };

        assert_eq!(
            ids(scoped_registry_rows(&db, "v1-scope-a", Some("/scope/a"))
                .unwrap()
                .rows),
            vec!["cur".to_string(), "leg".to_string()]
        );
        assert_eq!(
            ids(scoped_registry_rows(&db, "v1-scope-a", None).unwrap().rows),
            vec!["cur".to_string()]
        );
        assert_eq!(
            ids(scoped_registry_rows(&db, "v1-scope-a", Some("v1-scope-a"))
                .unwrap()
                .rows),
            vec!["cur".to_string()]
        );
    }

    #[test]
    fn scoped_registry_rows_feed_the_same_boot_decisions() {
        let db = scoped_registry_fixture();
        let rows = scoped_registry_rows(&db, "v1-scope-a", Some("/scope/a"))
            .unwrap()
            .rows;

        assert_eq!(
            boot_sweep_targets(&rows, "v1-scope-a", Some("/scope/a"), |pid| pid == 22),
            vec!["cur".to_string()]
        );
        assert!(live_legacy_scope_daemon(&rows, Some("/scope/a"), |pid| pid == 22));
    }

    #[test]
    fn scoped_registry_rows_caps_each_scope_newest_first() {
        let db = Db::open_memory().unwrap();
        for n in 1..=MAX_SCOPE_REGISTRY_ROWS + 10 {
            let id = format!("legacy-{n:03}");
            db.put_daemon(&DaemonRow {
                heartbeat_at: n as i64,
                ..row(&id, "/scope/a", 1)
            })
            .unwrap();
        }
        for n in 0..3 {
            db.put_daemon(&row(&format!("current-{n}"), "v1-scope-a", 1))
                .unwrap();
        }

        let registry = scoped_registry_rows(&db, "v1-scope-a", Some("/scope/a")).unwrap();
        assert_eq!(registry.rows.len(), 3 + MAX_SCOPE_REGISTRY_ROWS);
        assert!(registry.legacy_truncated);
        assert!(
            registry
                .rows
                .iter()
                .any(|row| row.daemon_id == "legacy-266")
        );
        assert!(
            !registry
                .rows
                .iter()
                .any(|row| row.daemon_id == "legacy-001")
        );

        for legacy_scope in [None, Some("v1-scope-a")] {
            let registry = scoped_registry_rows(&db, "v1-scope-a", legacy_scope).unwrap();
            assert_eq!(registry.rows.len(), 3);
            assert!(!registry.legacy_truncated);
        }

        let exact_db = Db::open_memory().unwrap();
        for n in 1..=MAX_SCOPE_REGISTRY_ROWS {
            let id = format!("exact-{n:03}");
            exact_db
                .put_daemon(&DaemonRow {
                    heartbeat_at: n as i64,
                    ..row(&id, "/scope/exact", 1)
                })
                .unwrap();
        }
        let exact =
            scoped_registry_rows(&exact_db, "v1-scope-exact", Some("/scope/exact")).unwrap();
        assert!(!exact.legacy_truncated);
    }

    #[test]
    fn startup_registry_block_refuses_a_truncated_legacy_registry() {
        let registry = ScopedRegistry {
            rows: vec![row("old-dead", "/state/a", 11)],
            legacy_truncated: true,
        };
        let reason = startup_registry_block(&registry, Some("/state/a"), |pid| pid == 22).unwrap();
        assert!(reason.contains("more legacy rows"));
        assert_eq!(
            startup_registry_block(
                &ScopedRegistry {
                    legacy_truncated: false,
                    ..registry
                },
                Some("/state/a"),
                |pid| pid == 22
            ),
            None
        );
    }

    #[test]
    fn startup_registry_block_sweeps_a_bounded_batch_of_dead_legacy_rows() {
        let db = Db::open_memory().unwrap();
        // Fresh heartbeats: expired rows are purged oldest-first before the
        // legacy sweep and would otherwise leave a different remainder.
        let base = now_ms();
        for n in 1..=MAX_SCOPE_REGISTRY_ROWS + 10 {
            let id = format!("legacy-{n:03}");
            db.put_daemon(&DaemonRow {
                heartbeat_at: base + n as i64,
                ..row(&id, "/state/a", 11)
            })
            .unwrap();
        }

        let block =
            startup_registry_block_after_sweep(&db, "v1-state-a", Some("/state/a"), |_| false)
                .unwrap();

        assert_eq!(
            block, None,
            "a truncated legacy scope containing only dead rows should sweep its newest window and allow startup once the remaining scope fits"
        );
        let remaining = db.daemons_in_scope("/state/a").unwrap();
        assert_eq!(remaining.len(), 10);
        assert!(
            remaining
                .iter()
                .all(|row| row.daemon_id.starts_with("legacy-0"))
        );
    }

    #[test]
    fn expired_scope_registry_purge_is_bounded_and_clears_only_expired_scope_leases() {
        let db = Db::open_memory().unwrap();
        for n in 0..MAX_SCOPE_REGISTRY_ROWS + 3 {
            let id = format!("expired-{n:03}");
            db.put_daemon(&DaemonRow {
                heartbeat_at: 0,
                ..row(&id, "/state/a", 11)
            })
            .unwrap();
            db.put_lease(&id, &id, None, "relay", Some(i64::MAX), 0)
                .unwrap();
        }
        db.put_daemon(&DaemonRow {
            heartbeat_at: now_ms(),
            ..row("fresh", "v1-scope-a", 12)
        })
        .unwrap();
        db.put_daemon(&DaemonRow {
            heartbeat_at: 0,
            ..row("other-scope", "/state/b", 13)
        })
        .unwrap();
        db.put_lease(
            "other-scope",
            "other-scope",
            None,
            "relay",
            Some(i64::MAX),
            0,
        )
        .unwrap();

        purge_expired_scope_rows(&db, "v1-scope-a", Some("/state/a"), &|_| false).unwrap();

        let legacy_rows = db.daemons_in_scope("/state/a").unwrap();
        assert_eq!(legacy_rows.len(), 3);
        assert!(
            legacy_rows
                .iter()
                .all(|row| row.daemon_id.starts_with("expired-"))
        );
        assert!(
            db.daemons_in_scope("v1-scope-a")
                .unwrap()
                .iter()
                .any(|row| row.daemon_id == "fresh")
        );
        assert_eq!(db.daemons_in_scope("/state/b").unwrap().len(), 1);
        assert_eq!(db.leases("expired-000").unwrap().len(), 0);
        assert_eq!(db.leases("other-scope").unwrap().len(), 1);
    }

    #[test]
    fn startup_registry_check_purges_expired_rows_before_liveness_decisions() {
        let db = Db::open_memory().unwrap();
        for n in 0..2 {
            let id = format!("expired-{n}");
            db.put_daemon(&DaemonRow {
                heartbeat_at: 0,
                ..row(&id, "/state/a", 11)
            })
            .unwrap();
            db.put_lease(&id, &id, None, "relay", Some(i64::MAX), 0)
                .unwrap();
        }

        let block =
            startup_registry_block_after_sweep(&db, "v1-state-a", Some("/state/a"), |_| false)
                .unwrap();

        assert_eq!(block, None);
        assert!(db.daemons_in_scope("/state/a").unwrap().is_empty());
        assert_eq!(db.leases("expired-0").unwrap().len(), 0);
        assert_eq!(db.leases("expired-1").unwrap().len(), 0);
    }

    #[test]
    fn startup_keeps_expired_registry_evidence_for_a_live_daemon() {
        let db = Db::open_memory().unwrap();
        db.put_daemon(&DaemonRow {
            heartbeat_at: 0,
            ..row("stalled-owner", "v1-state-a", 22)
        })
        .unwrap();

        purge_expired_scope_rows(&db, "v1-state-a", None, &|pid| pid == 22).unwrap();

        assert_eq!(db.daemons_in_scope("v1-state-a").unwrap().len(), 1);
    }

    #[test]
    fn startup_purges_an_expired_row_under_our_own_pid_but_not_another_live_pid() {
        let db = Db::open_memory().unwrap();
        db.put_daemon(&DaemonRow {
            heartbeat_at: 0,
            ..row("predecessor", "v1-state-a", i64::from(std::process::id()))
        })
        .unwrap();
        db.put_lease("s1", "predecessor", None, "relay", Some(i64::MAX), 0)
            .unwrap();

        // Seen from a different process, the row's pid is another live one.
        let other_process = std::process::id() + 1;
        purge_expired_scope_rows(&db, "v1-state-a", None, &|pid| {
            DaemonRow::other_process_alive(pid, other_process, crate::platform::pid_alive)
        })
        .unwrap();
        assert_eq!(db.daemons_in_scope("v1-state-a").unwrap().len(), 1);

        // Seen from this process, it is a predecessor's.
        purge_expired_scope_rows(&db, "v1-state-a", None, &pid_alive).unwrap();
        assert!(db.daemons_in_scope("v1-state-a").unwrap().is_empty());
        assert!(db.leases("predecessor").unwrap().is_empty());
    }

    #[test]
    fn startup_registry_block_keeps_the_live_legacy_refusal() {
        let registry = ScopedRegistry {
            rows: vec![row("old-live", "/state/a", 22)],
            legacy_truncated: false,
        };
        let reason = startup_registry_block(&registry, Some("/state/a"), |pid| pid == 22).unwrap();
        assert!(reason.contains("pre-upgrade daemon is still registered"));
        let truncated = ScopedRegistry {
            legacy_truncated: true,
            ..registry
        };
        let reason = startup_registry_block(&truncated, Some("/state/a"), |pid| pid == 22).unwrap();
        assert!(reason.contains("pre-upgrade daemon is still registered"));
    }

    #[test]
    fn scope_aliases_include_legacy_utf8_path() {
        let state_dir = thegn_core::util::xdg_state_home().join("thegn");
        let aliases = scope_aliases();
        assert_eq!(aliases[0], scope_key_for(&state_dir));
        assert_eq!(aliases.get(1).map(String::as_str), state_dir.to_str());
        assert_eq!(
            aliases.len(),
            if state_dir.to_str().is_some() { 2 } else { 1 }
        );
    }

    /// The idle-exit janitor arms only for a plain pane daemon: `0` = never,
    /// and serve mode is always exempt (the TCP listener must keep serving
    /// thin clients that haven't connected yet).
    #[test]
    fn idle_exit_only_arms_for_a_plain_daemon() {
        assert_eq!(
            idle_exit_window(1800, false),
            Some(std::time::Duration::from_secs(1800))
        );
        assert_eq!(idle_exit_window(0, false), None, "0 = never");
        assert_eq!(idle_exit_window(1800, true), None, "serve never idle-exits");
        assert_eq!(idle_exit_window(0, true), None);
    }

    #[test]
    fn serving_daemon_does_not_reap_relay_leases() {
        assert!(lease_reaper_enabled(false));
        assert!(!lease_reaper_enabled(true));
    }

    #[test]
    fn server_lease_policy_is_untimed_but_local_grace_is_preserved() {
        assert_eq!(effective_lease_grace_secs(900, true), 0);
        assert_eq!(effective_lease_grace_secs(900, false), 900);
    }

    #[test]
    fn compose_guard_protects_custom_socket_parent() {
        let temp = tempfile::tempdir().unwrap();
        let control_dir = temp.path().join("ctl");
        let config = thegn_core::config::DaemonConfig {
            socket: control_dir.join("daemon.sock").display().to_string(),
            ..Default::default()
        };

        let guard = compose_guard(&config);

        assert!(guard.protected.contains(&control_dir));
    }

    #[cfg(unix)]
    #[test]
    fn tmp_fallback_resolver_keeps_the_predictable_path_when_absent_or_private() {
        let predictable = std::path::Path::new("/tmp/thegn-1000-key/daemon.sock");
        let absent = |_: &std::path::Path| None;
        assert_eq!(
            relocated_private_tmp(predictable, 1000, "key", None, &absent),
            predictable
        );
        let private = |path: &std::path::Path| {
            (path == predictable.parent().unwrap()).then_some(DirMeta {
                is_dir: true,
                is_symlink: false,
                owned: true,
                mode: 0o700,
            })
        };
        assert_eq!(
            relocated_private_tmp(predictable, 1000, "key", None, &private),
            predictable
        );
    }

    #[cfg(unix)]
    #[test]
    fn tmp_fallback_resolver_does_not_read_locator_for_a_private_parent() {
        let predictable = std::path::Path::new("/tmp/thegn-1000-key/daemon.sock");
        let private_parent = |path: &std::path::Path| {
            (path == predictable.parent().unwrap()).then_some(DirMeta {
                is_dir: true,
                is_symlink: false,
                owned: true,
                mode: 0o700,
            })
        };
        let read = std::cell::Cell::new(false);

        let socket = private_tmp_socket_resolved_with(
            1000,
            "key",
            predictable,
            || {
                read.set(true);
                None
            },
            &private_parent,
        );

        assert_eq!(socket, predictable);
        assert!(
            !read.get(),
            "a private predictable parent skips locator I/O"
        );
    }

    #[cfg(unix)]
    #[test]
    fn tmp_fallback_resolver_preserves_explicit_predictable_socket() {
        let predictable = std::path::Path::new("/tmp/thegn-1000-key/daemon.sock");
        let implicit = thegn_core::config::DaemonConfig::default();
        let explicit = thegn_core::config::DaemonConfig {
            socket: predictable.display().to_string(),
            ..Default::default()
        };

        assert!(is_implicit_private_tmp_fallback(
            &implicit,
            predictable,
            predictable
        ));
        assert!(!is_implicit_private_tmp_fallback(
            &explicit,
            predictable,
            predictable
        ));
    }

    #[cfg(unix)]
    #[test]
    fn tmp_fallback_resolver_uses_a_valid_locator_when_the_predictable_dir_is_foreign() {
        let tmp = tempfile::Builder::new()
            .prefix("tg")
            .tempdir_in("/tmp")
            .unwrap();
        let euid = 1000;
        let key = "0123456789abcdef0123456789abcdef";
        let name = format!("thegn-{euid}-{key}-0123456789abcdef0123456789abcdef");
        let predictable = tmp
            .path()
            .join(format!("thegn-{euid}-{key}"))
            .join("daemon.sock");
        let relocated = tmp.path().join(&name);
        let probe = |path: &std::path::Path| {
            if path == predictable.parent().unwrap() {
                Some(DirMeta {
                    is_dir: true,
                    is_symlink: false,
                    owned: false,
                    mode: 0o700,
                })
            } else if path == relocated {
                Some(DirMeta {
                    is_dir: true,
                    is_symlink: false,
                    owned: true,
                    mode: 0o700,
                })
            } else {
                None
            }
        };
        assert_eq!(
            relocated_private_tmp(&predictable, euid, key, Some(&name), &probe),
            relocated.join("daemon.sock")
        );
        for bad_parent in [
            DirMeta {
                is_dir: true,
                is_symlink: false,
                owned: true,
                mode: 0o755,
            },
            DirMeta {
                is_dir: true,
                is_symlink: true,
                owned: true,
                mode: 0o700,
            },
        ] {
            let probe = |path: &std::path::Path| {
                if path == predictable.parent().unwrap() {
                    Some(bad_parent)
                } else if path == relocated {
                    Some(DirMeta {
                        is_dir: true,
                        is_symlink: false,
                        owned: true,
                        mode: 0o700,
                    })
                } else {
                    None
                }
            };
            assert_eq!(
                relocated_private_tmp(&predictable, euid, key, Some(&name), &probe),
                relocated.join("daemon.sock")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn tmp_fallback_resolver_rejects_bad_locator_names_and_dirs() {
        let tmp = tempfile::Builder::new()
            .prefix("tg")
            .tempdir_in("/tmp")
            .unwrap();
        let euid = 1000;
        let key = "0123456789abcdef0123456789abcdef";
        let valid = format!("thegn-{euid}-{key}-0123456789abcdef0123456789abcdef");
        let predictable = tmp
            .path()
            .join(format!("thegn-{euid}-{key}"))
            .join("daemon.sock");
        let invalid = [
            format!("thegn-1001-{key}-0123456789abcdef0123456789abcdef"),
            format!("thegn-{euid}-wrong-0123456789abcdef0123456789abcdef"),
            format!("thegn-{euid}-{key}-0123456789abcdef0123456789abcde"),
            format!("thegn-{euid}-{key}-0123456789abcdef0123456789abcdef0"),
            format!("thegn-{euid}-{key}-0123456789abcdef0123456789ABCDEf"),
            "../x".to_owned(),
            format!("{valid}/x"),
            format!("{valid}-"),
            format!("{valid}é"),
            String::new(),
        ];
        let foreign_predictable = |_: &std::path::Path| {
            Some(DirMeta {
                is_dir: true,
                is_symlink: false,
                owned: false,
                mode: 0o700,
            })
        };
        for name in invalid {
            assert_eq!(
                relocated_private_tmp(&predictable, euid, key, Some(&name), &foreign_predictable),
                predictable,
                "bad locator name must fail closed: {name:?}"
            );
        }
        let relocated = tmp.path().join(&valid);
        for sibling in [
            Some(DirMeta {
                is_dir: true,
                is_symlink: false,
                owned: false,
                mode: 0o700,
            }),
            Some(DirMeta {
                is_dir: true,
                is_symlink: false,
                owned: true,
                mode: 0o755,
            }),
            Some(DirMeta {
                is_dir: true,
                is_symlink: true,
                owned: true,
                mode: 0o700,
            }),
            None,
        ] {
            let probe = |path: &std::path::Path| {
                if path == predictable.parent().unwrap() {
                    Some(DirMeta {
                        is_dir: true,
                        is_symlink: false,
                        owned: false,
                        mode: 0o700,
                    })
                } else if path == relocated {
                    sibling
                } else {
                    None
                }
            };
            assert_eq!(
                relocated_private_tmp(&predictable, euid, key, Some(&valid), &probe),
                predictable
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn tmp_fallback_locator_read_refuses_symlinks_wrong_mode_and_oversize() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::Builder::new()
            .prefix("tg")
            .tempdir_in("/tmp")
            .unwrap();
        let locator = temp.path().join("locator");
        let name = "thegn-1000-0123456789abcdef0123456789abcdef-0123456789abcdef0123456789abcdef";
        std::fs::write(&locator, format!("{name}\n")).unwrap();
        std::fs::set_permissions(&locator, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            read_tmp_fallback_locator_at(&locator).as_deref(),
            Some(name)
        );

        let link = temp.path().join("link");
        thegn_core::fsperm::create_symlink(&locator, &link, false).unwrap();
        assert_eq!(read_tmp_fallback_locator_at(&link), None);

        std::fs::set_permissions(&locator, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(read_tmp_fallback_locator_at(&locator), None);
        std::fs::set_permissions(&locator, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&locator, vec![b'a'; 129]).unwrap();
        assert_eq!(read_tmp_fallback_locator_at(&locator), None);
        std::fs::write(&locator, [0xff, b'\n']).unwrap();
        assert_eq!(read_tmp_fallback_locator_at(&locator), None);
    }

    #[cfg(unix)]
    #[test]
    fn tmp_fallback_allocator_routes_around_a_foreign_predictable_dir() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        let tmp = tempfile::Builder::new()
            .prefix("tg")
            .tempdir_in("/tmp")
            .unwrap();
        let state = tempfile::Builder::new()
            .prefix("tg")
            .tempdir_in("/tmp")
            .unwrap();
        let state_dir = state.path();
        let key = thegn_core::config_daemon::state_endpoint_key(state_dir);
        let predictable = tmp.path().join(format!("thegn-{}-{key}", effective_uid()));
        std::fs::create_dir(&predictable).unwrap();
        std::fs::set_permissions(&predictable, std::fs::Permissions::from_mode(0o755)).unwrap();

        let socket =
            allocate_private_tmp_fallback_in(tmp.path(), state_dir, effective_uid()).unwrap();
        let parent = socket.parent().unwrap();
        assert!(
            parent
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&format!("thegn-{}-{key}-", effective_uid()))
        );
        let metadata = std::fs::symlink_metadata(parent).unwrap();
        assert!(metadata.is_dir() && !metadata.file_type().is_symlink());
        assert_eq!(metadata.uid(), effective_uid());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
        let locator = state_dir.join("run").join("tmp-fallback-dir");
        let locator_meta = std::fs::symlink_metadata(&locator).unwrap();
        assert_eq!(locator_meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(
            read_tmp_fallback_locator_at(&locator).as_deref(),
            parent.file_name().and_then(std::ffi::OsStr::to_str)
        );
        assert_eq!(
            std::fs::symlink_metadata(&predictable)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
    }

    #[cfg(unix)]
    #[test]
    fn tmp_fallback_allocator_reuses_a_valid_locator_and_replaces_a_stale_one() {
        let tmp = tempfile::Builder::new()
            .prefix("tg")
            .tempdir_in("/tmp")
            .unwrap();
        let state = tempfile::Builder::new()
            .prefix("tg")
            .tempdir_in("/tmp")
            .unwrap();
        let first =
            allocate_private_tmp_fallback_in(tmp.path(), state.path(), effective_uid()).unwrap();
        assert_eq!(
            allocate_private_tmp_fallback_in(tmp.path(), state.path(), effective_uid()).unwrap(),
            first
        );
        std::fs::remove_dir(first.parent().unwrap()).unwrap();
        let second =
            allocate_private_tmp_fallback_in(tmp.path(), state.path(), effective_uid()).unwrap();
        assert_ne!(second, first);
        let name = read_tmp_fallback_locator_at(&state.path().join("run").join("tmp-fallback-dir"))
            .unwrap();
        assert_eq!(
            second
                .parent()
                .unwrap()
                .file_name()
                .and_then(std::ffi::OsStr::to_str),
            Some(name.as_str())
        );
    }

    #[cfg(unix)]
    #[test]
    fn tmp_fallback_allocator_concurrent_starters_converge() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        // Both scoped threads share the same private temp roots. The persistent
        // allocation lock serializes locator reconciliation and publication;
        // the second thread must observe and reuse the first thread's directory.
        let tmp = tempfile::Builder::new()
            .prefix("tg")
            .tempdir_in("/tmp")
            .unwrap();
        let state = tempfile::Builder::new()
            .prefix("tg")
            .tempdir_in("/tmp")
            .unwrap();
        let start = std::sync::Barrier::new(2);
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                start.wait();
                allocate_private_tmp_fallback_in(tmp.path(), state.path(), effective_uid())
            });
            let second = scope.spawn(|| {
                start.wait();
                allocate_private_tmp_fallback_in(tmp.path(), state.path(), effective_uid())
            });
            (
                first.join().unwrap().unwrap(),
                second.join().unwrap().unwrap(),
            )
        });
        assert_eq!(first, second);
        let prefix = format!(
            "thegn-{}-{}-",
            effective_uid(),
            thegn_core::config_daemon::state_endpoint_key(state.path())
        );
        let siblings = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
            .count();
        assert_eq!(siblings, 1);
        let metadata = std::fs::symlink_metadata(first.parent().unwrap()).unwrap();
        assert!(metadata.is_dir());
        assert_eq!(metadata.uid(), effective_uid());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn tmp_fallback_allocator_skips_a_foreign_reservation_in_a_sticky_directory() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::Builder::new()
            .prefix("tg")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o1777)).unwrap();
        let state = tempfile::Builder::new()
            .prefix("tg")
            .tempdir_in("/tmp")
            .unwrap();
        let key = thegn_core::config_daemon::state_endpoint_key(state.path());
        let reserved_name = format!("thegn-{}-{key}-{}", effective_uid(), "11".repeat(16));
        let reserved = tmp.path().join(&reserved_name);
        std::fs::create_dir(&reserved).unwrap();
        std::fs::set_permissions(&reserved, std::fs::Permissions::from_mode(0o755)).unwrap();
        let canary = reserved.join("foreign-reservation");
        std::fs::write(&canary, b"leave this reservation alone").unwrap();

        let mut suffixes = [[0x11; 16], [0x22; 16]].into_iter();
        let socket = allocate_private_tmp_fallback_within_using_suffixes(
            tmp.path(),
            state.path(),
            effective_uid(),
            ALLOC_LOCK_WAIT,
            || Ok(suffixes.next().expect("two deterministic suffixes")),
        )
        .unwrap();

        let expected_name = format!("thegn-{}-{key}-{}", effective_uid(), "22".repeat(16));
        assert_eq!(
            socket.parent().unwrap().file_name().unwrap(),
            expected_name.as_str()
        );
        assert_eq!(
            std::fs::read(&canary).unwrap(),
            b"leave this reservation alone"
        );
        let reserved_metadata = std::fs::symlink_metadata(&reserved).unwrap();
        assert!(reserved_metadata.is_dir());
        assert_eq!(reserved_metadata.permissions().mode() & 0o777, 0o755);
        assert_eq!(
            std::fs::symlink_metadata(tmp.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o1777,
            0o1777,
            "allocation must preserve the shared sticky directory"
        );
    }

    #[cfg(unix)]
    #[test]
    fn tmp_fallback_allocator_times_out_on_a_held_lock() {
        let tmp = tempfile::Builder::new()
            .prefix("tg")
            .tempdir_in("/tmp")
            .unwrap();
        let state = tempfile::Builder::new()
            .prefix("tg")
            .tempdir_in("/tmp")
            .unwrap();
        let first =
            allocate_private_tmp_fallback_in(tmp.path(), state.path(), effective_uid()).unwrap();
        let locator = state.path().join("run").join("tmp-fallback-dir");
        let original_name = read_tmp_fallback_locator_at(&locator).unwrap();
        let lock_path = state.path().join("run").join("daemon-alloc.lock");
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        holder.lock().unwrap();

        let wait = std::time::Duration::from_millis(200);
        let started = std::time::Instant::now();
        let result =
            allocate_private_tmp_fallback_within(tmp.path(), state.path(), effective_uid(), wait);
        let elapsed = started.elapsed();
        let error = result.unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("daemon allocation lock"), "{message}");
        assert!(message.contains("held by another"), "{message}");
        assert!(
            elapsed >= wait,
            "waited {elapsed:?}, expected at least {wait:?}"
        );
        assert!(
            elapsed < ALLOC_LOCK_WAIT,
            "waited {elapsed:?}, exceeding allocation bound {ALLOC_LOCK_WAIT:?}"
        );
        assert_eq!(
            read_tmp_fallback_locator_at(&locator),
            Some(original_name.clone())
        );
        let key = thegn_core::config_daemon::state_endpoint_key(state.path());
        let prefix = format!("thegn-{}-{key}-", effective_uid());
        let siblings = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
            .count();
        assert_eq!(siblings, 1);
        assert_eq!(
            first
                .parent()
                .unwrap()
                .file_name()
                .and_then(std::ffi::OsStr::to_str),
            Some(original_name.as_str())
        );
    }

    #[cfg(unix)]
    #[test]
    fn tmp_fallback_allocator_succeeds_once_the_lock_is_released() {
        // Positive control: once released, the existing locator-reuse path
        // succeeds; this would also pass with the old blocking acquisition.
        let tmp = tempfile::Builder::new()
            .prefix("tg")
            .tempdir_in("/tmp")
            .unwrap();
        let state = tempfile::Builder::new()
            .prefix("tg")
            .tempdir_in("/tmp")
            .unwrap();
        let first =
            allocate_private_tmp_fallback_in(tmp.path(), state.path(), effective_uid()).unwrap();
        let lock_path = state.path().join("run").join("daemon-alloc.lock");
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        holder.lock().unwrap();
        drop(holder);

        let reused = allocate_private_tmp_fallback_within(
            tmp.path(),
            state.path(),
            effective_uid(),
            std::time::Duration::from_millis(200),
        )
        .unwrap();
        assert_eq!(reused, first);
    }

    #[cfg(unix)]
    fn tmp_fallback_test_sibling(root: &std::path::Path, name: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = root.join(name);
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    #[cfg(unix)]
    fn tmp_fallback_test_dead_socket(dir: &std::path::Path) {
        use std::os::unix::net::UnixListener;

        let listener = UnixListener::bind(dir.join("daemon.sock")).unwrap();
        drop(listener);
        std::fs::write(dir.join("daemon.sock.lock"), b"").unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn tmp_fallback_reclaim_removes_a_dead_sibling() {
        let tmp = tempfile::Builder::new()
            .prefix("tg")
            .tempdir_in("/tmp")
            .unwrap();
        let key = "0123456789abcdef0123456789abcdef";
        let name = format!("thegn-{}-{key}-{}", effective_uid(), "a".repeat(32));
        let dir = tmp_fallback_test_sibling(tmp.path(), &name);
        tmp_fallback_test_dead_socket(&dir);

        assert_eq!(
            reclaim_stale_tmp_fallback_siblings(
                tmp.path(),
                effective_uid(),
                key,
                None,
                &tmp_fallback_socket_live,
            ),
            1
        );
        assert!(!dir.exists(), "dead socket sibling should be removed");
    }

    #[cfg(unix)]
    #[test]
    fn tmp_fallback_reclaim_keeps_every_unproven_sibling() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        use std::os::unix::net::UnixListener;

        let tmp = tempfile::Builder::new()
            .prefix("tg")
            .tempdir_in("/tmp")
            .unwrap();
        let key = "0123456789abcdef0123456789abcdef";
        let name_for = |uid: u32, state_key: &str, fill: char| {
            format!("thegn-{uid}-{state_key}-{}", fill.to_string().repeat(32))
        };
        let keep_name = name_for(effective_uid(), key, 'a');
        let keep_dir = tmp_fallback_test_sibling(tmp.path(), &keep_name);
        tmp_fallback_test_dead_socket(&keep_dir);

        let live_name = name_for(effective_uid(), key, 'b');
        let live_dir = tmp_fallback_test_sibling(tmp.path(), &live_name);
        let live_listener = UnixListener::bind(live_dir.join("daemon.sock")).unwrap();

        let mode_name = name_for(effective_uid(), key, 'c');
        let mode_dir = tmp_fallback_test_sibling(tmp.path(), &mode_name);
        std::fs::set_permissions(&mode_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        let target_dir = tmp.path().join("symlink-target");
        std::fs::create_dir(&target_dir).unwrap();
        std::fs::set_permissions(&target_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        tmp_fallback_test_dead_socket(&target_dir);
        let symlink_name = name_for(effective_uid(), key, 'e');
        let symlink_path = tmp.path().join(&symlink_name);
        symlink(&target_dir, &symlink_path).unwrap();

        let extra_name = name_for(effective_uid(), key, 'f');
        let extra_dir = tmp_fallback_test_sibling(tmp.path(), &extra_name);
        std::fs::write(extra_dir.join("other"), b"keep").unwrap();

        let held_name = name_for(effective_uid(), key, '1');
        let held_dir = tmp_fallback_test_sibling(tmp.path(), &held_name);
        let held_lock_path = held_dir.join("daemon.sock.lock");
        std::fs::write(&held_lock_path, b"").unwrap();
        let held_lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&held_lock_path)
            .unwrap();
        held_lock.lock().unwrap();

        let hardlink_name = name_for(effective_uid(), key, '4');
        let hardlink_dir = tmp_fallback_test_sibling(tmp.path(), &hardlink_name);
        let hardlink_victim = tmp.path().join("hardlink-victim");
        std::fs::write(&hardlink_victim, b"keep linked file").unwrap();
        std::fs::hard_link(&hardlink_victim, hardlink_dir.join("daemon.sock.lock")).unwrap();

        let other_key_name = name_for(effective_uid(), "fedcba9876543210fedcba9876543210", '2');
        let other_key_dir = tmp_fallback_test_sibling(tmp.path(), &other_key_name);
        let other_uid_name = name_for(effective_uid().wrapping_add(1), key, '3');
        let other_uid_dir = tmp_fallback_test_sibling(tmp.path(), &other_uid_name);
        let short_name = format!("thegn-{}-{key}-{}", effective_uid(), "c".repeat(31));
        let short_dir = tmp_fallback_test_sibling(tmp.path(), &short_name);

        assert_eq!(
            reclaim_stale_tmp_fallback_siblings(
                tmp.path(),
                effective_uid(),
                key,
                Some(&keep_name),
                &tmp_fallback_socket_live,
            ),
            0
        );
        assert!(keep_dir.exists(), "locator-named sibling must remain");
        assert!(live_dir.exists(), "live listener sibling must remain");
        assert!(mode_dir.exists(), "non-0700 sibling must remain");
        assert!(
            std::fs::symlink_metadata(&symlink_path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(target_dir.exists(), "symlink target must remain");
        assert!(
            extra_dir.exists(),
            "sibling with other contents must remain"
        );
        assert!(held_dir.exists(), "held sidecar lock sibling must remain");
        assert!(
            hardlink_dir.exists(),
            "hard-linked sidecar sibling must remain"
        );
        assert_eq!(
            std::fs::read(&hardlink_victim).unwrap(),
            b"keep linked file",
            "a hard-linked file must never be unlinked"
        );
        assert!(other_key_dir.exists(), "other state key must remain");
        assert!(other_uid_dir.exists(), "other uid name must remain");
        assert!(short_dir.exists(), "malformed sibling name must remain");
        drop(live_listener);
        drop(held_lock);
    }

    #[cfg(unix)]
    #[test]
    fn tmp_fallback_allocator_reclaims_dead_siblings_under_its_lock() {
        use std::os::unix::net::UnixListener;

        let tmp = tempfile::Builder::new()
            .prefix("tg")
            .tempdir_in("/tmp")
            .unwrap();
        let state = tempfile::Builder::new()
            .prefix("tg")
            .tempdir_in("/tmp")
            .unwrap();
        let euid = effective_uid();
        let key = thegn_core::config_daemon::state_endpoint_key(state.path());
        let first = allocate_private_tmp_fallback_in(tmp.path(), state.path(), euid).unwrap();
        let stale_name = format!("thegn-{euid}-{key}-{}", "d".repeat(32));
        let stale_dir = tmp_fallback_test_sibling(tmp.path(), &stale_name);
        let listener = UnixListener::bind(stale_dir.join("daemon.sock")).unwrap();
        drop(listener);
        std::fs::write(stale_dir.join("daemon.sock.lock"), b"").unwrap();

        let second = allocate_private_tmp_fallback_in(tmp.path(), state.path(), euid).unwrap();
        assert_eq!(
            second, first,
            "the locator-named allocation should be reused"
        );
        assert!(
            !stale_dir.exists(),
            "dead non-locator sibling should be reclaimed"
        );
        assert!(
            first.parent().unwrap().exists(),
            "locator directory must remain"
        );
    }

    #[cfg(unix)]
    const TMP_FALLBACK_OTHER_KEY: &str = "fedcba9876543210fedcba9876543210";

    #[cfg(unix)]
    #[test]
    fn tmp_fallback_other_key_name_parser_is_strict() {
        let uid = effective_uid();
        let own = "0123456789abcdef0123456789abcdef";
        let other = TMP_FALLBACK_OTHER_KEY;
        let suffix = "a".repeat(32);
        assert!(fallback_name_other_key(
            &format!("thegn-{uid}-{other}-{suffix}"),
            uid,
            own
        ));
        assert!(!fallback_name_other_key(
            &format!("thegn-{uid}-{own}-{suffix}"),
            uid,
            own
        ));
        assert!(!fallback_name_other_key(
            &format!("thegn-{}-{other}-{suffix}", uid + 1),
            uid,
            own
        ));
        assert!(!fallback_name_other_key(
            &format!("thegn-{uid}-{other}-{}", "a".repeat(31)),
            uid,
            own
        ));
        assert!(!fallback_name_other_key(
            &format!("thegn-{uid}-{other}-{}", "a".repeat(33)),
            uid,
            own
        ));
        assert!(!fallback_name_other_key(
            &format!("thegn-{uid}-{other}-{}", "A".repeat(32)),
            uid,
            own
        ));
        assert!(!fallback_name_other_key(
            &format!("thegn-{uid}-{other}"),
            uid,
            own
        ));
        assert!(!fallback_name_other_key(
            &format!("thegn-{uid}-{other}-{suffix}x"),
            uid,
            own
        ));
    }

    #[cfg(unix)]
    #[test]
    fn tmp_fallback_reclaim_other_keys_removes_a_dead_foreign_dir() {
        let tmp = tempfile::Builder::new()
            .prefix("tg")
            .tempdir_in("/tmp")
            .unwrap();
        let own = "0123456789abcdef0123456789abcdef";
        let name = format!(
            "thegn-{}-{TMP_FALLBACK_OTHER_KEY}-{}",
            effective_uid(),
            "a".repeat(32)
        );
        let dir = tmp_fallback_test_sibling(tmp.path(), &name);
        tmp_fallback_test_dead_socket(&dir);

        let scope = ReclaimScope::OtherKeys {
            own_key: own,
            min_idle: std::time::Duration::ZERO,
            max_examined: 8,
        };
        assert_eq!(
            reclaim_stale_tmp_fallback_dirs(
                tmp.path(),
                effective_uid(),
                &scope,
                &tmp_fallback_socket_live
            ),
            1
        );
        assert!(!dir.exists(), "dead foreign dir should be removed");
    }

    #[cfg(unix)]
    #[test]
    fn tmp_fallback_reclaim_other_keys_keeps_recent_live_and_unproven() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        use std::os::unix::net::UnixListener;

        let tmp = tempfile::Builder::new()
            .prefix("tg")
            .tempdir_in("/tmp")
            .unwrap();
        let uid = effective_uid();
        let own = "0123456789abcdef0123456789abcdef";
        let name_for =
            |key: &str, fill: char| format!("thegn-{uid}-{key}-{}", fill.to_string().repeat(32));
        let reclaim = |min_idle: std::time::Duration| {
            reclaim_stale_tmp_fallback_dirs(
                tmp.path(),
                uid,
                &ReclaimScope::OtherKeys {
                    own_key: own,
                    min_idle,
                    max_examined: 64,
                },
                &tmp_fallback_socket_live,
            )
        };

        // (a) a fresh dead foreign dir is kept under a one-hour idle floor.
        let fresh = tmp_fallback_test_sibling(tmp.path(), &name_for(TMP_FALLBACK_OTHER_KEY, 'a'));
        tmp_fallback_test_dead_socket(&fresh);
        assert_eq!(reclaim(std::time::Duration::from_secs(3600)), 0);
        assert!(fresh.exists());
        // Remove it so it cannot be reclaimed below and mask a bug elsewhere.
        std::fs::remove_file(fresh.join("daemon.sock")).unwrap();
        std::fs::remove_file(fresh.join("daemon.sock.lock")).unwrap();
        std::fs::remove_dir(&fresh).unwrap();

        // (b) with no idle floor, every unproven dir is still kept.
        let live = tmp_fallback_test_sibling(tmp.path(), &name_for(TMP_FALLBACK_OTHER_KEY, 'b'));
        let live_listener = UnixListener::bind(live.join("daemon.sock")).unwrap();

        let extra = tmp_fallback_test_sibling(tmp.path(), &name_for(TMP_FALLBACK_OTHER_KEY, 'c'));
        tmp_fallback_test_dead_socket(&extra);
        std::fs::write(extra.join("stray.txt"), b"x").unwrap();

        let held = tmp_fallback_test_sibling(tmp.path(), &name_for(TMP_FALLBACK_OTHER_KEY, 'd'));
        tmp_fallback_test_dead_socket(&held);
        let held_lock = std::fs::File::options()
            .read(true)
            .write(true)
            .open(held.join("daemon.sock.lock"))
            .unwrap();
        held_lock.lock().unwrap();

        let own_dir = tmp_fallback_test_sibling(tmp.path(), &name_for(own, 'e'));
        tmp_fallback_test_dead_socket(&own_dir);

        let loose = tmp_fallback_test_sibling(tmp.path(), &name_for(TMP_FALLBACK_OTHER_KEY, 'f'));
        tmp_fallback_test_dead_socket(&loose);
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o755)).unwrap();

        let target = tmp_fallback_test_sibling(tmp.path(), "target-dir");
        tmp_fallback_test_dead_socket(&target);
        let link = tmp.path().join(name_for(TMP_FALLBACK_OTHER_KEY, '1'));
        symlink(&target, &link).unwrap();

        assert_eq!(reclaim(std::time::Duration::ZERO), 0);
        for kept in [&live, &extra, &held, &own_dir, &loose, &target] {
            assert!(kept.exists(), "{} should be kept", kept.display());
        }
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(target.join("daemon.sock").exists());
        assert!(target.join("daemon.sock.lock").exists());

        drop(live_listener);
        drop(held_lock);
    }

    #[cfg(unix)]
    #[test]
    fn tmp_fallback_reclaim_other_keys_respects_the_examined_cap() {
        let tmp = tempfile::Builder::new()
            .prefix("tg")
            .tempdir_in("/tmp")
            .unwrap();
        let uid = effective_uid();
        let own = "0123456789abcdef0123456789abcdef";
        let dirs: Vec<PathBuf> = ['a', 'b']
            .iter()
            .map(|fill| {
                let name = format!(
                    "thegn-{uid}-{TMP_FALLBACK_OTHER_KEY}-{}",
                    fill.to_string().repeat(32)
                );
                let dir = tmp_fallback_test_sibling(tmp.path(), &name);
                tmp_fallback_test_dead_socket(&dir);
                dir
            })
            .collect();
        let scope = ReclaimScope::OtherKeys {
            own_key: own,
            min_idle: std::time::Duration::ZERO,
            max_examined: 1,
        };
        assert_eq!(
            reclaim_stale_tmp_fallback_dirs(tmp.path(), uid, &scope, &tmp_fallback_socket_live),
            1
        );
        assert_eq!(dirs.iter().filter(|dir| dir.exists()).count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn tmp_fallback_allocator_keeps_fresh_foreign_dirs_but_still_reclaims_own_siblings() {
        let tmp = tempfile::Builder::new()
            .prefix("tg")
            .tempdir_in("/tmp")
            .unwrap();
        let state = tempfile::Builder::new()
            .prefix("tg")
            .tempdir_in("/tmp")
            .unwrap();
        let euid = effective_uid();
        let key = thegn_core::config_daemon::state_endpoint_key(state.path());
        allocate_private_tmp_fallback_in(tmp.path(), state.path(), euid).unwrap();

        let foreign = tmp_fallback_test_sibling(
            tmp.path(),
            &format!("thegn-{euid}-{TMP_FALLBACK_OTHER_KEY}-{}", "a".repeat(32)),
        );
        tmp_fallback_test_dead_socket(&foreign);
        let own_stale = tmp_fallback_test_sibling(
            tmp.path(),
            &format!("thegn-{euid}-{key}-{}", "d".repeat(32)),
        );
        tmp_fallback_test_dead_socket(&own_stale);

        allocate_private_tmp_fallback_in(tmp.path(), state.path(), euid).unwrap();
        assert!(
            foreign.exists(),
            "fresh foreign dir is inside the idle floor"
        );
        assert!(!own_stale.exists(), "own-key dead sibling is reclaimed");
    }
}
