//! Host-side supervision of the `tgproxy` model-proxy daemon.
//!
//! The proxy runs as its own process (never folded into the host binary — the
//! AI-free shell must not compile-depend on it). This module writes the resolved
//! `[model_proxy]` config to a temp file (SecretRefs travel by reference; keys
//! are resolved inside `tgproxy`), launches `tgproxy` off the UI loop with the
//! listen socket as its single-instance lock, restarts crashes with backoff, and
//! stops it gracefully. Process and network operations MUST run off the event
//! loop; publishing desired configuration is a non-blocking mutex update.

use std::fmt::Write as _;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use thegn_core::config::Config;
use thegn_core::config_model_proxy::ModelProxyConfig;
use thegn_core::db::Db;
use thegn_core::store::{WorkspaceStore, ZoneStore};

/// Directory holding the proxy's runtime files (resolved config + pid state).
pub fn runtime_dir() -> PathBuf {
    thegn_core::util::xdg_state_home().join("thegn/model_proxy")
}

fn pid_path() -> PathBuf {
    runtime_dir().join("tgproxy.pid")
}

fn secret_path() -> PathBuf {
    runtime_dir().join("secret")
}

fn host_secret() -> Result<Vec<u8>> {
    let dir = private_runtime_dir()?;
    secret_for_dir(&dir)
}

fn private_runtime_dir() -> Result<thegn_core::fsperm::PrivateDir> {
    let state_home = thegn_core::util::xdg_state_home();
    std::fs::create_dir_all(&state_home)
        .with_context(|| format!("create state directory {}", state_home.display()))?;
    thegn_core::fsperm::ensure_private_dir_beneath(
        &state_home,
        std::path::Path::new("thegn/model_proxy"),
    )
    .context("open private model-proxy runtime directory")
}

fn secret_for_dir(dir: &thegn_core::fsperm::PrivateDir) -> Result<Vec<u8>> {
    let mut random = [0u8; 32];
    getrandom::fill(&mut random).context("generate model-proxy secret")?;
    let hex: String = random.iter().map(|b| format!("{b:02x}")).collect();
    match dir.create_owner_only_exclusive("secret") {
        Ok(mut file) => {
            use std::io::Write as _;
            if let Err(error) = file
                .write_all(hex.as_bytes())
                .and_then(|()| file.sync_all())
            {
                if let Err(cleanup_error) = dir.remove_file("secret") {
                    tracing::debug!(%cleanup_error, "unable to remove incomplete model-proxy secret");
                }
                return Err(error).context("write model-proxy secret");
            }
            Ok(random.to_vec())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let mut last_error = None;
            for _ in 0..200 {
                match read_host_secret_from_dir(dir) {
                    Ok(secret) => return Ok(secret),
                    Err(error) => last_error = Some(error),
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(last_error.expect("at least one read attempt"))
        }
        Err(error) => Err(error).context("create owner-only model-proxy secret"),
    }
}

/// Attribution credentials expire after seven days. A pane or agent that lives
/// longer than this (possible after daemon warm-reattach) receives HTTP 402 on
/// every request until it is respawned with a fresh credential. These are bearer
/// credentials and can be replayed until expiry.
const ATTRIBUTION_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;

fn read_host_secret(path: &std::path::Path) -> Result<Vec<u8>> {
    let raw = thegn_core::fsperm::read_private_secret_file(path, 128)
        .with_context(|| format!("read proxy secret {}", path.display()))?;
    thegn_core::proxy::attribution::parse_secret_hex(&raw)
        .with_context(|| format!("invalid model-proxy secret file {}", path.display()))
}

/// Read the secret through the private runtime dir: the fd-relative read
/// refuses a symlinked, foreign-owned or non-regular entry, then the path read
/// applies the secret-file mode policy (no group/world access).
fn read_host_secret_from_dir(dir: &thegn_core::fsperm::PrivateDir) -> Result<Vec<u8>> {
    dir.read_regular("secret", 256)
        .context("read model-proxy secret")?
        .context("model-proxy secret file is missing")?;
    read_host_secret(&dir.path().join("secret"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProxyPidState {
    pid: u32,
    start_time: Option<u64>,
}

fn safe_proxy_pid(pid: u32) -> bool {
    pid != 0 && pid <= i32::MAX as u32
}

/// Parse the deliberately small, strict pid state format. Unknown, duplicate,
/// missing, empty, zero, and non-round-tripping PID values are all rejected.
fn parse_pid_state(raw: &str) -> Option<ProxyPidState> {
    let mut pid = None;
    let mut start_time = None;
    let mut saw_start_time = false;
    for line in raw.lines() {
        // A line without `=`, or with any other key, is malformed: reject the
        // whole state rather than parsing a partial identity.
        let (key, value) = line.split_once('=')?;
        match key {
            "pid" => {
                if pid.is_some() {
                    return None;
                }
                let value = value.parse::<u32>().ok()?;
                if !safe_proxy_pid(value) {
                    return None;
                }
                pid = Some(value);
            }
            "start_time" => {
                if saw_start_time {
                    return None;
                }
                saw_start_time = true;
                start_time = Some(match value {
                    "unavailable" => None,
                    value => Some(value.parse::<u64>().ok()?),
                });
            }
            _ => return None,
        }
    }
    Some(ProxyPidState {
        pid: pid?,
        start_time: if saw_start_time {
            start_time?
        } else {
            return None;
        },
    })
}

fn encode_pid_state(pid: u32, start_time: Option<u64>) -> String {
    let start_time = start_time.map_or_else(|| "unavailable".to_string(), |v| v.to_string());
    format!("pid={pid}\nstart_time={start_time}\n")
}

fn stop_pid_state(raw: &str) -> bool {
    let Some(state) = parse_pid_state(raw) else {
        return false;
    };
    crate::platform::terminate_proxy_pid(state.pid, state.start_time)
}

/// Resolves the `tgproxy` executable: a sibling of the running thegn binary
/// (how nix/cargo install them together), else `tgproxy` on `PATH`.
pub fn tgproxy_exe() -> String {
    tgproxy_exe_in(
        thegn_core::util::self_exe_path()
            .as_deref()
            .and_then(std::path::Path::parent),
        std::env::var_os("PATH").as_deref(),
    )
}

fn executable_regular_file(path: &std::path::Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| {
        metadata.is_file() && crate::platform::gate_path::executable_bit(&metadata) != Some(false)
    })
}

fn find_tgproxy_in(
    self_dir: Option<&std::path::Path>,
    path_var: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    // Prefer a usable sibling, then find the first usable executable on PATH.
    if let Some(sibling) = self_dir.map(|dir| dir.join("tgproxy"))
        && executable_regular_file(&sibling)
    {
        return Some(sibling);
    }

    path_var
        .into_iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join("tgproxy"))
        .find(|candidate| executable_regular_file(candidate))
}

fn tgproxy_exe_in(
    self_dir: Option<&std::path::Path>,
    path_var: Option<&std::ffi::OsStr>,
) -> String {
    find_tgproxy_in(self_dir, path_var)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tgproxy".to_string())
}

fn skipped_tgproxy_sibling(self_dir: Option<&std::path::Path>) -> Option<PathBuf> {
    let sibling = self_dir?.join("tgproxy");
    (sibling.exists() && !executable_regular_file(&sibling)).then_some(sibling)
}

fn tgproxy_report_in(
    self_dir: Option<&std::path::Path>,
    path_var: Option<&std::ffi::OsStr>,
) -> String {
    let mut report = tgproxy_status_line(find_tgproxy_in(self_dir, path_var).as_deref());
    if let Some(sibling) = skipped_tgproxy_sibling(self_dir) {
        write!(report, "; skipped non-executable {}", sibling.display())
            .expect("writing to String cannot fail");
    }
    report
}

pub fn find_tgproxy() -> Option<PathBuf> {
    find_tgproxy_in(
        thegn_core::util::self_exe_path()
            .as_deref()
            .and_then(std::path::Path::parent),
        std::env::var_os("PATH").as_deref(),
    )
}

pub fn tgproxy_report() -> String {
    tgproxy_report_in(
        thegn_core::util::self_exe_path()
            .as_deref()
            .and_then(std::path::Path::parent),
        std::env::var_os("PATH").as_deref(),
    )
}

/// The non-executable `tgproxy` beside the running thegn that discovery skipped, for `doctor --json`.
pub fn skipped_tgproxy() -> Option<PathBuf> {
    skipped_tgproxy_sibling(
        thegn_core::util::self_exe_path()
            .as_deref()
            .and_then(std::path::Path::parent),
    )
}

/// Formats a path already checked by the resolver, or the source-build-only guidance when absent.
pub fn tgproxy_status_line(found: Option<&std::path::Path>) -> String {
    found.map_or_else(
        || {
            "not installed (source-build-only in this alpha: cargo install --path crates/thegn-proxy, then put tgproxy beside thegn or on PATH)".to_string()
        },
        |path| path.display().to_string(),
    )
}

/// Parses the configured listen address, preserving invalid values as config errors.
pub fn listen_addr(cfg: &ModelProxyConfig) -> Result<SocketAddr> {
    cfg.listen
        .parse()
        .with_context(|| format!("invalid [model_proxy] listen address {:?}", cfg.listen))
}

/// The listen address the host may start a daemon on or accept one at. Stopping
/// and draining an old daemon use [`listen_addr`], which applies no policy.
fn admitted_listen_addr(cfg: &ModelProxyConfig) -> Result<SocketAddr> {
    let addr = listen_addr(cfg)?;
    if let Some(error) = cfg.listen_error() {
        anyhow::bail!("{error}");
    }
    Ok(addr)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProbeState {
    Down,
    Owned,
    Foreign(String),
    Incompatible(u64),
    LocalError(String),
}

fn verify_probe_response(secret: &[u8], challenge: &str, status: u16, body: &[u8]) -> ProbeState {
    if status != 200 {
        let upgrade = if status == 404 {
            "; this may be an older tgproxy; run `thegn proxy stop` to stop the recorded daemon, then restart"
        } else {
            ""
        };
        return ProbeState::Foreign(format!("identity endpoint returned HTTP {status}{upgrade}"));
    }
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return ProbeState::Foreign("invalid identity response".into());
    };
    let Some(proof) = value.get("proof").and_then(serde_json::Value::as_str) else {
        return ProbeState::Foreign("missing identity proof".into());
    };
    if thegn_core::proxy::attribution::verify_identity_proof(secret, challenge, proof) {
        let Some(protocol) = value.get("protocol").and_then(serde_json::Value::as_u64) else {
            return ProbeState::Foreign("missing identity protocol".into());
        };
        if protocol != u64::from(thegn_core::proxy::attribution::IDENTITY_PROTOCOL_VERSION) {
            return ProbeState::Incompatible(protocol);
        }
        ProbeState::Owned
    } else {
        ProbeState::Foreign("identity proof did not match".into())
    }
}

fn probe(cfg: &ModelProxyConfig) -> ProbeState {
    let secret = match host_secret() {
        Ok(secret) => secret,
        Err(error) => return ProbeState::LocalError(error.to_string()),
    };
    match listen_addr(cfg) {
        Ok(addr) => probe_with(addr, &secret),
        Err(error) => ProbeState::LocalError(error.to_string()),
    }
}

fn probe_with(addr: SocketAddr, secret: &[u8]) -> ProbeState {
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(200)) else {
        return ProbeState::Down;
    };
    let mut random = [0u8; 16];
    if let Err(e) = getrandom::fill(&mut random) {
        return ProbeState::Foreign(format!("cannot create identity challenge: {e}"));
    }
    let challenge: String = random.iter().map(|b| format!("{b:02x}")).collect();
    if let Err(e) = stream.set_read_timeout(Some(Duration::from_millis(200))) {
        return ProbeState::Foreign(format!("set identity timeout: {e}"));
    }
    if let Err(e) = stream.set_write_timeout(Some(Duration::from_millis(200))) {
        return ProbeState::Foreign(format!("set identity timeout: {e}"));
    }
    if writeln!(stream, "GET /thegn/identity?challenge={challenge} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r").is_err() { return ProbeState::Foreign("identity request failed".into()); }
    let deadline = std::time::Instant::now() + Duration::from_millis(500);
    let mut response = Vec::new();
    let mut chunk = [0u8; 512];
    loop {
        let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
            return ProbeState::Foreign("identity response timed out".into());
        };
        if let Err(e) = stream.set_read_timeout(Some(remaining)) {
            return ProbeState::Foreign(format!("set identity timeout: {e}"));
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                response.extend_from_slice(&chunk[..count]);
                if response.len() > 4096 {
                    return ProbeState::Foreign("identity response too large".into());
                }
            }
            Err(e) => return ProbeState::Foreign(format!("identity response unavailable: {e}")),
        }
    }
    let Some(body_start) = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| p + 4)
    else {
        return ProbeState::Foreign("malformed identity HTTP response".into());
    };
    let header_text = String::from_utf8_lossy(&response[..body_start]);
    let status = header_text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);
    verify_probe_response(secret, &challenge, status, &response[body_start..])
}

/// Whether the configured listener proves this daemon's authenticated identity.
pub fn probe_up(cfg: &ModelProxyConfig) -> Result<bool> {
    let addr = listen_addr(cfg)?;
    let secret = host_secret()
        .with_context(|| format!("cannot load model-proxy secret {}", secret_path().display()))?;
    Ok(matches!(probe_with(addr, &secret), ProbeState::Owned))
}

/// Writes the resolved (keys-by-reference) config to the runtime file, returning
/// its path for the `THEGN_MODEL_PROXY_CONFIG` env var.
fn write_config(cfg: &ModelProxyConfig) -> Result<PathBuf> {
    let dir = private_runtime_dir()?;
    write_config_to_dir(&dir, "config.json", cfg)
}

/// Publishes a validated SecretRef config owner-only and atomically. The host
/// writes it before `tgproxy` validates it, so raw-literal keys must be rejected
/// here before they can reach disk. Atomic replacement keeps a starting daemon
/// from parsing a half-written file.
fn write_config_to_dir(
    dir: &thegn_core::fsperm::PrivateDir,
    name: &str,
    cfg: &ModelProxyConfig,
) -> Result<PathBuf> {
    for provider in &cfg.providers {
        for raw in std::iter::once(&provider.api_key).chain(provider.api_keys.iter()) {
            if !raw.trim().is_empty()
                && thegn_core::secretref::SecretRef::parse(
                    raw.trim(),
                    thegn_core::secretref::BareAs::Literal,
                )
                .is_literal()
            {
                anyhow::bail!(
                    "[[model_proxy.providers]] name = {:?}: api_key must be a secret reference (env:VAR or file:PATH), not a raw literal",
                    provider.name
                );
            }
        }
    }
    let json = serde_json::to_string_pretty(cfg).context("serialize model-proxy config")?;
    dir.write_owner_only_atomic(name, json.as_bytes())
        .with_context(|| format!("write {}", dir.path().join(name).display()))
}

fn write_pid_state(
    dir: &thegn_core::fsperm::PrivateDir,
    pid: u32,
    start_time: Option<u64>,
) -> Result<()> {
    dir.write_owner_only_atomic("tgproxy.pid", encode_pid_state(pid, start_time).as_bytes())
        .context("publish tgproxy pid state")?;
    Ok(())
}

/// Kills a just-spawned child whose identity could not be published and reaps
/// it, so a supervisor retry loop never accumulates zombie processes.
// The child was just sent SIGKILL (TerminateProcess on Windows), so the wait
// is bounded; `spawn` runs on the supervisor thread or a one-shot CLI verb,
// never the event loop.
#[expect(clippy::disallowed_methods)]
fn discard_unpublished_child_with(
    child: &mut std::process::Child,
    terminate: impl FnOnce(&mut std::process::Child) -> std::io::Result<()>,
) -> bool {
    match terminate(child) {
        Ok(()) => match child.wait() {
            Ok(_) => true,
            Err(error) => {
                tracing::debug!(target: "thegn::proxy", %error, "could not reap discarded tgproxy child");
                false
            }
        },
        Err(kill_error) => match child.try_wait() {
            Ok(Some(_)) => true,
            Ok(None) => {
                tracing::debug!(target: "thegn::proxy", %kill_error, "could not terminate discarded tgproxy child; retaining ownership");
                false
            }
            Err(wait_error) => {
                tracing::debug!(target: "thegn::proxy", %kill_error, %wait_error, "could not terminate or inspect discarded tgproxy child; retaining ownership");
                false
            }
        },
    }
}

fn discard_unpublished_child(child: std::process::Child) {
    let mut child = child;
    if !discard_unpublished_child_with(&mut child, std::process::Child::kill) {
        *SPAWNED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(child);
    }
}

/// Launches `tgproxy` detached, wrapped into `thegn.slice` like the other
/// background jobs. A duplicate bind fails; the supervisor verifies an incumbent
/// with the authenticated identity probe before deciding whether to reuse it.
/// Returns `true` if a process was spawned (it may still lose the bind race).
pub fn spawn(cfg: &ModelProxyConfig) -> Result<bool> {
    spawn_into(cfg, &SPAWNED)
}

fn spawn_into(
    cfg: &ModelProxyConfig,
    spawned_slot: &std::sync::Mutex<Option<std::process::Child>>,
) -> Result<bool> {
    admitted_listen_addr(cfg)?;
    ensure_spawn_slot(spawned_slot)?;
    let config_file = write_config(cfg)?;
    let secret_file = secret_path();
    let _secret = host_secret()?;
    let exe = tgproxy_exe();
    // Join the shared resource ceiling (fail-safe: unwrapped if no policy).
    let argv = thegn_core::sandbox_cpucap::wrap_background_argv(vec![exe]);
    let (program, rest) = argv.split_first().context("empty tgproxy argv")?;
    let mut cmd = thegn_core::util::detached(program);
    cmd.args(rest);
    cmd.env("THEGN_MODEL_PROXY_CONFIG", &config_file);
    cmd.env("THEGN_MODEL_PROXY_SECRET_FILE", &secret_file);
    let child = cmd.spawn().context("spawn tgproxy")?;
    let start_time = crate::platform::proxy_process_start_time(child.id());
    if crate::platform::proxy_identity_required() && start_time.is_none() {
        // The child is still ours here, so use its owned handle for bounded
        // cleanup rather than publishing an unverified pid state.
        discard_unpublished_child(child);
        return Err(anyhow::anyhow!("cannot establish tgproxy process identity"));
    }
    // Publish identity-bound state only after the child identity was captured.
    let pid_publish =
        private_runtime_dir().and_then(|dir| write_pid_state(&dir, child.id(), start_time));
    if let Err(error) = pid_publish {
        // Do not leave an untracked daemon behind if state publication fails.
        discard_unpublished_child(child);
        return Err(error).with_context(|| format!("write {}", pid_path().display()));
    }
    *spawned_slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(child);
    Ok(true)
}

/// Runs `tgproxy` in the foreground (the hidden `thegn proxy serve` verb),
/// writing the resolved config and pointing the daemon at it. Blocks until the
/// child exits; returns its exit code.
// Blocking on the child IS this verb: `thegn proxy serve` is a one-shot CLI
// process that exists to be the proxy's supervisor-visible foreground, never the
// event loop (the UI path is `spawn` + `spawn_supervisor` above).
#[expect(clippy::disallowed_methods)]
pub fn serve_foreground(cfg: &ModelProxyConfig) -> Result<i32> {
    admitted_listen_addr(cfg)?;
    let config_file = write_config(cfg)?;
    let secret_file = secret_path();
    let _secret = host_secret()?;
    let exe = tgproxy_exe();
    let status = std::process::Command::new(&exe)
        .env("THEGN_MODEL_PROXY_CONFIG", &config_file)
        .env("THEGN_MODEL_PROXY_SECRET_FILE", &secret_file)
        .status()
        .with_context(|| format!("exec {exe}"))?;
    Ok(status.code().unwrap_or(1))
}

/// Ensures the proxy is running: a quick probe, then a spawn + short poll if it
/// is down. Returns `true` when the proxy is up afterwards.
pub fn ensure_running(cfg: &ModelProxyConfig) -> Result<bool> {
    admitted_listen_addr(cfg)?;
    let secret = host_secret()
        .with_context(|| format!("cannot load model-proxy secret {}", secret_path().display()))?;
    ensure_running_with_secret(cfg, &secret)
}

fn ensure_running_with_secret(cfg: &ModelProxyConfig, secret: &[u8]) -> Result<bool> {
    ensure_running_with_secret_using(cfg, secret, &SPAWNED, || spawn(cfg))
}

fn ensure_running_with_secret_using(
    cfg: &ModelProxyConfig,
    secret: &[u8],
    spawned_slot: &std::sync::Mutex<Option<std::process::Child>>,
    spawn_child: impl FnOnce() -> Result<bool>,
) -> Result<bool> {
    let addr = admitted_listen_addr(cfg)?;
    let probe = || probe_with(addr, secret);
    match probe() {
        ProbeState::Owned => return Ok(true),
        ProbeState::Down => {}
        ProbeState::Foreign(reason) => anyhow::bail!(
            "model-proxy port {} is held by a non-thegn or unauthenticated listener ({reason}); stop it or choose another [model_proxy] listen address",
            cfg.listen
        ),
        ProbeState::Incompatible(version) => anyhow::bail!(
            "model-proxy port {} is held by incompatible tgproxy protocol {version}; upgrade tgproxy to match thegn, then run `thegn proxy stop`",
            cfg.listen
        ),
        ProbeState::LocalError(reason) => anyhow::bail!(
            "cannot load model-proxy secret {}: {reason}",
            secret_path().display()
        ),
    }
    spawn_child()?;
    for _ in 0..30 {
        std::thread::sleep(Duration::from_millis(100));
        match probe() {
            ProbeState::Owned => return Ok(true),
            ProbeState::Down => {}
            failed @ (ProbeState::Foreign(_)
            | ProbeState::Incompatible(_)
            | ProbeState::LocalError(_)) => {
                let diagnostic = probe_diagnostic(cfg, failed);
                terminate_unready_spawned_child(spawned_slot)
                    .with_context(|| diagnostic.clone())?;
                anyhow::bail!("{diagnostic}");
            }
        }
    }
    terminate_unready_spawned_child(spawned_slot)?;
    match probe() {
        ProbeState::Owned => Ok(true),
        ProbeState::Down => Ok(false),
        ProbeState::Foreign(reason) => anyhow::bail!(
            "model-proxy port {} is held by a non-thegn or unauthenticated listener ({reason}); stop it or choose another [model_proxy] listen address",
            cfg.listen
        ),
        ProbeState::Incompatible(version) => anyhow::bail!(
            "model-proxy port {} is held by incompatible tgproxy protocol {version}; upgrade tgproxy to match thegn, then run `thegn proxy stop`",
            cfg.listen
        ),
        ProbeState::LocalError(reason) => anyhow::bail!(
            "cannot load model-proxy secret {}: {reason}",
            secret_path().display()
        ),
    }
}

fn probe_diagnostic(cfg: &ModelProxyConfig, state: ProbeState) -> String {
    match state {
        ProbeState::Foreign(reason) => format!(
            "model-proxy port {} is held by a non-thegn or unauthenticated listener ({reason}); stop it or choose another [model_proxy] listen address",
            cfg.listen
        ),
        ProbeState::Incompatible(version) => format!(
            "model-proxy port {} is held by incompatible tgproxy protocol {version}; upgrade tgproxy to match thegn, then run `thegn proxy stop`",
            cfg.listen
        ),
        ProbeState::LocalError(reason) => format!(
            "cannot load model-proxy secret {}: {reason}",
            secret_path().display()
        ),
        ProbeState::Down | ProbeState::Owned => String::new(),
    }
}

/// Stops the running proxy via identity-bound recorded state. Returns `true` if
/// a signal was delivered. Malformed, stale, reused, and vanished state is a
/// normal no-op; the state file is removed in every case.
pub fn stop(_cfg: &ModelProxyConfig) -> Result<bool> {
    let path = pid_path();
    let Ok(pid_str) = std::fs::read_to_string(&path) else {
        return Ok(false);
    };
    let sent = stop_pid_state(&pid_str);
    let _ = std::fs::remove_file(path);
    Ok(sent)
}

/// The outcome of considering an agent/tool for proxy routing.
pub enum ProxyEnvDecision {
    /// The entry did not opt in (`route_via_proxy` unset) — leave it alone.
    NotRequested,
    /// Opted in but skipped, with a reason to surface — the agent launches
    /// unmodified (a down proxy must never strand it).
    Skipped(String),
    /// Inject these env vars pointing the agent at the proxy with an attribution
    /// key.
    Inject(Vec<(String, String)>),
}

/// Decides the proxy env injection for a named agent/tool launch. Performs a
/// liveness probe when the entry opted in: if the proxy is down, injection is
/// skipped so the agent still launches with its normal direct-provider env.
pub fn agent_proxy_env(cfg: &Config, choice: &str, worktree: &str) -> ProxyEnvDecision {
    let opted_in = cfg
        .agents
        .iter()
        .chain(cfg.tools.iter())
        .find(|nc| nc.name == choice)
        .map(|nc| nc.route_via_proxy)
        .unwrap_or(false);
    if !opted_in {
        return ProxyEnvDecision::NotRequested;
    }
    let mp = &cfg.model_proxy;
    if !mp.enabled {
        return ProxyEnvDecision::Skipped("[model_proxy] disabled".to_string());
    }
    if let Err(error) = admitted_listen_addr(mp) {
        return ProxyEnvDecision::Skipped(error.to_string());
    }
    let secret = match host_secret() {
        Ok(secret) => secret,
        Err(error) => {
            return ProxyEnvDecision::Skipped(format!("proxy secret unavailable: {error}"));
        }
    };
    agent_proxy_env_with_secret(cfg, choice, worktree, &secret)
}

fn agent_proxy_env_with_secret(
    cfg: &Config,
    choice: &str,
    worktree: &str,
    secret: &[u8],
) -> ProxyEnvDecision {
    agent_proxy_env_with_secret_scopes(cfg, choice, worktree, secret, attribution_scopes)
}

fn agent_proxy_env_with_secret_scopes(
    cfg: &Config,
    choice: &str,
    worktree: &str,
    secret: &[u8],
    scopes: impl FnOnce(&str) -> (Option<String>, Option<String>),
) -> ProxyEnvDecision {
    let mp = &cfg.model_proxy;
    let addr = match admitted_listen_addr(mp) {
        Ok(addr) => addr,
        Err(error) => return ProxyEnvDecision::Skipped(error.to_string()),
    };
    match probe_with(addr, secret) {
        ProbeState::Owned => {}
        ProbeState::Down => {
            return ProxyEnvDecision::Skipped(format!("proxy unreachable at {}", mp.listen));
        }
        ProbeState::Foreign(reason) => {
            return ProxyEnvDecision::Skipped(format!(
                "untrusted listener at {}: {reason}",
                mp.listen
            ));
        }
        ProbeState::Incompatible(version) => {
            return ProxyEnvDecision::Skipped(format!(
                "incompatible tgproxy protocol {version} at {}",
                mp.listen
            ));
        }
        ProbeState::LocalError(reason) => {
            return ProxyEnvDecision::Skipped(format!("proxy secret unavailable: {reason}"));
        }
    }
    let (workspace, zone) = scopes(worktree);
    let key = mint_attribution_key(
        worktree,
        choice,
        workspace.as_deref(),
        zone.as_deref(),
        secret,
    );
    let base = format!("http://{addr}");
    ProxyEnvDecision::Inject(vec![
        ("ANTHROPIC_BASE_URL".to_string(), base.clone()),
        ("ANTHROPIC_API_KEY".to_string(), key.clone()),
        ("OPENAI_BASE_URL".to_string(), format!("{base}/v1")),
        ("OPENAI_API_KEY".to_string(), key),
    ])
}

fn attribution_scopes(worktree: &str) -> (Option<String>, Option<String>) {
    let db = match Db::open() {
        Ok(db) => db,
        Err(error) => {
            tracing::warn!(%error, "could not open database for proxy attribution scopes");
            return (None, None);
        }
    };
    let workspace = match db.repo_root_for(worktree) {
        Ok(Some(repo)) => Some(format!("workspace:{repo}")),
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(%error, "could not resolve workspace proxy attribution scope");
            None
        }
    };
    let zone = match db.zone_of_worktree(worktree) {
        Ok(Some(zone)) => Some(format!("zone:{}", zone.name)),
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(%error, "could not resolve zone proxy attribution scope");
            None
        }
    };
    (workspace, zone)
}

/// Mints a per-worktree signed attribution key. HMAC authenticates its claims;
/// the nonce is only a discriminator. The key carries the worktree and agent
/// scopes for spend accounting and is not an upstream secret.
fn mint_attribution_key(
    worktree: &str,
    choice: &str,
    workspace: Option<&str>,
    zone: Option<&str>,
    secret: &[u8],
) -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    );
    h.write_u32(std::process::id());
    h.write(worktree.as_bytes());
    let nonce = format!("{:016x}", h.finish());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    thegn_core::proxy::attribution::encode_signed(
        &thegn_core::proxy::attribution::AttributionScope {
            scope: format!("worktree:{worktree}"),
            agent: Some(format!("agent:{choice}")),
            nonce,
            workspace: workspace.map(str::to_owned),
            zone: zone.map(str::to_owned),
            upstream: None,
            exp_ms: None,
        },
        secret,
        now.saturating_add(ATTRIBUTION_TTL_MS),
    )
}

/// The `[model_proxy]` table the supervisor should apply, with a generation
/// bumped on startup and on every successful config reload that changes it.
struct DesiredCell {
    state: std::sync::Mutex<(u64, Option<ModelProxyConfig>)>,
    changed: std::sync::Condvar,
}

impl DesiredCell {
    const fn new() -> Self {
        Self {
            state: std::sync::Mutex::new((0, None)),
            changed: std::sync::Condvar::new(),
        }
    }

    fn publish(&self, cfg: &ModelProxyConfig) -> u64 {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A reload that leaves `[model_proxy]` untouched (any unrelated config
        // edit) must not wake the supervisor: waking skips its crash backoff
        // and repeats the secret load, identity probe and possibly a respawn.
        if state.1.as_ref() == Some(cfg) {
            return state.0;
        }
        state.0 = state.0.saturating_add(1);
        state.1 = Some(cfg.clone());
        let generation = state.0;
        self.changed.notify_all();
        generation
    }

    fn snapshot(&self) -> (u64, Option<ModelProxyConfig>) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Wait up to `timeout` for a generation newer than `seen`.
    fn wait_newer(&self, seen: u64, timeout: Duration) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.0 > seen {
            return true;
        }
        let (state, _) = self
            .changed
            .wait_timeout_while(state, timeout, |(generation, _)| *generation <= seen)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.0 > seen
    }

    /// Wait until a newer desired generation is published, without polling.
    fn wait_newer_forever(&self, seen: u64) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _state = self
            .changed
            .wait_while(state, |(generation, _)| *generation <= seen)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
}

static SPAWNED: std::sync::Mutex<Option<std::process::Child>> = std::sync::Mutex::new(None);
static DESIRED: DesiredCell = DesiredCell::new();
static SUPERVISOR_STARTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SupervisorStep {
    Ensure,
    Restart,
    Stop,
    Idle,
}

fn supervisor_step(
    desired: &ModelProxyConfig,
    applied: Option<&ModelProxyConfig>,
) -> SupervisorStep {
    // Withdrawing the opt-in must take the exposed daemon down, not keep it as
    // the last good configuration.
    let revoked = listen_addr(desired).is_ok()
        && admitted_listen_addr(desired).is_err()
        && applied.is_some_and(|applied| !applied.listen_is_loopback());
    if !desired.enabled || revoked {
        if applied.is_some() {
            SupervisorStep::Stop
        } else {
            SupervisorStep::Idle
        }
    } else if applied.is_some_and(|applied| applied != desired) {
        SupervisorStep::Restart
    } else {
        SupervisorStep::Ensure
    }
}

/// Keep the last known good configuration as the supervisor's applied state
/// unless the replacement daemon has passed its authenticated readiness probe.
fn applied_after_restart(
    previous: &ModelProxyConfig,
    desired: &ModelProxyConfig,
    replacement_ready: bool,
) -> ModelProxyConfig {
    if replacement_ready {
        desired.clone()
    } else {
        previous.clone()
    }
}

fn applied_after_ensure(desired: &ModelProxyConfig) -> Option<ModelProxyConfig> {
    admitted_listen_addr(desired).ok().map(|_| desired.clone())
}

fn reap_spawned_child() -> bool {
    let mut spawned = SPAWNED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let status = match spawned.as_mut() {
        Some(child) => child.try_wait(),
        None => return false,
    };
    match status {
        Ok(Some(_status)) => {
            *spawned = None;
            true
        }
        Ok(None) => false,
        Err(error) => {
            tracing::debug!(target: "thegn::proxy", %error, "could not check model-proxy child status");
            false
        }
    }
}

fn ensure_spawn_slot(spawned_slot: &std::sync::Mutex<Option<std::process::Child>>) -> Result<()> {
    let mut spawned = spawned_slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let status = match spawned.as_mut() {
        Some(child) => child.try_wait(),
        None => return Ok(()),
    };
    match status {
        Ok(Some(_status)) => {
            *spawned = None;
            Ok(())
        }
        Ok(None) => Err(anyhow::anyhow!("previous tgproxy child has not exited")),
        Err(error) => Err(error).context("check prior tgproxy child before spawning"),
    }
}

/// Kill and reap only the child held by our `Child` handle after a failed
/// readiness probe. The handle remains bound to the process we spawned.
#[expect(
    clippy::disallowed_methods,
    reason = "called only by the supervisor thread or one-shot proxy CLI, both off the event loop"
)]
fn terminate_unready_spawned_child(
    spawned_slot: &std::sync::Mutex<Option<std::process::Child>>,
) -> Result<()> {
    let mut spawned = spawned_slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(child) = spawned.as_mut() else {
        return Ok(());
    };
    if let Some(_status) = child.try_wait().context("check unready tgproxy child")? {
        *spawned = None;
        return Ok(());
    }
    child.kill().context("terminate unready tgproxy child")?;
    child.wait().context("reap unready tgproxy child")?;
    *spawned = None;
    Ok(())
}

fn wait_for_proxy_exit(old_cfg: &ModelProxyConfig) -> bool {
    wait_for_proxy_exit_with(
        old_cfg,
        host_secret,
        reap_spawned_child,
        probe_with,
        Duration::from_millis(100),
    )
}

/// Polls until the old proxy is reaped or its listener is down. The secret and
/// listen address are loaded once, not on every poll: each load re-opens the
/// private runtime directory and re-reads and re-validates the secret file.
fn wait_for_proxy_exit_with(
    old_cfg: &ModelProxyConfig,
    mut load_secret: impl FnMut() -> Result<Vec<u8>>,
    mut reap: impl FnMut() -> bool,
    mut probe_addr: impl FnMut(SocketAddr, &[u8]) -> ProbeState,
    interval: Duration,
) -> bool {
    // A reaped child needs no secret or network work. Retry failed secret loads
    // on later polls, and cache the first usable probe target.
    let mut target = None;
    let mut exited = || {
        if reap() {
            return true;
        }
        if target.is_none() {
            target = listen_addr(old_cfg).ok().zip(load_secret().ok());
        }
        target
            .as_ref()
            .is_some_and(|(addr, secret)| matches!(probe_addr(*addr, secret), ProbeState::Down))
    };
    for _ in 0..50 {
        if exited() {
            return true;
        }
        std::thread::sleep(interval);
    }
    exited()
}

/// What a config reload does about the running proxy (THE-180).
#[derive(Debug, Clone, PartialEq, Eq)]
enum RestartPreflight {
    /// Stop the old proxy and start the new config.
    Proceed,
    /// The new config cannot start; keep the old proxy running. Carries the reason.
    KeepOld(String),
}

/// Decides, BEFORE the old proxy is stopped, whether a reloaded config can start.
/// Only a changed listen address is probed: an unchanged one is held by the old
/// proxy itself. `Down` and `Owned` proceed; anything else keeps the old proxy.
fn restart_preflight(
    old: &ModelProxyConfig,
    desired: &ModelProxyConfig,
    probe_new: impl FnOnce(SocketAddr) -> ProbeState,
) -> RestartPreflight {
    let new_addr = match admitted_listen_addr(desired) {
        Ok(addr) => addr,
        Err(error) => return RestartPreflight::KeepOld(error.to_string()),
    };
    let Ok(old_addr) = listen_addr(old) else {
        return RestartPreflight::KeepOld(format!(
            "invalid previous [model_proxy] listen address {:?}",
            old.listen
        ));
    };
    if new_addr == old_addr {
        return RestartPreflight::Proceed;
    }
    match probe_new(new_addr) {
        ProbeState::Down | ProbeState::Owned => RestartPreflight::Proceed,
        ProbeState::Foreign(reason) => RestartPreflight::KeepOld(format!(
            "the new listen address {} is held by a non-thegn or unauthenticated listener ({reason})",
            desired.listen
        )),
        ProbeState::Incompatible(version) => RestartPreflight::KeepOld(format!(
            "the new listen address {} is held by incompatible tgproxy protocol {version}",
            desired.listen
        )),
        ProbeState::LocalError(reason) => {
            RestartPreflight::KeepOld(format!("cannot load model-proxy secret: {reason}"))
        }
    }
}

/// The live wrapper: reads the host secret only when the listen address changed.
fn restart_preflight_live(old: &ModelProxyConfig, desired: &ModelProxyConfig) -> RestartPreflight {
    let Ok(old_addr) = listen_addr(old) else {
        return RestartPreflight::KeepOld(format!(
            "invalid previous [model_proxy] listen address {:?}",
            old.listen
        ));
    };
    let desired_addr = match admitted_listen_addr(desired) {
        Ok(addr) => addr,
        Err(error) => return RestartPreflight::KeepOld(error.to_string()),
    };
    if old_addr == desired_addr {
        return RestartPreflight::Proceed;
    }
    match host_secret() {
        Ok(secret) => restart_preflight(old, desired, |addr| probe_with(addr, &secret)),
        Err(error) => RestartPreflight::KeepOld(format!("cannot load model-proxy secret: {error}")),
    }
}

fn should_log_held_restart_warning(warning_logged: &mut bool) -> bool {
    if *warning_logged {
        false
    } else {
        *warning_logged = true;
        true
    }
}

fn supervisor_wait(step: SupervisorStep, failures: u32) -> Option<Duration> {
    if step == SupervisorStep::Idle {
        None
    } else if failures == 0 {
        Some(Duration::from_secs(15))
    } else {
        Some(
            thegn_core::backoff::calculate_backoff(
                thegn_core::backoff::ExhaustionKind::ServerError,
                failures,
            )
            .min(Duration::from_secs(120)),
        )
    }
}

/// Publishes the desired configuration and starts the background supervisor
/// once. Safe to call again on every successful config reload; the supervisor
/// applies changes off the UI loop and restarts crashes on a backoff schedule.
pub fn spawn_supervisor(cfg: &Config) {
    if crate::remote_mode::active() {
        return;
    }
    DESIRED.publish(&cfg.model_proxy);
    if !cfg.model_proxy.enabled
        || SUPERVISOR_STARTED.swap(true, std::sync::atomic::Ordering::SeqCst)
    {
        return;
    }
    thegn_core::thread_name::try_spawn_named("thegn-proxy-sup", move || {
            crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
            let mut applied: Option<ModelProxyConfig> = None;
            let mut failures: u32 = 0;
            let mut held_restart_warning_logged = false;
            loop {
                reap_spawned_child();
                let (seen, desired) = DESIRED.snapshot();
                let desired = desired.unwrap_or_default();
                let step = supervisor_step(&desired, applied.as_ref());
                let held: Option<String> = match (step, applied.as_ref()) {
                    (SupervisorStep::Restart, Some(old)) => {
                        match restart_preflight_live(old, &desired) {
                            RestartPreflight::KeepOld(reason) => Some(reason),
                            RestartPreflight::Proceed => None,
                        }
                    }
                    _ => None,
                };
                if held.is_none() {
                    held_restart_warning_logged = false;
                }
                match step {
                    SupervisorStep::Stop => {
                        match stop(&desired) {
                            Ok(true) => {
                                if let Some(old) = applied.as_ref()
                                    && !wait_for_proxy_exit(old)
                                {
                                    tracing::warn!(target: "thegn::proxy", "model proxy did not exit after being disabled");
                                }
                            }
                            Ok(false) => {}
                            Err(error) => {
                                tracing::warn!(target: "thegn::proxy", %error, "could not stop the disabled model proxy");
                            }
                        }
                        applied = None;
                        failures = 0;
                    }
                    SupervisorStep::Restart if held.is_some() => {
                        failures = failures.saturating_add(1);
                        if should_log_held_restart_warning(&mut held_restart_warning_logged)
                            && let Some(reason) = held.as_deref()
                        {
                            tracing::warn!(
                                target: "thegn::proxy",
                                %reason,
                                "reloaded model-proxy config cannot start; keeping the running proxy"
                            );
                        }
                        if let Some(old) = applied.as_ref() {
                            match ensure_running(old) {
                                Ok(true) => {}
                                Ok(false) => {
                                    tracing::debug!(
                                        target: "thegn::proxy",
                                        "last good model proxy is not ready while a reload is held"
                                    );
                                }
                                Err(error) => {
                                    tracing::debug!(
                                        target: "thegn::proxy",
                                        %error,
                                        "could not keep the last good model proxy running"
                                    );
                                }
                            }
                        }
                    }
                    SupervisorStep::Restart => {
                        let old = applied
                            .clone()
                            .expect("Restart has an applied config");
                        let stopped = match stop(&desired) {
                            Ok(true) => wait_for_proxy_exit(&old),
                            // A missing pid record is not proof that the old
                            // listener stopped. Only proceed if its address is
                            // actually down.
                            Ok(false) => matches!(probe(&old), ProbeState::Down),
                            Err(error) => {
                                tracing::warn!(target: "thegn::proxy", %error, "could not stop model proxy before applying reloaded config");
                                false
                            }
                        };
                        if !stopped {
                            failures = failures.saturating_add(1);
                            if failures == 1 {
                                tracing::warn!(target: "thegn::proxy", "model proxy did not exit after config reload");
                            }
                        } else {
                            let replacement_ready = match ensure_running(&desired) {
                                Ok(true) => {
                                    failures = 0;
                                    true
                                }
                                Ok(false) => {
                                    failures = failures.saturating_add(1);
                                    if failures == 1 {
                                        tracing::warn!(target: "thegn::proxy", "model proxy did not become ready after config reload");
                                    }
                                    false
                                }
                                Err(error) => {
                                    failures = failures.saturating_add(1);
                                    if failures == 1 {
                                        tracing::warn!(target: "thegn::proxy", %error, "could not apply reloaded model-proxy config");
                                    }
                                    false
                                }
                            };
                            if !replacement_ready {
                                match ensure_running(&old) {
                                    Ok(true) => tracing::warn!(
                                        target: "thegn::proxy",
                                        "model-proxy reload failed; restored the last good configuration"
                                    ),
                                    Ok(false) => tracing::warn!(
                                        target: "thegn::proxy",
                                        "model-proxy reload failed and the last good configuration did not become ready"
                                    ),
                                    Err(error) => tracing::warn!(
                                        target: "thegn::proxy",
                                        %error,
                                        "model-proxy reload failed and restoring the last good configuration also failed"
                                    ),
                                }
                            }
                            applied = Some(applied_after_restart(
                                &old,
                                &desired,
                                replacement_ready,
                            ));
                        }
                    }
                    SupervisorStep::Ensure => {
                        match ensure_running(&desired) {
                            Ok(true) => failures = 0,
                            Ok(false) => {
                                failures = failures.saturating_add(1);
                                if failures == 1 {
                                    tracing::warn!(target: "thegn::proxy", "model proxy did not become ready");
                                }
                            }
                            Err(error) => {
                                failures = failures.saturating_add(1);
                                if failures == 1 {
                                    tracing::warn!(target: "thegn::proxy", %error, "could not ensure model proxy is running");
                                }
                            }
                        }
                        applied = applied_after_ensure(&desired);
                    }
                    SupervisorStep::Idle => {}
                }
                if step == SupervisorStep::Stop || step == SupervisorStep::Idle {
                    DESIRED.wait_newer_forever(seen);
                    continue;
                }
                if let Some(wait) = supervisor_wait(step, failures) {
                    DESIRED.wait_newer(seen, wait);
                }
            }
        })
        // best-effort: a supervisor that never starts must not stop the
        // compositor from coming up. But a background supervisor that silently
        // fails to exist is exactly the kind of absence nobody notices, so log
        // it before dropping the error.
        .inspect_err(|e| {
            SUPERVISOR_STARTED.store(false, std::sync::atomic::Ordering::SeqCst);
            tracing::warn!(
                target: "thegn::proxy",
                "model-proxy supervisor thread could not be spawned: {e}"
            );
            // best-effort: spawn failure already warned by the inspect_err above
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn pid_state_rejects_malformed_and_extreme_values() {
        for raw in [
            "",
            "pid=\nstart_time=1\n",
            "pid=0\nstart_time=1\n",
            "pid=2147483648\nstart_time=1\n",
            "pid=4294967295\nstart_time=1\n",
            "pid=12\n",
            "pid=12\nstart_time=wat\n",
            "pid=12\nstart_time=1\nextra=x\n",
            "pid=12\npid=13\nstart_time=1\n",
        ] {
            assert_eq!(parse_pid_state(raw), None, "accepted {raw:?}");
        }
    }

    #[test]
    fn malformed_state_never_reaches_termination() {
        for raw in ["", "pid=0\nstart_time=1\n", "pid=not-a-pid\nstart_time=1\n"] {
            assert!(!stop_pid_state(raw));
        }
    }

    #[test]
    fn fake_listener_never_passes_identity_probe() {
        let secret = b"fake-listener-test-secret";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0u8; 512];
                let count = stream.read(&mut request).unwrap();
                assert!(count > 0);
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    )
                    .unwrap();
            }
        });
        let cfg = ModelProxyConfig {
            enabled: true,
            listen: addr.to_string(),
            ..Default::default()
        };
        assert!(matches!(probe_with(addr, secret), ProbeState::Foreign(_)));
        assert!(
            ensure_running_with_secret(&cfg, secret)
                .unwrap_err()
                .to_string()
                .contains("non-thegn")
        );
        let mut app_cfg = Config {
            model_proxy: cfg,
            ..Default::default()
        };
        app_cfg.agents.push(thegn_core::config::NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            name: "test-agent".into(),
            command: "unused".into(),
            hints: vec![],
            provider: None,
            harness: None,
            model: None,
            env: Default::default(),
            permissions: vec![],
            resume: false,
            route_via_proxy: true,
            drawer_scope: None,
            drawer_cwd: None,
        });
        let mut scopes_looked_up = false;
        assert!(matches!(
            agent_proxy_env_with_secret_scopes(&app_cfg, "test-agent", "/tmp/wt", secret, |_| {
                scopes_looked_up = true;
                (None, None)
            }),
            ProxyEnvDecision::Skipped(_)
        ));
        assert!(!scopes_looked_up);
        server.join().unwrap();
    }

    #[test]
    fn concurrent_supervisors_accept_the_same_authenticated_instance() {
        let secret = b"concurrent-supervisor-test-secret".to_vec();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server_secret = secret.clone();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut chunk = [0u8; 128];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let count = stream.read(&mut chunk).unwrap();
                    assert_ne!(count, 0, "identity request ended before its headers");
                    request.extend_from_slice(&chunk[..count]);
                    assert!(request.len() <= 512, "identity request headers too large");
                }
                let request = String::from_utf8_lossy(&request);
                let challenge = request
                    .split("challenge=")
                    .nth(1)
                    .unwrap()
                    .split_whitespace()
                    .next()
                    .unwrap();
                let proof =
                    thegn_core::proxy::attribution::identity_proof(&server_secret, challenge);
                let body = format!(
                    r#"{{"protocol":{},"proof":"{proof}"}}"#,
                    thegn_core::proxy::attribution::IDENTITY_PROTOCOL_VERSION
                );
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let cfg = ModelProxyConfig {
            listen: addr.to_string(),
            ..Default::default()
        };
        let left_cfg = cfg.clone();
        let right_cfg = cfg;
        let left_secret = secret.clone();
        let right_secret = secret.clone();
        let left = std::thread::spawn(move || {
            ensure_running_with_secret(&left_cfg, &left_secret).unwrap()
        });
        let right = std::thread::spawn(move || {
            ensure_running_with_secret(&right_cfg, &right_secret).unwrap()
        });
        assert!(left.join().unwrap());
        assert!(right.join().unwrap());
        server.join().unwrap();
    }

    #[test]
    fn protocol_and_proof_are_both_required() {
        let secret = b"secret";
        let challenge = "00aa";
        let proof = thegn_core::proxy::attribution::identity_proof(secret, challenge);
        // The prior release's daemon (protocol 1) is never reused.
        let prior_version = format!(r#"{{"protocol":1,"proof":"{proof}"}}"#);
        assert_eq!(
            verify_probe_response(secret, challenge, 200, prior_version.as_bytes()),
            ProbeState::Incompatible(1)
        );
        let wrong_proof = br#"{"protocol":2,"proof":"00"}"#;
        assert!(matches!(
            verify_probe_response(secret, challenge, 200, wrong_proof),
            ProbeState::Foreign(_)
        ));
        let valid = format!(r#"{{"protocol":2,"proof":"{proof}"}}"#);
        assert_eq!(
            verify_probe_response(secret, challenge, 200, valid.as_bytes()),
            ProbeState::Owned
        );
    }

    #[test]
    fn minted_attribution_binds_worktree_and_agent_for_seven_days() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let key = mint_attribution_key(
            "/repo/wt",
            "reviewer",
            Some("workspace:/repo"),
            Some("zone:c"),
            b"mint-test-secret",
        );
        let claims =
            thegn_core::proxy::attribution::verify(&key, b"mint-test-secret", now).unwrap();
        assert_eq!(claims.scope, "worktree:/repo/wt");
        assert_eq!(claims.agent.as_deref(), Some("agent:reviewer"));
        assert_eq!(claims.workspace.as_deref(), Some("workspace:/repo"));
        assert_eq!(claims.zone.as_deref(), Some("zone:c"));
        let remaining = claims.exp_ms.unwrap() - now;
        assert!((ATTRIBUTION_TTL_MS..=ATTRIBUTION_TTL_MS + 1000).contains(&remaining));
    }

    #[test]
    fn old_proxy_404_explains_pid_bound_replacement() {
        let state = verify_probe_response(b"secret", "challenge", 404, b"not found");
        let ProbeState::Foreign(reason) = state else {
            panic!("expected a foreign listener");
        };
        assert!(reason.contains("older tgproxy"));
        assert!(reason.contains("thegn proxy stop"));
        assert!(reason.contains("restart"));
    }

    #[test]
    fn concurrent_secret_creations_read_the_single_winner() {
        let root = std::env::temp_dir().join(format!(
            "tgproxy-secret-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        std::fs::create_dir_all(&root).unwrap();
        thegn_core::fsperm::ensure_private_dir(&root).unwrap();
        let a = root.clone();
        let b = root.clone();
        let first = std::thread::spawn(move || {
            let dir = thegn_core::fsperm::open_private_dir(&a).unwrap();
            secret_for_dir(&dir).unwrap()
        });
        let second = std::thread::spawn(move || {
            let dir = thegn_core::fsperm::open_private_dir(&b).unwrap();
            secret_for_dir(&dir).unwrap()
        });
        assert_eq!(first.join().unwrap(), second.join().unwrap());
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn host_secret_refuses_a_world_readable_existing_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("secret");
        std::fs::write(
            &path,
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        )
        .unwrap();
        if !set_test_mode(&path, 0o644) {
            return;
        }

        let error = read_host_secret(&path).unwrap_err();
        assert!(format!("{error:#}").contains("world-accessible"));
    }

    #[test]
    fn host_secret_refuses_group_and_world_readable_existing_files() {
        let directory = tempfile::tempdir().unwrap();
        for mode in [0o640, 0o644] {
            let path = directory.path().join(format!("secret-{mode:o}"));
            std::fs::write(
                &path,
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            )
            .unwrap();
            if !set_test_mode(&path, mode) {
                return;
            }

            let error = read_host_secret(&path).unwrap_err();
            let chain = format!("{error:#}");
            assert!(chain.contains("accessible"), "{chain}");
        }
    }

    #[test]
    fn host_secret_accepts_a_private_newline_terminated_key() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("secret");
        let key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        std::fs::write(&path, format!("{key}\n")).unwrap();
        if !set_test_mode(&path, 0o600) {
            return;
        }
        assert_eq!(
            read_host_secret(&path).unwrap(),
            thegn_core::proxy::attribution::parse_secret_hex(key).unwrap()
        );
    }

    #[test]
    fn malformed_listen_is_reported_and_never_uses_the_default_address() {
        let cfg = ModelProxyConfig {
            enabled: true,
            listen: "localhost:8383".into(),
            ..Default::default()
        };

        let error = listen_addr(&cfg).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("invalid [model_proxy] listen address")
        );
        assert!(
            ensure_running_with_secret(&cfg, b"secret")
                .unwrap_err()
                .to_string()
                .contains("invalid [model_proxy] listen address")
        );

        let app_cfg = Config {
            model_proxy: cfg,
            agents: vec![thegn_core::config::NamedCommand {
                backends: Vec::new(),
                name: "test-agent".into(),
                command: "unused".into(),
                hints: vec![],
                provider: None,
                harness: None,
                model: None,
                env: Default::default(),
                permissions: vec![],
                resume: false,
                route_via_proxy: true,
                drawer_scope: None,
                drawer_cwd: None,
                failover: Default::default(),
                params: Default::default(),
            }],
            ..Default::default()
        };
        assert!(matches!(
            agent_proxy_env(&app_cfg, "test-agent", "/tmp/wt"),
            ProxyEnvDecision::Skipped(reason)
                if reason.contains("invalid [model_proxy] listen address")
        ));
    }

    #[test]
    fn a_refused_listen_is_never_started_or_reused() {
        let exposed = ModelProxyConfig {
            enabled: true,
            listen: "0.0.0.0:47998".into(),
            ..Default::default()
        };
        let slot = std::sync::Mutex::new(None);
        let error = ensure_running_with_secret_using(&exposed, b"secret", &slot, || {
            panic!("a refused listen must not spawn")
        })
        .unwrap_err();
        assert!(error.to_string().contains("allow_non_loopback"), "{error}");
        assert!(applied_after_ensure(&exposed).is_none());

        let loopback = ModelProxyConfig {
            enabled: true,
            ..Default::default()
        };
        assert!(matches!(
            restart_preflight(&loopback, &exposed, |_| panic!("must not probe")),
            RestartPreflight::KeepOld(reason) if reason.contains("allow_non_loopback")
        ));
        let opted_in = ModelProxyConfig {
            allow_non_loopback: true,
            ..exposed.clone()
        };
        assert_eq!(
            supervisor_step(&exposed, Some(&opted_in)),
            SupervisorStep::Stop
        );
        assert_eq!(
            supervisor_step(&exposed, Some(&loopback)),
            SupervisorStep::Restart
        );
    }

    #[test]
    fn malformed_cold_start_does_not_block_valid_reload_readiness() {
        let malformed = ModelProxyConfig {
            enabled: true,
            listen: "localhost:8383".into(),
            ..Default::default()
        };
        let mut applied = None;
        assert_eq!(
            supervisor_step(&malformed, applied.as_ref()),
            SupervisorStep::Ensure
        );
        assert!(ensure_running_with_secret(&malformed, b"reload-test-secret").is_err());
        applied = applied_after_ensure(&malformed);
        assert!(applied.is_none());

        let secret = b"reload-test-secret";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server_secret = secret.to_vec();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 128];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let count = stream.read(&mut chunk).unwrap();
                assert_ne!(count, 0);
                request.extend_from_slice(&chunk[..count]);
            }
            let request = String::from_utf8_lossy(&request);
            let challenge = request
                .split("challenge=")
                .nth(1)
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap();
            let proof = thegn_core::proxy::attribution::identity_proof(&server_secret, challenge);
            let body = format!(
                r#"{{"protocol":{},"proof":"{proof}"}}"#,
                thegn_core::proxy::attribution::IDENTITY_PROTOCOL_VERSION
            );
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let valid = ModelProxyConfig {
            enabled: true,
            listen: addr.to_string(),
            ..Default::default()
        };
        assert_eq!(
            supervisor_step(&valid, applied.as_ref()),
            SupervisorStep::Ensure
        );
        assert!(ensure_running_with_secret(&valid, secret).unwrap());
        applied = applied_after_ensure(&valid);
        assert_eq!(applied, Some(valid));
        server.join().unwrap();
    }

    #[test]
    fn readiness_path_reaps_children_after_no_bind_and_unanswered_probe() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let no_bind_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let no_bind_addr = no_bind_listener.local_addr().unwrap();
        drop(no_bind_listener);
        let no_bind_cfg = ModelProxyConfig {
            enabled: true,
            listen: no_bind_addr.to_string(),
            ..Default::default()
        };
        let no_bind_slot = std::sync::Mutex::new(None);
        assert!(
            !ensure_running_with_secret_using(
                &no_bind_cfg,
                b"readiness-test-secret",
                &no_bind_slot,
                || spawn_sleeping_child(&no_bind_slot),
            )
            .unwrap()
        );
        assert!(
            no_bind_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none()
        );
        ensure_spawn_slot(&no_bind_slot).unwrap();
        spawn_sleeping_child(&no_bind_slot).unwrap();
        terminate_unready_spawned_child(&no_bind_slot).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let cfg = ModelProxyConfig {
            enabled: true,
            listen: addr.to_string(),
            ..Default::default()
        };
        let slot = std::sync::Mutex::new(None);
        let error = ensure_running_with_secret_using(&cfg, b"readiness-test-secret", &slot, || {
            spawn_hanging_probe_child(&slot, addr)
        })
        .unwrap_err();
        assert!(format!("{error:#}").contains("identity response unavailable"));
        assert!(
            slot.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none()
        );
        ensure_spawn_slot(&slot).unwrap();
        spawn_sleeping_child(&slot).unwrap();
        terminate_unready_spawned_child(&slot).unwrap();
    }

    #[test]
    fn readiness_child_binds_and_never_answers() {
        let Ok(addr) = std::env::var("THEGN_PROXY_TEST_HANG_ADDR") else {
            return;
        };
        let listener = TcpListener::bind(addr).unwrap();
        let (_stream, _) = listener.accept().unwrap();
        std::thread::sleep(Duration::from_secs(30));
    }

    fn spawn_sleeping_child(slot: &std::sync::Mutex<Option<std::process::Child>>) -> Result<bool> {
        let child = std::process::Command::new("sleep")
            .arg("30")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .context("spawn sleeping test child")?;
        *slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(child);
        Ok(true)
    }

    fn spawn_hanging_probe_child(
        slot: &std::sync::Mutex<Option<std::process::Child>>,
        addr: SocketAddr,
    ) -> Result<bool> {
        // libtest names omit the crate prefix that `module_path!` carries.
        let module = module_path!()
            .split_once("::")
            .map_or(module_path!(), |(_, rest)| rest);
        let test_name = format!("{module}::readiness_child_binds_and_never_answers");
        let child = std::process::Command::new(std::env::current_exe()?)
            .arg("--exact")
            .arg(test_name)
            .env("THEGN_PROXY_TEST_HANG_ADDR", addr.to_string())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .context("spawn hanging-probe test child")?;
        *slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(child);
        Ok(true)
    }

    fn set_test_mode(path: &std::path::Path, mode: u32) -> bool {
        match thegn_core::fsperm::set_mode_for_test(path, mode) {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => false,
            Err(error) => panic!("could not set fixture mode: {error}"),
        }
    }

    fn make_tgproxy(directory: &std::path::Path, mode: u32) -> PathBuf {
        let path = directory.join("tgproxy");
        std::fs::write(&path, b"fixture").unwrap();
        if crate::platform::sound_process::test_support::UNIX {
            thegn_core::fsperm::set_mode_for_test(&path, mode).unwrap();
        }
        path
    }

    #[test]
    fn find_tgproxy_prefers_the_sibling_of_thegn() {
        let sibling_dir = tempfile::tempdir().unwrap();
        let path_dir = tempfile::tempdir().unwrap();
        let sibling = make_tgproxy(sibling_dir.path(), 0o755);
        make_tgproxy(path_dir.path(), 0o755);
        let path_var = std::env::join_paths([path_dir.path()]).unwrap();

        assert_eq!(
            find_tgproxy_in(Some(sibling_dir.path()), Some(&path_var)),
            Some(sibling)
        );
    }

    #[test]
    fn find_tgproxy_falls_back_to_path() {
        let first_dir = tempfile::tempdir().unwrap();
        let second_dir = tempfile::tempdir().unwrap();
        let expected = make_tgproxy(second_dir.path(), 0o755);
        let path_var = std::env::join_paths([first_dir.path(), second_dir.path()]).unwrap();

        assert_eq!(find_tgproxy_in(None, Some(&path_var)), Some(expected));
    }

    #[test]
    fn find_tgproxy_skips_non_executable_sibling_for_path_copy() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }

        let sibling_dir = tempfile::tempdir().unwrap();
        let path_dir = tempfile::tempdir().unwrap();
        make_tgproxy(sibling_dir.path(), 0o644);
        let path_copy = make_tgproxy(path_dir.path(), 0o755);
        let path_var = std::env::join_paths([path_dir.path()]).unwrap();

        let found = find_tgproxy_in(Some(sibling_dir.path()), Some(&path_var)).unwrap();
        assert_eq!(found, path_copy);
        let report = tgproxy_report_in(Some(sibling_dir.path()), Some(&path_var));
        assert!(report.contains(&path_copy.display().to_string()));
        assert!(report.contains("skipped non-executable"));
    }

    #[test]
    fn tgproxy_exe_in_uses_the_executable_sibling() {
        let sibling_dir = tempfile::tempdir().unwrap();
        let path_dir = tempfile::tempdir().unwrap();
        let sibling = make_tgproxy(sibling_dir.path(), 0o755);
        make_tgproxy(path_dir.path(), 0o755);
        let path_var = std::env::join_paths([path_dir.path()]).unwrap();

        assert_eq!(
            tgproxy_exe_in(Some(sibling_dir.path()), Some(&path_var)),
            sibling.to_string_lossy().into_owned()
        );
    }

    #[test]
    fn tgproxy_exe_in_skips_a_non_executable_sibling_for_path() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }

        let sibling_dir = tempfile::tempdir().unwrap();
        let path_dir = tempfile::tempdir().unwrap();
        make_tgproxy(sibling_dir.path(), 0o644);
        let path_copy = make_tgproxy(path_dir.path(), 0o755);
        let path_var = std::env::join_paths([path_dir.path()]).unwrap();

        assert_eq!(
            tgproxy_exe_in(Some(sibling_dir.path()), Some(&path_var)),
            path_copy.to_string_lossy().into_owned()
        );
    }

    #[test]
    fn tgproxy_exe_in_falls_back_to_bare_name() {
        assert_eq!(tgproxy_exe_in(None, None), "tgproxy");
    }

    #[test]
    fn tgproxy_report_in_names_a_skipped_sibling() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }

        let sibling_dir = tempfile::tempdir().unwrap();
        let sibling = make_tgproxy(sibling_dir.path(), 0o644);
        let empty_path = std::ffi::OsStr::new("");
        let report = tgproxy_report_in(Some(sibling_dir.path()), Some(empty_path));

        assert!(report.contains("not installed"));
        assert!(report.contains("skipped non-executable"));
        assert!(report.contains(&sibling.display().to_string()));
    }

    #[test]
    fn skipped_tgproxy_sibling_names_only_a_non_executable_sibling() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }

        assert_eq!(skipped_tgproxy_sibling(None), None);

        let non_executable_dir = tempfile::tempdir().unwrap();
        let non_executable = make_tgproxy(non_executable_dir.path(), 0o644);
        assert_eq!(
            skipped_tgproxy_sibling(Some(non_executable_dir.path())),
            Some(non_executable)
        );

        let executable_dir = tempfile::tempdir().unwrap();
        make_tgproxy(executable_dir.path(), 0o755);
        assert_eq!(skipped_tgproxy_sibling(Some(executable_dir.path())), None);

        let directory_dir = tempfile::tempdir().unwrap();
        let sibling_directory = directory_dir.path().join("tgproxy");
        std::fs::create_dir(&sibling_directory).unwrap();
        assert_eq!(
            skipped_tgproxy_sibling(Some(directory_dir.path())),
            Some(sibling_directory)
        );

        let empty_dir = tempfile::tempdir().unwrap();
        assert_eq!(skipped_tgproxy_sibling(Some(empty_dir.path())), None);
    }

    #[test]
    fn find_tgproxy_is_none_when_absent_or_not_executable() {
        let directory = tempfile::tempdir().unwrap();
        let path_var = std::env::join_paths([directory.path()]).unwrap();

        if crate::platform::sound_process::test_support::UNIX {
            make_tgproxy(directory.path(), 0o644);
            assert_eq!(find_tgproxy_in(None, Some(&path_var)), None);
            std::fs::remove_file(directory.path().join("tgproxy")).unwrap();
        }

        std::fs::create_dir(directory.path().join("tgproxy")).unwrap();
        assert_eq!(find_tgproxy_in(None, Some(&path_var)), None);
        assert_eq!(find_tgproxy_in(None, None), None);
    }

    #[test]
    fn tgproxy_status_line_names_the_path_or_says_not_installed() {
        // A real executable file (the running test binary): the status line names its path.
        let exe = std::env::current_exe().unwrap();
        let found = exe.as_path();
        assert_eq!(
            tgproxy_status_line(Some(found)),
            found.display().to_string()
        );

        let absent = tgproxy_status_line(None);
        assert!(absent.contains("not installed"));
        assert!(absent.contains("cargo install --path crates/thegn-proxy"));
    }

    #[test]
    fn supervisor_step_stops_a_proxy_disabled_by_reload() {
        let desired = ModelProxyConfig::default();
        let applied = ModelProxyConfig {
            enabled: true,
            ..ModelProxyConfig::default()
        };

        assert_eq!(
            supervisor_step(&desired, Some(&applied)),
            SupervisorStep::Stop
        );
    }

    #[test]
    fn supervisor_step_restarts_on_a_changed_config() {
        let desired = ModelProxyConfig {
            enabled: true,
            listen: "127.0.0.1:47999".into(),
            ..ModelProxyConfig::default()
        };
        let applied = ModelProxyConfig {
            enabled: true,
            ..ModelProxyConfig::default()
        };

        assert_eq!(
            supervisor_step(&desired, Some(&applied)),
            SupervisorStep::Restart
        );
    }

    #[test]
    fn failed_reload_keeps_the_last_good_config_as_applied() {
        let last_good = ModelProxyConfig {
            enabled: true,
            listen: "127.0.0.1:47996".into(),
            ..ModelProxyConfig::default()
        };
        let desired = ModelProxyConfig {
            listen: "127.0.0.1:47995".into(),
            ..last_good.clone()
        };

        assert_eq!(
            applied_after_restart(&last_good, &desired, false),
            last_good
        );
        assert_eq!(applied_after_restart(&last_good, &desired, true), desired);
    }

    #[test]
    fn supervisor_step_ensures_an_unchanged_enabled_config() {
        let desired = ModelProxyConfig {
            enabled: true,
            ..ModelProxyConfig::default()
        };
        let applied = desired.clone();

        assert_eq!(
            supervisor_step(&desired, Some(&applied)),
            SupervisorStep::Ensure
        );
        assert_eq!(supervisor_step(&desired, None), SupervisorStep::Ensure);
    }

    #[test]
    fn supervisor_step_idles_while_disabled_and_never_applied() {
        assert_eq!(
            supervisor_step(&ModelProxyConfig::default(), None),
            SupervisorStep::Idle
        );
    }

    #[test]
    fn restart_preflight_keeps_the_old_proxy_when_the_new_listen_is_foreign() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 512];
            let count = stream.read(&mut request).unwrap();
            assert!(count > 0);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .unwrap();
        });
        let old = ModelProxyConfig {
            enabled: true,
            ..Default::default()
        };
        let desired = ModelProxyConfig {
            enabled: true,
            listen: addr.to_string(),
            ..Default::default()
        };

        let result = restart_preflight(&old, &desired, |addr| {
            probe_with(addr, b"preflight-test-secret")
        });

        match result {
            RestartPreflight::KeepOld(reason) => {
                assert!(reason.contains("non-thegn"), "unexpected reason: {reason}");
                assert!(
                    reason.contains(&desired.listen),
                    "unexpected reason: {reason}"
                );
            }
            RestartPreflight::Proceed => panic!("foreign listener must keep the old proxy"),
        }
        server.join().expect("foreign listener thread");
    }

    #[test]
    fn restart_preflight_proceeds_when_the_listen_is_unchanged() {
        let old = ModelProxyConfig {
            enabled: true,
            ..Default::default()
        };
        let desired = old.clone();

        assert_eq!(
            restart_preflight(&old, &desired, |_| {
                panic!("an unchanged listen address must not be probed")
            }),
            RestartPreflight::Proceed
        );
    }

    #[test]
    fn restart_preflight_proceeds_when_the_new_listen_is_free_or_already_owned() {
        let old = ModelProxyConfig {
            enabled: true,
            ..Default::default()
        };
        let desired = ModelProxyConfig {
            enabled: true,
            listen: "127.0.0.1:47999".into(),
            ..Default::default()
        };

        assert_eq!(
            restart_preflight(&old, &desired, |_| ProbeState::Down),
            RestartPreflight::Proceed
        );
        assert_eq!(
            restart_preflight(&old, &desired, |_| ProbeState::Owned),
            RestartPreflight::Proceed
        );
    }

    #[test]
    fn restart_preflight_keeps_the_old_proxy_on_an_incompatible_listener_or_a_secret_error() {
        let old = ModelProxyConfig {
            enabled: true,
            ..Default::default()
        };
        let desired = ModelProxyConfig {
            enabled: true,
            listen: "127.0.0.1:47999".into(),
            ..Default::default()
        };

        let incompatible = restart_preflight(&old, &desired, |_| ProbeState::Incompatible(9));
        assert!(matches!(
            incompatible,
            RestartPreflight::KeepOld(reason) if reason.contains("incompatible tgproxy protocol 9")
        ));

        let local_error = restart_preflight(&old, &desired, |_| {
            ProbeState::LocalError("no secret".into())
        });
        assert!(matches!(
            local_error,
            RestartPreflight::KeepOld(reason) if reason.contains("cannot load model-proxy secret")
        ));
    }

    #[test]
    fn restart_preflight_probes_only_the_new_address() {
        let old = ModelProxyConfig {
            enabled: true,
            ..Default::default()
        };
        let desired = ModelProxyConfig {
            enabled: true,
            listen: "127.0.0.1:47999".into(),
            ..Default::default()
        };
        let mut seen = None;

        let result = restart_preflight(&old, &desired, |addr| {
            seen = Some(addr);
            ProbeState::Down
        });

        assert_eq!(result, RestartPreflight::Proceed);
        assert_eq!(seen, Some(listen_addr(&desired).unwrap()));
        assert_ne!(seen, Some(listen_addr(&old).unwrap()));
    }

    #[test]
    fn restart_preflight_warning_logs_once_per_held_streak() {
        let mut warning_logged = false;

        assert!(should_log_held_restart_warning(&mut warning_logged));
        assert!(!should_log_held_restart_warning(&mut warning_logged));

        warning_logged = false;
        assert!(should_log_held_restart_warning(&mut warning_logged));
    }

    #[test]
    fn supervisor_wait_has_no_timeout_only_for_idle() {
        assert_eq!(supervisor_wait(SupervisorStep::Idle, 0), None);
        assert_eq!(
            supervisor_wait(SupervisorStep::Ensure, 0),
            Some(Duration::from_secs(15))
        );
        assert_eq!(
            supervisor_wait(SupervisorStep::Stop, 0),
            Some(Duration::from_secs(15))
        );
        // Three failures reach the backoff ceiling, which carries no jitter;
        // fewer failures draw jitter from the wall clock per call.
        let expected_backoff = thegn_core::backoff::calculate_backoff(
            thegn_core::backoff::ExhaustionKind::ServerError,
            3,
        )
        .min(Duration::from_secs(120));
        assert_eq!(
            supervisor_wait(SupervisorStep::Restart, 3),
            Some(expected_backoff)
        );
        let jittered = supervisor_wait(SupervisorStep::Restart, 1).expect("restart waits");
        assert!(jittered > Duration::ZERO && jittered <= Duration::from_secs(120));
    }

    #[test]
    fn raw_api_keys_are_rejected_without_replacing_config_and_valid_refs_are_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        thegn_core::fsperm::ensure_private_dir(dir.path()).unwrap();
        let private = thegn_core::fsperm::open_private_dir(dir.path()).unwrap();
        let cfg = ModelProxyConfig {
            enabled: true,
            providers: vec![thegn_core::config_model_proxy::ProviderEntry {
                name: "anthropic".into(),
                api_key: "sk-raw-literal-test-key".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let previous = serde_json::to_vec(&ModelProxyConfig::default()).unwrap();
        std::fs::write(&path, &previous).unwrap();
        let error = write_config_to_dir(&private, "config.json", &cfg).unwrap_err();
        assert!(error.to_string().contains("anthropic"));
        assert!(!error.to_string().contains("sk-raw-literal-test-key"));
        assert_eq!(std::fs::read(&path).unwrap(), previous);

        let raw_multi_key = ModelProxyConfig {
            providers: vec![thegn_core::config_model_proxy::ProviderEntry {
                name: "openai".into(),
                api_keys: vec!["sk-another-raw-test-key".into()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let error = write_config_to_dir(&private, "config.json", &raw_multi_key).unwrap_err();
        assert!(error.to_string().contains("openai"));
        assert!(!error.to_string().contains("sk-another-raw-test-key"));
        assert_eq!(std::fs::read(&path).unwrap(), previous);

        let valid = ModelProxyConfig {
            providers: vec![thegn_core::config_model_proxy::ProviderEntry {
                name: "anthropic".into(),
                api_key: "env:ANTHROPIC_API_KEY".into(),
                api_keys: vec!["file:/run/secrets/anthropic".into()],
                ..Default::default()
            }],
            ..Default::default()
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        write_config_to_dir(&private, "config.json", &valid).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        let parsed: ModelProxyConfig = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed, valid);
        if let Some(mode) = thegn_core::fsperm::mode_bits(&path).unwrap() {
            assert_eq!(
                mode & 0o077,
                0,
                "config mode {mode:o} is group/world accessible"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn pid_publication_keeps_open_reader_on_complete_previous_record() {
        let dir = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(dir.path()).unwrap();
        let private = thegn_core::fsperm::open_private_dir(dir.path()).unwrap();
        write_pid_state(&private, 101, Some(1001)).unwrap();
        let mut old_reader = std::fs::File::open(dir.path().join("tgproxy.pid")).unwrap();

        write_pid_state(&private, 202, Some(2002)).unwrap();

        let mut old_record = String::new();
        old_reader.read_to_string(&mut old_record).unwrap();
        assert_eq!(old_record, encode_pid_state(101, Some(1001)));
        let new_record = std::fs::read_to_string(dir.path().join("tgproxy.pid")).unwrap();
        assert_eq!(new_record, encode_pid_state(202, Some(2002)));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn discarded_unpublished_child_is_reaped_not_left_a_zombie() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn long-lived fixture child");
        let pid = child.id();
        assert!(crate::platform::proxy_process_start_time(pid).is_some());
        discard_unpublished_child(child);
        // A zombie keeps its /proc entry (and so its start time) until reaped.
        assert_eq!(
            crate::platform::proxy_process_start_time(pid),
            None,
            "discarded child {pid} was left unreaped"
        );
    }

    #[test]
    #[expect(clippy::disallowed_methods)]
    fn failed_termination_does_not_wait_for_live_child() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn long-lived fixture child");
        let started = std::time::Instant::now();
        let reaped = discard_unpublished_child_with(&mut child, |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "injected termination failure",
            ))
        });
        assert!(!reaped);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(child.try_wait().unwrap().is_none());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn reap_spawned_child_clears_an_exited_child() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn short-lived fixture child");
        let mut stdout = child.stdout.take().expect("capture fixture stdout");
        std::io::Read::read_to_end(&mut stdout, &mut Vec::new())
            .expect("wait for fixture child stdout to close");
        let exit_deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            if child.try_wait().expect("poll fixture child exit").is_some() {
                break;
            }
            assert!(
                std::time::Instant::now() < exit_deadline,
                "fixture child did not exit before reap deadline"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        *SPAWNED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(child);

        assert!(reap_spawned_child(), "one reap pass clears an exited child");
        assert!(
            SPAWNED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none()
        );
    }

    #[test]
    fn desired_cell_publish_bumps_the_generation_and_keeps_the_latest() {
        let cell = DesiredCell::new();
        let first = ModelProxyConfig {
            enabled: true,
            ..ModelProxyConfig::default()
        };
        let second = ModelProxyConfig {
            enabled: true,
            listen: "127.0.0.1:47999".into(),
            ..ModelProxyConfig::default()
        };

        assert_eq!(cell.publish(&first), 1);
        assert_eq!(cell.publish(&second), 2);
        assert_eq!(cell.snapshot(), (2, Some(second)));
    }

    #[test]
    fn desired_cell_wait_returns_early_on_publish() {
        let cell = std::sync::Arc::new(DesiredCell::new());
        let publisher_cell = std::sync::Arc::clone(&cell);
        let publisher = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            publisher_cell.publish(&ModelProxyConfig::default());
        });
        let started = std::time::Instant::now();

        let woke = cell.wait_newer(0, Duration::from_secs(10));
        let elapsed = started.elapsed();
        publisher.join().unwrap();
        assert!(woke);
        assert!(elapsed < Duration::from_secs(5));
    }

    #[test]
    fn desired_cell_wait_times_out_without_a_publish() {
        let cell = DesiredCell::new();

        assert!(!cell.wait_newer(0, Duration::from_millis(20)));
    }

    #[test]
    fn desired_cell_ignores_an_unchanged_republish() {
        let cell = DesiredCell::new();
        let cfg = ModelProxyConfig {
            enabled: true,
            ..ModelProxyConfig::default()
        };

        assert_eq!(cell.publish(&cfg), 1);
        // An unrelated config reload republishes the same table: no new
        // generation, so a supervisor waiting on generation 1 stays asleep.
        assert_eq!(cell.publish(&cfg), 1);
        assert!(!cell.wait_newer(1, Duration::from_millis(20)));
        let changed = ModelProxyConfig {
            listen: "127.0.0.1:47996".into(),
            ..cfg
        };
        assert_eq!(cell.publish(&changed), 2);
        assert!(cell.wait_newer(1, Duration::from_millis(20)));
    }

    #[test]
    fn wait_for_proxy_exit_loads_the_secret_once() {
        let cfg = ModelProxyConfig {
            enabled: true,
            ..ModelProxyConfig::default()
        };
        let loads = std::cell::Cell::new(0u32);
        let probes = std::cell::Cell::new(0u32);
        let exited = wait_for_proxy_exit_with(
            &cfg,
            || {
                loads.set(loads.get() + 1);
                Ok(b"test-secret".to_vec())
            },
            || false,
            |_addr, secret| {
                assert_eq!(secret, b"test-secret");
                probes.set(probes.get() + 1);
                if probes.get() >= 5 {
                    ProbeState::Down
                } else {
                    ProbeState::Owned
                }
            },
            Duration::ZERO,
        );

        assert!(exited);
        assert_eq!(probes.get(), 5);
        assert_eq!(loads.get(), 1, "the secret is loaded once per wait");
    }

    #[test]
    fn wait_for_proxy_exit_reaps_before_loading_or_probing() {
        let cfg = ModelProxyConfig {
            enabled: true,
            ..ModelProxyConfig::default()
        };
        let exited = wait_for_proxy_exit_with(
            &cfg,
            || -> Result<Vec<u8>> { panic!("secret must not load after a successful reap") },
            || true,
            |_addr, _secret| panic!("probe must not run after a successful reap"),
            Duration::ZERO,
        );

        assert!(exited);
    }

    #[test]
    fn wait_for_proxy_exit_retries_a_failed_secret_load() {
        let cfg = ModelProxyConfig {
            enabled: true,
            ..ModelProxyConfig::default()
        };
        let loads = std::cell::Cell::new(0u32);
        let probes = std::cell::Cell::new(0u32);
        let exited = wait_for_proxy_exit_with(
            &cfg,
            || {
                loads.set(loads.get() + 1);
                if loads.get() == 1 {
                    Err(anyhow::anyhow!("secret temporarily unreadable"))
                } else {
                    Ok(b"test-secret".to_vec())
                }
            },
            || false,
            |_addr, secret| {
                assert_eq!(secret, b"test-secret");
                probes.set(probes.get() + 1);
                ProbeState::Down
            },
            Duration::ZERO,
        );

        assert!(exited);
        assert_eq!(loads.get(), 2);
        assert_eq!(probes.get(), 1);
    }

    #[test]
    fn wait_for_proxy_exit_without_a_secret_ends_only_on_reap() {
        let cfg = ModelProxyConfig {
            enabled: true,
            ..ModelProxyConfig::default()
        };
        let reaps = std::cell::Cell::new(0u32);
        let exited = wait_for_proxy_exit_with(
            &cfg,
            || Err(anyhow::anyhow!("no secret")),
            || {
                reaps.set(reaps.get() + 1);
                reaps.get() >= 3
            },
            |_addr, _secret| panic!("no probe without a secret"),
            Duration::ZERO,
        );
        assert!(exited);
        assert!(!wait_for_proxy_exit_with(
            &cfg,
            || Err(anyhow::anyhow!("no secret")),
            || false,
            |_addr, _secret| panic!("no probe without a secret"),
            Duration::ZERO,
        ));
    }

    mod reload_and_disabled {
        use super::*;
        use std::collections::BTreeMap;
        use std::net::TcpListener;
        use thegn_core::config::NamedCommand;
        use thegn_core::config_model_proxy::{
            BudgetBreach, BudgetConfig, BudgetLimit, ProviderEntry, RouteEntry, RoutingStrategy,
        };

        fn named_command(source: &str) -> NamedCommand {
            toml::from_str(source).expect("agent entry")
        }

        #[test]
        fn disabled_proxy_skips_an_opted_in_agent_without_touching_the_network() {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let cfg = Config {
                model_proxy: ModelProxyConfig {
                    enabled: false,
                    listen: listener.local_addr().unwrap().to_string(),
                    ..ModelProxyConfig::default()
                },
                agents: vec![named_command(
                    "name = \"claude\"\ncommand = \"claude\"\nroute_via_proxy = true\n",
                )],
                ..Config::default()
            };

            match agent_proxy_env(&cfg, "claude", "/tmp/wt") {
                ProxyEnvDecision::Skipped(reason) => {
                    assert_eq!(reason, "[model_proxy] disabled");
                }
                _ => panic!("an opted-in agent must be skipped while the proxy is disabled"),
            }
            assert!(matches!(
                listener.accept(),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
            ));
        }

        #[test]
        fn non_opted_in_agents_are_left_alone_even_when_the_proxy_is_enabled() {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let cfg = Config {
                model_proxy: ModelProxyConfig {
                    enabled: true,
                    listen: listener.local_addr().unwrap().to_string(),
                    ..ModelProxyConfig::default()
                },
                agents: vec![named_command("name = \"plain\"\ncommand = \"plain\"\n")],
                ..Config::default()
            };

            assert!(matches!(
                agent_proxy_env(&cfg, "plain", "/tmp/wt"),
                ProxyEnvDecision::NotRequested
            ));
            assert!(matches!(
                agent_proxy_env(&cfg, "nope", "/tmp/wt"),
                ProxyEnvDecision::NotRequested
            ));
            assert!(matches!(
                listener.accept(),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
            ));
        }

        #[test]
        fn disabled_proxy_never_publishes_a_restart_or_start() {
            assert_eq!(
                supervisor_step(&ModelProxyConfig::default(), None),
                SupervisorStep::Idle
            );
            let disabled_with_changed_listen = ModelProxyConfig {
                listen: "127.0.0.1:47998".into(),
                ..ModelProxyConfig::default()
            };
            assert_eq!(
                supervisor_step(&disabled_with_changed_listen, None),
                SupervisorStep::Idle
            );
        }

        #[test]
        fn every_reloadable_field_class_restarts_the_running_proxy() {
            let base = ModelProxyConfig {
                enabled: true,
                ..ModelProxyConfig::default()
            };
            let changed = vec![
                (
                    "listen",
                    ModelProxyConfig {
                        listen: "127.0.0.1:47997".into(),
                        ..base.clone()
                    },
                ),
                (
                    "allow_non_loopback",
                    ModelProxyConfig {
                        allow_non_loopback: true,
                        ..base.clone()
                    },
                ),
                (
                    "routing",
                    ModelProxyConfig {
                        routing: RoutingStrategy::CostAware,
                        ..base.clone()
                    },
                ),
                (
                    "usage_aware",
                    ModelProxyConfig {
                        usage_aware: true,
                        ..base.clone()
                    },
                ),
                (
                    "last_resort",
                    ModelProxyConfig {
                        last_resort: true,
                        ..base.clone()
                    },
                ),
                (
                    "first_byte_timeout_secs",
                    ModelProxyConfig {
                        first_byte_timeout_secs: 46,
                        ..base.clone()
                    },
                ),
                (
                    "idle_timeout_secs",
                    ModelProxyConfig {
                        idle_timeout_secs: 121,
                        ..base.clone()
                    },
                ),
                (
                    "heartbeat_secs",
                    ModelProxyConfig {
                        heartbeat_secs: 11,
                        ..base.clone()
                    },
                ),
                (
                    "providers",
                    ModelProxyConfig {
                        providers: vec![ProviderEntry {
                            name: "p".into(),
                            ..ProviderEntry::default()
                        }],
                        ..base.clone()
                    },
                ),
                (
                    "routes",
                    ModelProxyConfig {
                        routes: vec![RouteEntry {
                            name: "r".into(),
                            ..RouteEntry::default()
                        }],
                        ..base.clone()
                    },
                ),
                (
                    "aliases",
                    ModelProxyConfig {
                        aliases: BTreeMap::from([("fast".into(), "r".into())]),
                        ..base.clone()
                    },
                ),
                (
                    "budget.enabled",
                    ModelProxyConfig {
                        budget: BudgetConfig {
                            enabled: true,
                            ..base.budget.clone()
                        },
                        ..base.clone()
                    },
                ),
                (
                    "budget.on_breach",
                    ModelProxyConfig {
                        budget: BudgetConfig {
                            on_breach: BudgetBreach::Refuse,
                            ..base.budget.clone()
                        },
                        ..base.clone()
                    },
                ),
                (
                    "budget.window_secs",
                    ModelProxyConfig {
                        budget: BudgetConfig {
                            window_secs: 3600,
                            ..base.budget.clone()
                        },
                        ..base.clone()
                    },
                ),
                (
                    "budget.scopes",
                    ModelProxyConfig {
                        budget: BudgetConfig {
                            scopes: BTreeMap::from([(
                                "default".into(),
                                BudgetLimit {
                                    tokens: Some(1000),
                                    cost_usd: None,
                                },
                            )]),
                            ..base.budget.clone()
                        },
                        ..base.clone()
                    },
                ),
            ];

            assert_eq!(
                supervisor_step(&base, Some(&base)),
                SupervisorStep::Ensure,
                "unchanged config"
            );
            for (field, desired) in changed {
                assert_eq!(
                    supervisor_step(&desired, Some(&base)),
                    SupervisorStep::Restart,
                    "changed field class: {field}"
                );
            }
        }

        #[test]
        fn enabled_transitions_start_and_stop_the_owned_proxy() {
            let enabled = ModelProxyConfig {
                enabled: true,
                ..ModelProxyConfig::default()
            };
            let disabled = ModelProxyConfig::default();

            assert_eq!(
                supervisor_step(&enabled, None),
                SupervisorStep::Ensure,
                "disabled to enabled starts the desired proxy"
            );
            assert_eq!(
                supervisor_step(&disabled, Some(&enabled)),
                SupervisorStep::Stop,
                "enabled to disabled stops the applied proxy"
            );
            assert_eq!(
                supervisor_step(&disabled, None),
                SupervisorStep::Idle,
                "a stopped disabled proxy remains idle"
            );
        }

        #[test]
        fn reload_field_guard_lists_every_model_proxy_field() {
            // Adding a field to either config struct breaks this guard at compile time;
            // add a row to every_reloadable_field_class_restarts_the_running_proxy too.
            let ModelProxyConfig {
                enabled: _,
                listen: _,
                allow_non_loopback: _,
                routing: _,
                usage_aware: _,
                last_resort: _,
                first_byte_timeout_secs: _,
                idle_timeout_secs: _,
                heartbeat_secs: _,
                providers: _,
                routes: _,
                aliases: _,
                budget: _,
            } = ModelProxyConfig::default();
            let BudgetConfig {
                enabled: _,
                on_breach: _,
                window_secs: _,
                scopes: _,
            } = BudgetConfig::default();
        }
    }
}
