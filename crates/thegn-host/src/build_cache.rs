//! Build- and hook-tooling caches for interactive panes.
//!
//! Two concerns, both driven by `[disk]`:
//!  * the env a pane needs for a shared `sccache` compile cache and a
//!    worktree-isolated subdirectory under the configured target root
//!    ([`build_env_vars`]), and
//!  * making the target and pre-commit hook FRAMEWORK caches
//!    (`prek`/`pre-commit`) — writable *inside* a sandbox that binds `$HOME`
//!    read-only ([`inject_cache_mounts`]). Without the latter, `git commit` hooks
//!    die with "Read-only file system" and agents fall back to `--no-verify`.
//!
//! Extracted from `agent.rs` (pinned at its god-file ratchet ceiling).

use sha2::{Digest, Sha256};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use thegn_core::config::{Config, SandboxCompilerCache};
use thegn_core::sandbox::{Backend, Mount, SandboxSpec};
use thegn_proc::Limits;

const CACHE_ENDPOINT_VARS: &[&str] = &[
    "SCCACHE_SERVER_UDS",
    "SCCACHE_SERVER_PORT",
    "SCCACHE_ENDPOINT",
    "SCCACHE_REDIS",
    "SCCACHE_MEMCACHED",
];
const KACHE_VARS: &[&str] = &[
    "KACHE_SOCKET_PATH",
    "KACHE_RUNTIME_DIR",
    "KACHE_CACHE_DIR",
    "KACHE_CONFIG",
    "KACHE_HOST_CONFIG",
];
const KACHE_CREDENTIAL_PREFIXES: &[&str] = &["KACHE_S3_", "AWS_"];
const WRAPPER_VARS: &[&str] = &["RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WRAPPER"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SandboxCacheDecision {
    pub active: bool,
    pub reason: String,
}

fn decision_path() -> std::path::PathBuf {
    thegn_core::util::thegn_dir().join("state/compiler-cache-last.json")
}

/// Replace every byte outside `[A-Za-z0-9.-]` with `_`. Lossy by design, so
/// callers append `short_hash` of the raw input to keep distinct inputs apart.
fn sanitize_segment(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .take(96)
        .collect()
}

/// A short, stable digest of the raw (unsanitized) input. It keeps two inputs
/// that sanitize to the same text (`x y` and `x_y`, `/a/b_c` and `/a_b/c`) on
/// distinct private directories.
fn short_hash(raw: &str) -> String {
    short_hash_bytes(raw.as_bytes())
}

fn short_hash_bytes(raw: &[u8]) -> String {
    let digest = thegn_core::util::hex_lower(Sha256::digest(raw));
    digest[..12].to_string()
}

fn sandbox_caches_base() -> std::path::PathBuf {
    #[cfg(test)]
    {
        std::env::temp_dir().join(format!("thegn-sandbox-caches-test-{}", std::process::id()))
    }
    #[cfg(not(test))]
    {
        thegn_core::util::thegn_dir().join("state/sandbox-caches")
    }
}

/// Root of the per-sandbox private caches. A cache the sandbox may write must
/// never be one the host later executes (hook environments, build outputs,
/// compiler-cache objects), so each sandbox gets its own directory here and the
/// host's real cache is not mounted writable at all.
fn isolated_cache_root(sandbox: &str) -> std::path::PathBuf {
    let mut seg = sanitize_segment(sandbox);
    if seg.is_empty() || seg.chars().all(|c| c == '.') {
        seg = "_".to_string();
    }
    sandbox_caches_base().join(format!("{seg}-{}", short_hash(sandbox)))
}

fn sandbox_identity(name: &str, worktree: &Path) -> String {
    format!(
        "{name}-{}",
        short_hash_bytes(worktree.as_os_str().as_encoded_bytes())
    )
}

/// Rewrite a writable cache mount so its host source is the sandbox-private copy
/// of `dest`; the in-sandbox path is unchanged.
fn isolate_cache_mount(mut m: Mount, sandbox: &str) -> Mount {
    let key = format!(
        "{}-{}",
        sanitize_segment(m.dest.trim_start_matches('/')),
        short_hash(&m.dest)
    );
    m.host = isolated_cache_root(sandbox)
        .join(key)
        .to_string_lossy()
        .into_owned();
    m
}

/// One sandbox's fail-soft compiler-wrapper plumbing. The wrapper directory is
/// written by the host and bound read-only; the log directory is the only part
/// the sandbox may write. Both live under the sandbox's own
/// `isolated_cache_root`, so no other sandbox ever executes or reads them.
/// The names cannot collide with an `isolate_cache_mount` key, which always
/// ends in `-` and 12 hex digits.
struct CompilerCacheDirs {
    wrapper: std::path::PathBuf,
    log: std::path::PathBuf,
}

const FALLBACK_LOG: &str = "fallback.log";
/// Longest fallback line the doctor repeats; the wrapper's own line is shorter.
const FALLBACK_LINE_CHARS: usize = 240;
const WRAPPER_DIR: &str = "compiler-cache-wrapper";
const LOG_DIR: &str = "compiler-cache-log";

fn compiler_cache_dirs(sandbox: &str) -> CompilerCacheDirs {
    let root = isolated_cache_root(sandbox);
    compiler_cache_dirs_at_root(root)
}

fn compiler_cache_dirs_for_spec(spec: &SandboxSpec) -> CompilerCacheDirs {
    compiler_cache_dirs(&sandbox_identity(&spec.name, &spec.worktree))
}

fn compiler_cache_dirs_at_root(root: std::path::PathBuf) -> CompilerCacheDirs {
    CompilerCacheDirs {
        wrapper: root.join(WRAPPER_DIR),
        log: root.join(LOG_DIR),
    }
}

/// The bind mounts for one sandbox's wrapper plumbing: the wrapper read-only,
/// the fallback log read-write. Both are path-preserving, because the wrapper
/// script names its log by absolute path.
fn compiler_cache_mounts(existing: &[Mount], dirs: &CompilerCacheDirs) -> Vec<Mount> {
    let path = |p: &Path| p.to_string_lossy().into_owned();
    let mut out = Vec::new();
    let wrapper = Mount {
        host: path(&dirs.wrapper),
        dest: path(&dirs.wrapper),
        ro: true,
        cache: false,
    };
    // A read-only bind is valid over any parent, writable or not, so it is
    // kept unless the exact path is already mounted.
    if !existing
        .iter()
        .any(|m| m.host == wrapper.host && m.dest == wrapper.dest && m.ro)
    {
        out.push(wrapper);
    }
    let log = Mount {
        host: path(&dirs.log),
        dest: path(&dirs.log),
        ro: false,
        cache: false,
    };
    if thegn_core::sandbox_mounts::keep_cfg_mount(existing, &log) {
        out.push(log);
    }
    out
}

/// Longest fallback line the doctor reports. The host-written wrapper emits a
/// short fixed ASCII sentence, so anything longer is not its output.
const FALLBACK_LINE_MAX_CHARS: usize = 160;

/// Reduce one line of a sandbox-writable fallback log to text that is safe to
/// print on the operator's terminal. The log directory is the one part of the
/// wrapper plumbing a sandbox may write, so its content is untrusted: control
/// bytes (ESC, BEL, CR) would otherwise reach `thegn doctor` output verbatim and
/// drive the host terminal. Only printable ASCII survives; every other
/// character becomes `?`, and the result is trimmed and length-capped.
fn display_safe_fallback_line(raw: &str) -> String {
    raw.trim()
        .chars()
        .take(FALLBACK_LINE_MAX_CHARS)
        .map(|c| {
            if c == ' ' || c.is_ascii_graphic() {
                c
            } else {
                '?'
            }
        })
        .collect::<String>()
        .trim()
        .to_string()
}

/// The newest runtime-fallback line any sandbox has recorded under `base`.
/// Every sandbox writes its own log, so the doctor reports the most recent one.
fn latest_fallback_line(base: &Path) -> Option<String> {
    let entries = std::fs::read_dir(base).ok()?;
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let log = entry.path().join(LOG_DIR).join(FALLBACK_LOG);
            let modified = std::fs::symlink_metadata(&log).ok()?.modified().ok()?;
            let bytes = read_bounded_regular_file(&log, 4096)?;
            let text = String::from_utf8(bytes).ok()?;
            // The sandbox owns this file, and the doctor prints the line on
            // the host terminal. Apply shared control/bidi/whitespace
            // sanitization, then enforce the stricter printable-ASCII cap.
            let line = thegn_core::inbox::sanitize_text(text.lines().last()?, FALLBACK_LINE_CHARS);
            let line = display_safe_fallback_line(&line);
            if line.is_empty() {
                return None;
            }
            Some((modified, line))
        })
        .max_by_key(|(modified, _)| *modified)
        .map(|(_, line)| line)
}

/// Prepare an isolated cache overmount: create the private source and make sure
/// the in-sandbox destination exists as an (empty) directory on the host, then
/// report whether the mount should be kept. bwrap must create a missing
/// destination inside the read-only `$HOME` bind and fails with exit 1
/// ("Read-only file system") when it cannot, so the mountpoint has to exist
/// before launch. The parent check runs on the destination path, because the
/// private source lives elsewhere.
fn prepare_isolated_mount(existing: &[Mount], m: &Mount) -> bool {
    let _ = std::fs::create_dir_all(&m.host); // best-effort: a later write reports the real failure
    let _ = std::fs::create_dir_all(&m.dest); // best-effort: empty mountpoint only; no host cache content
    let at_dest = Mount {
        host: m.dest.clone(),
        ..m.clone()
    };
    thegn_core::sandbox_mounts::keep_cfg_mount(existing, &at_dest)
}

fn write_fail_soft_wrapper_in(
    sccache: &str,
    dir: &Path,
    log_dir: &Path,
    timeout: &str,
) -> Option<String> {
    for d in [dir, log_dir] {
        std::fs::create_dir_all(d).ok()?;
        crate::platform::restrict_dir_owner_only_checked(d).ok()?;
    }
    let path = dir.join("sccache-fail-soft");
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let temporary = dir.join(format!(
        ".sccache-fail-soft.{}.{}",
        std::process::id(),
        stamp
    ));
    let log = log_dir.join(FALLBACK_LOG);
    let script = format!(
        "#!/bin/sh\ncompiler=$1\nshift\nunset SCCACHE_IGNORE_SERVER_IO_ERROR\n{} \"$compiler\" \"$@\"\nstatus=$?\n[ \"$status\" -eq 0 ] && exit 0\nif {} 2s {} \"$compiler\" --version >/dev/null 2>&1; then\n  exit \"$status\"\nfi\nprintf '%s\\n' \"thegn: sccache transport unavailable after exit $status; retrying compiler directly\" >&2\ntmp={}.$$\nprintf '%s\\n' \"sccache transport unavailable after exit $status; retried compiler directly\" > \"$tmp\" 2>/dev/null && mv -f -- \"$tmp\" {} 2>/dev/null || true\nexec \"$compiler\" \"$@\"\n",
        thegn_core::util::sh_quote(sccache),
        thegn_core::util::sh_quote(timeout),
        thegn_core::util::sh_quote(sccache),
        thegn_core::util::sh_quote(&log.to_string_lossy()),
        thegn_core::util::sh_quote(&log.to_string_lossy()),
    );
    crate::platform::publish_private_executable(&temporary, &path, script.as_bytes()).ok()?;
    Some(path.to_string_lossy().into_owned())
}

fn read_bounded_regular_file(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    use std::io::Read;

    let file = crate::platform::open_nofollow(path).ok()?;
    if !file.metadata().ok()?.file_type().is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(max_bytes).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

pub(crate) fn record_sandbox_cache_decision(
    cfg: &Config,
    repo_root: &Path,
    backend: Backend,
    decision: &SandboxCacheDecision,
) {
    let path = decision_path();
    let Some(parent) = path.parent() else { return };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let value = sandbox_cache_decision_json(cfg, repo_root, backend, decision);
    if let Ok(bytes) = serde_json::to_vec_pretty(&value) {
        let _ = std::fs::write(path, bytes); // best-effort: diagnostic state must never block a launch
    }
}

/// The diagnostic record of one launch decision. The repository path is
/// written lossily: `json!` panics on a value that fails to serialize, and a
/// `Path` that is not UTF-8 is one.
fn sandbox_cache_decision_json(
    cfg: &Config,
    repo_root: &Path,
    backend: Backend,
    decision: &SandboxCacheDecision,
) -> serde_json::Value {
    serde_json::json!({
        "authority": "sandbox.compiler_cache",
        "mode": cfg.sandbox.compiler_cache.as_str(),
        "backend": backend.label(),
        "repo": repo_root.to_string_lossy(),
        "active": decision.active,
        "reason": decision.reason,
        "recorded_at_unix": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default(),
    })
}

pub(crate) fn sandbox_cache_doctor_json(
    cfg: &Config,
    config_path: Option<std::path::PathBuf>,
    cli_overrides: &[String],
) -> serde_json::Value {
    let repo = std::env::current_dir().unwrap_or_default();
    let data_path = sandbox_sccache_dir(cfg, &repo);
    let host_binary = thegn_core::util::which_path("sccache");
    let host_available = host_binary.is_some();
    let data_exists = data_path.as_ref().is_some_and(|p| Path::new(p).is_dir());
    let data_read_only = data_path
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.permissions().readonly());
    let last_probe = std::fs::read(decision_path())
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    let last_fallback = latest_fallback_line(&sandbox_caches_base());
    let provenance = thegn_core::config_resolve::explain(
        &thegn_core::config::ProcessEnv,
        cli_overrides,
        config_path,
        "sandbox.compiler_cache",
        None,
    );
    // An unexplainable source is reported as such, never as a Builtin origin.
    let (origin, source_trace) = match &provenance {
        Ok(provenance) => (
            provenance.origin.as_str().to_string(),
            provenance
                .trace
                .iter()
                .map(|(layer, value)| {
                    serde_json::json!({
                        "layer": layer.as_str(),
                        "value": value,
                    })
                })
                .collect::<Vec<_>>(),
        ),
        Err(error) => (format!("unadmitted: {error}"), Vec::new()),
    };
    serde_json::json!({
        "authority": "sandbox.compiler_cache",
        "mode": cfg.sandbox.compiler_cache.as_str(),
        "origin": origin,
        "source_trace": source_trace,
        "candidate_inputs": {
            "disk_sccache": cfg.disk.sccache,
            // The devShell sanitizer never passes RUSTC_WRAPPER.
            "devshell_wrapper": serde_json::Value::Null,
            "process_wrapper": std::env::var("RUSTC_WRAPPER")
                .ok()
                .filter(|value| !value.trim().is_empty()),
            "kache_auto_supported": false,
            "note": "candidate inputs cannot authorize sandbox cache use",
        },
        "wrapper": {
            "host_available": host_available,
            "host_path": host_binary,
        },
        "data": {
            "host_path": data_path.clone(),
            "host_exists": data_exists,
            "host_read_only": data_read_only,
        },
        "transport": if cfg.sandbox.compiler_cache == SandboxCompilerCache::Auto {
            serde_json::json!({
                "kind": "private sandbox UDS",
                "endpoint": "/tmp/thegn-sccache.sock",
                "inherited_host_endpoint": false,
                "fail_soft": "app-owned wrapper retries only after a bounded compiler-version transport probe fails",
            })
        } else {
            serde_json::json!({
                "kind": "none",
                "endpoint": null,
                "inherited_host_endpoint": false,
                "fail_soft": "plain rustc",
            })
        },
        "contained": {
            "supported_backend": "bwrap",
            "grants": if cfg.sandbox.compiler_cache == SandboxCompilerCache::Auto {
                let per_sandbox = sandbox_caches_base().join("<sandbox>");
                serde_json::json!([
                    data_path,
                    format!("{} (read-only)", per_sandbox.join(WRAPPER_DIR).display()),
                    format!("{} (read-write)", per_sandbox.join(LOG_DIR).display()),
                ])
            } else {
                serde_json::json!([])
            },
            "last_launch_probe": last_probe,
            "note": "other backends are not proven and fall back to plain rustc",
        },
        "last_runtime_fallback": last_fallback,
        "remediation": if cfg.sandbox.compiler_cache == SandboxCompilerCache::Off {
            "set [sandbox].compiler_cache = \"auto\" to opt in; off already guarantees plain rustc"
        } else if std::env::var("RUSTC_WRAPPER")
            .ok()
            .is_some_and(|value| is_kache_wrapper(&value))
        {
            "kache is not admitted by auto yet; use sccache or set [sandbox].compiler_cache = \"off\""
        } else if !host_available {
            "install sccache on the host, or set [sandbox].compiler_cache = \"off\""
        } else {
            "inspect the last contained probe; unsupported or failed backends use plain rustc safely"
        },
    })
}

/// Resolve a configured build path: `~`/`~/…` expands to home; a relative path
/// resolves against the repo root (so a shared `target/` is per-repo).
pub(crate) fn resolve_build_path(raw: &str, repo_root: &Path) -> String {
    let expanded = thegn_core::util::expand_tilde(raw);
    let p = Path::new(&expanded);
    if p.is_absolute() {
        expanded
    } else {
        repo_root.join(p).to_string_lossy().into_owned()
    }
}

/// Where the shared `sccache` compile cache lives when `[disk] sccache` is on:
/// the configured `sccache_dir` (tilde/relative-resolved), or sccache's own
/// default `~/.cache/sccache`. `None` when sccache is disabled. Config-gated only
/// (the PATH check for the actual `RUSTC_WRAPPER` lives in [`build_env_vars`]), so
/// it's a pure function of config + `$HOME` — the single source of truth shared by
/// the pane env and the sandbox cache mount so they can never disagree.
pub(crate) fn resolved_sccache_dir(cfg: &Config, repo_root: &Path) -> Option<String> {
    if !cfg.disk.sccache {
        return None;
    }
    sandbox_sccache_dir(cfg, repo_root)
}

fn sandbox_sccache_dir(cfg: &Config, repo_root: &Path) -> Option<String> {
    sccache_dir_at_home(cfg, repo_root, std::env::var("HOME").ok().as_deref())
}

/// The sccache data directory for an explicit inherited `$HOME`. An empty
/// `$HOME` counts as unresolved, as it does for `overmount_caches_at_home`:
/// it would otherwise point sccache at an unwritable `/.cache/sccache`.
fn sccache_dir_at_home(cfg: &Config, repo_root: &Path, home: Option<&str>) -> Option<String> {
    if cfg.disk.sccache_dir.is_empty() {
        home.filter(|home| !home.is_empty())
            .map(|home| format!("{home}/.cache/sccache"))
    } else {
        Some(resolve_build_path(&cfg.disk.sccache_dir, repo_root))
    }
}

fn is_sccache_wrapper(value: &str) -> bool {
    Path::new(value.trim())
        .file_name()
        .is_some_and(|name| name == "sccache" || name == "sccache-fail-soft")
}

fn is_kache_wrapper(value: &str) -> bool {
    Path::new(value.trim())
        .file_name()
        .is_some_and(|name| name == "kache")
}

fn is_managed_cache_wrapper(value: &str) -> bool {
    is_sccache_wrapper(value) || is_kache_wrapper(value)
}

fn block(spec: &mut SandboxSpec, key: &str) {
    spec.env_overrides.remove(key);
    if !spec.env_block.iter().any(|present| present == key) {
        spec.env_block.push(key.to_string());
    }
}

fn effective_var<'a>(
    spec: &'a SandboxSpec,
    agent_env: &'a [(String, String)],
    key: &str,
) -> Option<&'a str> {
    agent_env
        .iter()
        .rev()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
        .or_else(|| spec.env_overrides.get(key).map(String::as_str))
        .or_else(|| {
            spec.env
                .iter()
                .rev()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.as_str())
        })
}

fn strip_kache_state(spec: &mut SandboxSpec, agent_env: &[(String, String)]) {
    for key in KACHE_VARS {
        block(spec, key);
    }
    let credential_keys = spec
        .env
        .iter()
        .map(|(key, _)| key.as_str())
        .chain(spec.env_overrides.keys().map(String::as_str))
        .chain(agent_env.iter().map(|(key, _)| key.as_str()))
        .filter(|key| {
            KACHE_CREDENTIAL_PREFIXES
                .iter()
                .any(|prefix| key.starts_with(prefix))
        })
        .map(str::to_owned)
        .collect::<std::collections::BTreeSet<_>>();
    for key in credential_keys {
        block(spec, &key);
    }
    // `env_block` only affects inherited/passthrough values. Explicit spec.env
    // entries are used directly by OCI creation and must be removed as well.
    spec.env.retain(|(key, _)| {
        !KACHE_VARS.contains(&key.as_str())
            && !KACHE_CREDENTIAL_PREFIXES
                .iter()
                .any(|prefix| key.starts_with(prefix))
    });
    for key in KACHE_VARS {
        spec.env_overrides.remove(*key);
    }
    for key in agent_env.iter().map(|(key, _)| key.as_str()).filter(|key| {
        KACHE_CREDENTIAL_PREFIXES
            .iter()
            .any(|prefix| key.starts_with(prefix))
    }) {
        block(spec, key);
    }
}

fn strip_managed_cache(spec: &mut SandboxSpec, agent_env: &[(String, String)]) {
    for key in WRAPPER_VARS {
        if effective_var(spec, agent_env, key).is_some_and(is_managed_cache_wrapper) {
            block(spec, key);
        }
    }
    for key in CACHE_ENDPOINT_VARS {
        block(spec, key);
    }
    spec.env_overrides.remove("SCCACHE_DIR");
    block(spec, "SCCACHE_IGNORE_SERVER_IO_ERROR");
    strip_kache_state(spec, agent_env);
}

fn status_with_timeout(argv: &[String], timeout: Duration) -> bool {
    let Some((program, args)) = argv.split_first() else {
        return false;
    };
    let mut command = Command::new(program);
    command.args(args);
    let limits = Limits {
        quiesce_after_leader: Some(Duration::ZERO),
        ..Limits::silent(timeout)
    };
    thegn_proc::run(&mut command, &limits, &AtomicBool::new(false)).success()
}

/// Apply the sole sandbox compiler-cache authority after all build, dev-shell,
/// bundle, and agent env contributors have been composed. A custom non-managed
/// cache wrapper is deliberately left alone. `auto` is currently proven for
/// local bwrap only; every other backend degrades to plain rustc instead of guessing.
pub(crate) fn apply_sandbox_compiler_cache(
    spec: &mut SandboxSpec,
    cfg: &Config,
    repo_root: &Path,
    agent_env: &[(String, String)],
) -> SandboxCacheDecision {
    apply_sandbox_compiler_cache_with(spec, cfg, repo_root, agent_env, |probe| {
        status_with_timeout(probe, Duration::from_secs(4))
    })
}

fn apply_sandbox_compiler_cache_with<F>(
    spec: &mut SandboxSpec,
    cfg: &Config,
    repo_root: &Path,
    agent_env: &[(String, String)],
    probe: F,
) -> SandboxCacheDecision
where
    F: FnOnce(&[String]) -> bool,
{
    apply_sandbox_compiler_cache_with_tools(
        spec,
        cfg,
        repo_root,
        agent_env,
        thegn_core::util::which_path("sccache"),
        thegn_core::util::which_path("timeout"),
        write_fail_soft_wrapper_in,
        probe,
    )
}

#[allow(clippy::too_many_arguments)]
fn apply_sandbox_compiler_cache_with_tools<F, W>(
    spec: &mut SandboxSpec,
    cfg: &Config,
    repo_root: &Path,
    agent_env: &[(String, String)],
    sccache: Option<String>,
    timeout: Option<String>,
    write_wrapper: W,
    probe: F,
) -> SandboxCacheDecision
where
    F: FnOnce(&[String]) -> bool,
    W: FnOnce(&str, &Path, &Path, &str) -> Option<String>,
{
    if cfg.sandbox.compiler_cache == SandboxCompilerCache::Off {
        strip_managed_cache(spec, agent_env);
        return SandboxCacheDecision {
            active: false,
            reason: "disabled by [sandbox].compiler_cache=off".to_string(),
        };
    }

    let wrapper = WRAPPER_VARS
        .iter()
        .find_map(|key| effective_var(spec, agent_env, key));
    if wrapper.is_some_and(|value| !is_managed_cache_wrapper(value)) {
        strip_kache_state(spec, agent_env);
        return SandboxCacheDecision {
            active: false,
            reason: "custom compiler wrapper preserved; managed cache policy not applied"
                .to_string(),
        };
    }
    if wrapper.is_some_and(is_kache_wrapper) {
        strip_managed_cache(spec, agent_env);
        return SandboxCacheDecision {
            active: false,
            reason: "kache is not yet supported by sandbox compiler_cache=auto; using rustc"
                .to_string(),
        };
    }
    let Some(binary) = sccache else {
        strip_managed_cache(spec, agent_env);
        return SandboxCacheDecision {
            active: false,
            reason: "sccache is not available on the host; using rustc directly".to_string(),
        };
    };
    let Some(cache_dir) = sandbox_sccache_dir(cfg, repo_root) else {
        strip_managed_cache(spec, agent_env);
        return SandboxCacheDecision {
            active: false,
            reason: "sccache data directory could not be resolved; using rustc directly"
                .to_string(),
        };
    };
    if spec.backend != Backend::Bwrap || !spec.placement.is_local() {
        strip_managed_cache(spec, agent_env);
        return SandboxCacheDecision {
            active: false,
            reason: format!(
                "compiler-cache containment is not proven for {}; using rustc directly",
                spec.backend.label()
            ),
        };
    }
    if matches!(
        spec.file_access,
        thegn_core::config::FileAccess::All | thegn_core::config::FileAccess::Host
    ) {
        strip_managed_cache(spec, agent_env);
        return SandboxCacheDecision {
            active: false,
            reason: "compiler wrapper cannot be protected under unrestricted file access; using rustc directly".to_string(),
        };
    }
    let dirs = compiler_cache_dirs_for_spec(spec);
    if spec.mounts.iter().any(|mount| {
        !mount.ro
            && (Path::new(&dirs.wrapper).starts_with(&mount.host)
                || Path::new(&dirs.wrapper).starts_with(&mount.dest)
                || Path::new(&mount.host).starts_with(&dirs.wrapper)
                || Path::new(&mount.dest).starts_with(&dirs.wrapper))
    }) {
        strip_managed_cache(spec, agent_env);
        return SandboxCacheDecision {
            active: false,
            reason:
                "compiler wrapper source overlaps a writable sandbox mount; using rustc directly"
                    .to_string(),
        };
    }
    let Some(timeout) = timeout else {
        strip_managed_cache(spec, agent_env);
        return SandboxCacheDecision {
            active: false,
            reason: "timeout is not available; using rustc directly".to_string(),
        };
    };
    let Some(fail_soft_wrapper) = write_wrapper(&binary, &dirs.wrapper, &dirs.log, &timeout) else {
        strip_managed_cache(spec, agent_env);
        return SandboxCacheDecision {
            active: false,
            reason: "fail-soft compiler wrapper could not be materialized; using rustc directly"
                .to_string(),
        };
    };

    let mount_count_before_cache_policy = spec.mounts.len();
    let mount = isolate_cache_mount(
        Mount {
            host: cache_dir.clone(),
            dest: cache_dir.clone(),
            ro: false,
            cache: true,
        },
        &sandbox_identity(&spec.name, &spec.worktree),
    );
    if prepare_isolated_mount(&spec.mounts, &mount) {
        spec.mounts.push(mount);
    }
    // The wrapper is this sandbox's RUSTC_WRAPPER: it is per-sandbox and bound
    // read-only so no sandbox can swap the code another one executes.
    let wrapper_mounts = compiler_cache_mounts(&spec.mounts, &dirs);
    spec.mounts.extend(wrapper_mounts);
    for key in CACHE_ENDPOINT_VARS {
        block(spec, key);
    }
    for key in WRAPPER_VARS {
        block(spec, key);
    }
    block(spec, "SCCACHE_IGNORE_SERVER_IO_ERROR");
    spec.env_overrides
        .insert("RUSTC_WRAPPER".to_string(), fail_soft_wrapper.clone());
    spec.env_overrides
        .insert("SCCACHE_DIR".to_string(), cache_dir.clone());
    // The bwrap /tmp is private. Never inherit a host UDS path into it: start a
    // sandbox-local server instead, backed by the narrowly mounted data dir.
    spec.env_overrides.insert(
        "SCCACHE_SERVER_UDS".to_string(),
        "/tmp/thegn-sccache.sock".to_string(),
    );
    // This successful auto path admits only sccache. Do not carry unrelated
    // kache state or credentials into the sandbox.
    strip_kache_state(spec, agent_env);
    let mut probe_spec = spec.clone();
    probe_spec.init_script = None;
    probe_spec.devenv = false;
    // The app-owned wrapper and readiness probe both block sccache's native
    // ignore-I/O switch. Otherwise transport failure can look successful before
    // the wrapper has a chance to record a durable degradation decision.
    let rustc = thegn_core::util::which_path("rustc").unwrap_or_else(|| "rustc".to_string());
    let check = format!(
        "test -x {} && test -x {} && test -w {} && probe_file={}/.thegn-write-probe-$$ && : >\"$probe_file\" && rm -f \"$probe_file\" && {} {} --version >/dev/null 2>&1",
        thegn_core::util::sh_quote(&fail_soft_wrapper),
        thegn_core::util::sh_quote(&binary),
        thegn_core::util::sh_quote(&cache_dir),
        thegn_core::util::sh_quote(&cache_dir),
        thegn_core::util::sh_quote(&binary),
        thegn_core::util::sh_quote(&rustc),
    );
    let argv = match thegn_core::sandbox::enter_argv(&probe_spec, &check) {
        Ok(argv) => argv,
        Err(error) => {
            strip_managed_cache(spec, agent_env);
            spec.mounts.truncate(mount_count_before_cache_policy);
            return SandboxCacheDecision {
                active: false,
                reason: format!(
                    "compiler cache not applied: {} ({error})",
                    error.remediation_hint()
                ),
            };
        }
    };
    if !probe(&argv) {
        strip_managed_cache(spec, agent_env);
        spec.mounts.truncate(mount_count_before_cache_policy);
        return SandboxCacheDecision {
            active: false,
            reason:
                "sccache executable/data/transport probe failed inside bwrap; using rustc directly"
                    .to_string(),
        };
    }
    SandboxCacheDecision {
        active: true,
        reason: "sccache reachable in bwrap with a writable cache and fail-soft transport"
            .to_string(),
    }
}

/// Build-tooling env injected into interactive panes from `[disk]`: a shared
/// `sccache` compile cache and/or a worktree-isolated `CARGO_TARGET_DIR` under
/// the configured shared target root. Empty when both are off (the common case),
/// so panes are untouched unless opted in.
pub(crate) fn build_env_vars(cfg: &Config, repo_root: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if cfg.disk.sccache
        && thegn_core::util::have("sccache")
        && let Some(dir) = resolved_sccache_dir(cfg, repo_root)
    {
        out.push(("RUSTC_WRAPPER".to_string(), "sccache".to_string()));
        // Pin SCCACHE_DIR — even the default ~/.cache/sccache — so the pane env
        // and the sandbox's read-write cache mount can't disagree via an
        // in-container XDG_CACHE_HOME, which would put sccache back under the
        // read-only $HOME ("Read-only file system").
        out.push(("SCCACHE_DIR".to_string(), dir));
    }
    if !cfg.disk.shared_target_dir.is_empty() {
        let target = shared_target_lane(cfg, repo_root);
        if let Err(error) = prepare_shared_target_lane(&target, repo_root) {
            tracing::warn!(
                target: "thegn::build_cache",
                path = %target.display(),
                %error,
                "could not write shared target owner marker; disk reclamation will retain this lane"
            );
        }
        // Cargo follows symlinks and `..` using filesystem path semantics.
        // Export the canonical path so the sandbox can bind this exact lane.
        let target = target.canonicalize().unwrap_or(target);
        out.push((
            "CARGO_TARGET_DIR".to_string(),
            target.to_string_lossy().into_owned(),
        ));
    }
    out
}

/// Drop `.` components and fold `..` into its parent without touching the
/// filesystem, so containment checks compare the directory a path names.
fn lexical_normalize(path: &Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut out = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => out.push(component),
            },
            other => out.push(other),
        }
    }
    out
}

/// The per-checkout lane below the configured target root.
fn shared_target_lane(cfg: &Config, repo_root: &Path) -> std::path::PathBuf {
    let shared_root = resolve_build_path(&cfg.disk.shared_target_dir, repo_root);
    let worktree_key =
        thegn_core::util::hex_lower(Sha256::digest(repo_root.as_os_str().as_encoded_bytes()));
    Path::new(&shared_root).join(format!("worktree-{}", &worktree_key[..16]))
}

/// Create the per-worktree Cargo target lane and atomically claim it before
/// Cargo is given the path. A bad or differently owned marker is preserved so
/// disk reclamation cannot mistake an existing lane for this worktree's.
fn prepare_shared_target_lane(target: &Path, repo_root: &Path) -> std::io::Result<()> {
    let creator_path = repo_root.canonicalize()?.to_string_lossy().into_owned();
    let lane = thegn_core::disk::read_lane_owner(target).map_err(std::io::Error::other)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let created_at = match lane {
        Some(owner) if owner.creator_path == creator_path && owner.worktree_id == creator_path => {
            owner.created_at
        }
        Some(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "target lane already has a different owner",
            ));
        }
        None => now,
    };

    std::fs::create_dir_all(target)?;
    thegn_core::disk::write_lane_owner(
        target,
        &thegn_core::disk::LaneOwner {
            creator_path: creator_path.clone(),
            worktree_id: creator_path,
            created_at,
            last_used_at: now,
        },
    )
}

/// Explain target-directory settings. This is deliberately a pure config
/// report: it performs no filesystem access.
pub(crate) fn shared_target_hazards(cfg: &Config, gate_target_dir: &str) -> Vec<String> {
    let mut hazards = Vec::new();
    if !cfg.disk.shared_target_dir.is_empty() {
        hazards.push(format!(
            "[disk] shared_target_dir is set to {:?}: Cargo outputs are partitioned by worktree under this root; sccache remains available for compatible shared compilation",
            cfg.disk.shared_target_dir
        ));
    }
    if !gate_target_dir.is_empty() {
        hazards.push(format!(
            "[merge_queue] gate_target_dir is set to {:?}: the reused gate builds in <dir>/repo-<id> per repository; isolated gates ignore it and build in a private target",
            gate_target_dir
        ));
    }
    hazards
}

// Convenience for existing path-planning tests; shipping overmount code
// supplies its already-resolved inherited home directly.
#[cfg(test)]
fn sandbox_cache_mounts(cfg: &Config, repo_root: &Path) -> Vec<Mount> {
    let inherited_home = std::env::var("HOME").ok();
    sandbox_cache_mounts_at_home(cfg, repo_root, inherited_home.as_deref())
}

/// Read-write cache directories the in-sandbox pre-commit toolchain needs under
/// a read-only `$HOME`: the hook FRAMEWORK caches (`prek`, and legacy
/// `pre-commit`) — without which `git commit` hooks can't write their hook
/// environments — plus any out-of-worktree
/// `CARGO_TARGET_DIR` that clippy/tests write. The target mount is limited to
/// the prepared worktree lane, never the configured root, so it cannot cover
/// the checkout or another existing mount. An in-tree target lane is already
/// writable through the checkout bind, so it's skipped.
fn sandbox_cache_mounts_at_home(
    cfg: &Config,
    repo_root: &Path,
    inherited_home: Option<&str>,
) -> Vec<Mount> {
    let mut dirs: Vec<String> = Vec::new();
    if let Some(home) = inherited_home {
        dirs.push(format!("{home}/.cache/prek"));
        dirs.push(format!("{home}/.cache/pre-commit"));
    }
    if !cfg.disk.shared_target_dir.is_empty() {
        // `build_env_vars` prepares the lane before this is called in the
        // launch path. Canonicalizing it resolves symlinks before any `..`,
        // matching the path Cargo receives. Keep the lexical fallback for
        // mount-plan callers where the lane does not exist yet.
        let lane = shared_target_lane(cfg, repo_root);
        let t = lane
            .canonicalize()
            .unwrap_or_else(|_| lexical_normalize(&lane));
        let repo = repo_root
            .canonicalize()
            .unwrap_or_else(|_| lexical_normalize(repo_root));
        // A lane inside the checkout is already writable via the checkout
        // bind. A lane that contains the checkout would hide it, so reject it.
        if !t.starts_with(&repo) && !repo.starts_with(&t) {
            dirs.push(t.to_string_lossy().into_owned());
        }
    }
    dirs.into_iter()
        .map(|host| Mount {
            dest: host.clone(),
            host,
            ro: false,
            cache: true,
        })
        .collect()
}

/// Overmount the pre-commit toolchain's caches read-write when a sandbox binds
/// `$HOME` read-only (the hardened/sealed default, or any OCI backend). No-op
/// under an `open`/`all` profile — detected by the presence of a read-only
/// `$HOME` bind in the already-resolved spec, so we never add a redundant mount
/// where `$HOME` is already writable.
pub(crate) fn inject_cache_mounts(spec: &mut SandboxSpec, cfg: &Config, repo_root: &Path) {
    overmount_caches(
        &mut spec.mounts,
        cfg,
        repo_root,
        &sandbox_identity(&spec.name, &spec.worktree),
    );
}

/// Core of [`inject_cache_mounts`], on the raw mount list so it's testable
/// without a full `SandboxSpec`. No-op unless the list already binds `$HOME`
/// read-only.
fn overmount_caches(mounts: &mut Vec<Mount>, cfg: &Config, repo_root: &Path, sandbox: &str) {
    let inherited_home = std::env::var("HOME").unwrap_or_default();
    overmount_caches_at_home(mounts, cfg, repo_root, &inherited_home, sandbox);
}

// The live wrapper supplies its unchanged inherited home. Keeping this owned
// path explicit lets the cold-cache regression use a private temporary tree.
fn overmount_caches_at_home(
    mounts: &mut Vec<Mount>,
    cfg: &Config,
    repo_root: &Path,
    inherited_home: &str,
    sandbox: &str,
) {
    let home_ro =
        !inherited_home.is_empty() && mounts.iter().any(|m| m.host == inherited_home && m.ro);
    if !home_ro {
        return;
    }
    for m in sandbox_cache_mounts_at_home(cfg, repo_root, Some(inherited_home)) {
        // Sandbox-private source: the host's own cache is never writable here.
        let m = isolate_cache_mount(m, sandbox);
        if prepare_isolated_mount(mounts, &m) {
            mounts.push(m);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    fn resolved_bwrap_spec(cfg: &Config) -> Option<SandboxSpec> {
        let mut sandbox = cfg.sandbox.clone();
        sandbox.backend = thegn_core::config::SandboxBackend::Bwrap;
        sandbox.on_missing = thegn_core::config::OnMissing::Fail;
        let root =
            std::fs::canonicalize(Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")).ok()?;
        let loc = thegn_core::remote::GitLoc::for_worktree(&root);
        thegn_core::sandbox::resolve(&sandbox, &loc, "cache-policy-test")
            .ok()
            .flatten()
    }

    // The policy tests below render (but never execute) bwrap argv. Keep their
    // spec independent of the host's installed sandbox runtimes; the ignored
    // real-bwrap smoke still uses resolved_bwrap_spec for runtime coverage.
    fn policy_bwrap_spec() -> SandboxSpec {
        SandboxSpec {
            backend: Backend::Bwrap,
            worktree: std::path::PathBuf::from("/repo"),
            file_access: thegn_core::config::FileAccess::Worktree,
            limits: thegn_core::sandbox::SandboxLimits {
                cpu_total: Some("off".into()),
                ..thegn_core::sandbox::SandboxLimits::default()
            },
            name: "cache-policy-test".into(),
            ..SandboxSpec::default()
        }
    }

    #[test]
    fn build_env_vars_off_by_default() {
        let cfg = Config::default();
        assert!(
            build_env_vars(&cfg, Path::new("/repo")).is_empty(),
            "no build env injected unless opted in"
        );
    }

    #[test]
    fn fallback_line_from_a_sandbox_cannot_carry_terminal_controls() {
        // The fallback log is sandbox-writable. A hostile sandbox plants escape
        // sequences in it; the doctor prints the line on the host terminal.
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("hostile").join(LOG_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        let hostile = format!(
            "first line\n\u{1b}]0;owned\u{7}\u{1b}[2J\rsccache ok\u{202e}\u{9b}31m {}\n",
            "x".repeat(4000)
        );
        assert!(hostile.len() <= 4096, "fixture must fit the read cap");
        std::fs::write(dir.join(FALLBACK_LOG), hostile).unwrap();

        let line = latest_fallback_line(base.path()).expect("a line is still reported");
        assert!(
            line.chars().all(|c| c == ' ' || c.is_ascii_graphic()),
            "{line:?}"
        );
        assert!(line.contains("sccache ok"), "{line:?}");
        assert!(line.chars().count() <= FALLBACK_LINE_MAX_CHARS);

        // The wrapper's own sentence is reported unchanged.
        let genuine = "sccache transport unavailable after exit 2; retried compiler directly";
        assert_eq!(display_safe_fallback_line(genuine), genuine);
        // A line of nothing but controls is still a recorded fallback, shown inert.
        assert_eq!(display_safe_fallback_line("\u{1b}\u{7}"), "??");
        assert_eq!(display_safe_fallback_line(" \t "), "");
    }

    #[test]
    fn fallback_reader_requires_regular_file_and_caps_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let regular = temp.path().join("fallback.log");
        std::fs::write(&regular, b"0123456789").unwrap();
        assert_eq!(
            read_bounded_regular_file(&regular, 4),
            Some(b"0123".to_vec())
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let target = temp.path().join("target");
            std::fs::write(&target, b"secret").unwrap();
            let link = temp.path().join("link");
            symlink(&target, &link).unwrap();
            assert_eq!(read_bounded_regular_file(&link, 64), None);
            assert_eq!(std::fs::read(&target).unwrap(), b"secret");
        }
    }

    #[test]
    fn build_env_vars_injects_shared_target() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let mut cfg = Config::default();
        cfg.disk.shared_target_dir = "shared-target".into();
        let env = build_env_vars(&cfg, &repo);
        let shared_target = repo.join("shared-target").join(format!(
            "worktree-{}",
            &thegn_core::util::hex_lower(Sha256::digest(repo.as_os_str().as_encoded_bytes()))[..16]
        ));
        // The configured shared directory provides one base, with local crate
        // outputs isolated by worktree so Cargo cannot reuse another checkout's rlib.
        assert!(env.contains(&(
            "CARGO_TARGET_DIR".to_string(),
            shared_target.to_string_lossy().into_owned()
        )));
        // sccache off → no RUSTC_WRAPPER regardless of PATH.
        assert!(!env.iter().any(|(k, _)| k == "RUSTC_WRAPPER"));

        // Absolute shared roots are also partitioned by checkout.
        let absolute_root = temp.path().join("abs-target");
        cfg.disk.shared_target_dir = absolute_root.to_string_lossy().into_owned();
        let env = build_env_vars(&cfg, &repo);
        assert!(
            env.contains(&(
                "CARGO_TARGET_DIR".to_string(),
                absolute_root
                    .join(shared_target.file_name().unwrap())
                    .to_string_lossy()
                    .into_owned()
            ))
        );
    }

    #[test]
    fn target_lane_mount_does_not_cover_checkout_or_home_mount() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let repo = home.join("src/repo");
        std::fs::create_dir_all(&repo).unwrap();
        let mut cfg = Config::default();
        cfg.disk.shared_target_dir = "..".into();

        let env = build_env_vars(&cfg, &repo);
        let target = env
            .iter()
            .find(|(key, _)| key == "CARGO_TARGET_DIR")
            .map(|(_, value)| value.clone())
            .unwrap();
        let mut mounts = vec![
            Mount {
                host: home.to_string_lossy().into_owned(),
                dest: home.to_string_lossy().into_owned(),
                ro: true,
                cache: false,
            },
            Mount {
                host: repo.to_string_lossy().into_owned(),
                dest: repo.to_string_lossy().into_owned(),
                ro: false,
                cache: false,
            },
        ];
        overmount_caches_at_home(
            &mut mounts,
            &cfg,
            &repo,
            home.to_str().unwrap(),
            "mount-plan-test",
        );

        let target_mount = mounts.iter().find(|mount| mount.dest == target).unwrap();
        assert!(!target_mount.ro);
        assert!(!Path::new(&target_mount.dest).starts_with(&repo));
        assert!(!repo.starts_with(&target_mount.dest));
        assert!(
            mounts
                .iter()
                .any(|mount| mount.host == repo.to_string_lossy().as_ref())
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_and_parent_target_uses_same_path_for_env_and_mount() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let repo = home.join("src/repo");
        let symlink_target = home.join("cache/a/b");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&symlink_target).unwrap();
        symlink(&symlink_target, repo.join("link")).unwrap();
        let mut cfg = Config::default();
        cfg.disk.shared_target_dir = "link/../../shared-target".into();

        let env = build_env_vars(&cfg, &repo);
        let target = env
            .iter()
            .find(|(key, _)| key == "CARGO_TARGET_DIR")
            .map(|(_, value)| value.clone())
            .unwrap();
        assert!(target.starts_with(home.join("cache/shared-target").to_str().unwrap()));

        let mut mounts = vec![
            Mount {
                host: home.to_string_lossy().into_owned(),
                dest: home.to_string_lossy().into_owned(),
                ro: true,
                cache: false,
            },
            Mount {
                host: repo.to_string_lossy().into_owned(),
                dest: repo.to_string_lossy().into_owned(),
                ro: false,
                cache: false,
            },
        ];
        overmount_caches_at_home(
            &mut mounts,
            &cfg,
            &repo,
            home.to_str().unwrap(),
            "mount-plan-test",
        );

        let target_mount = mounts.iter().find(|mount| mount.dest == target).unwrap();
        assert!(!target_mount.ro);
    }

    #[test]
    fn shared_target_isolated_between_worktrees_but_shared_for_same_checkout() {
        let temp = tempfile::tempdir().unwrap();
        let repo_a = temp.path().join("repo/worktree-a");
        let repo_b = temp.path().join("repo/worktree-b");
        std::fs::create_dir_all(&repo_a).unwrap();
        std::fs::create_dir_all(&repo_b).unwrap();
        let mut cfg = Config::default();
        cfg.disk.shared_target_dir = temp
            .path()
            .join("cache/thegn")
            .to_string_lossy()
            .into_owned();

        let target_a = build_env_vars(&cfg, &repo_a);
        let target_a_again = build_env_vars(&cfg, &repo_a);
        let target_b = build_env_vars(&cfg, &repo_b);

        assert_eq!(target_a, target_a_again);
        assert_ne!(target_a, target_b);
        assert!(target_a[0].1.starts_with(&format!(
            "{}/worktree-",
            temp.path().join("cache/thegn").display()
        )));
    }

    #[test]
    fn shared_target_hazards_empty_by_default() {
        assert!(shared_target_hazards(&Config::default(), "").is_empty());
    }

    #[test]
    fn shared_target_hazards_name_each_setting() {
        let cfg = Config {
            disk: thegn_core::config::DiskConfig {
                shared_target_dir: "/tmp/shared".into(),
                ..Default::default()
            },
            ..Config::default()
        };
        let hazards = shared_target_hazards(&cfg, "/tmp/gate");
        assert_eq!(hazards.len(), 2);
        assert!(hazards[0].contains("partitioned by worktree"));
        assert!(hazards[1].contains("[merge_queue] gate_target_dir"));
    }

    #[test]
    fn resolved_sccache_dir_defaults_to_home_cache_and_honors_custom() {
        let mut cfg = Config::default();
        assert_eq!(resolved_sccache_dir(&cfg, Path::new("/repo")), None);
        cfg.disk.sccache = true;
        if let Some(home) = std::env::var("HOME").ok().filter(|home| !home.is_empty()) {
            assert_eq!(
                resolved_sccache_dir(&cfg, Path::new("/repo")),
                Some(format!("{home}/.cache/sccache"))
            );
        }
        cfg.disk.sccache_dir = "/custom/sccache".into();
        assert_eq!(
            resolved_sccache_dir(&cfg, Path::new("/repo")),
            Some("/custom/sccache".to_string())
        );
    }

    #[test]
    fn empty_home_is_unresolved_through_pane_and_sandbox_entry_points() {
        let _env = crate::testenv::EnvVarGuard::set(&[("HOME", "")]);
        let mut cfg = Config::default();
        cfg.disk.sccache = true;
        assert_eq!(resolved_sccache_dir(&cfg, Path::new("/repo")), None);
        assert!(
            !build_env_vars(&cfg, Path::new("/repo"))
                .iter()
                .any(|(key, _)| key == "SCCACHE_DIR" || key == "RUSTC_WRAPPER")
        );
        assert_eq!(sandbox_sccache_dir(&cfg, Path::new("/repo")), None);
    }

    #[test]
    fn sandbox_cache_mounts_always_covers_the_hook_frameworks() {
        let cfg = Config::default(); // sccache off, no shared target
        let mounts = sandbox_cache_mounts(&cfg, Path::new("/repo"));
        if let Some(home) = std::env::var("HOME").ok().filter(|home| !home.is_empty()) {
            // The prek / pre-commit hook-framework caches are mounted regardless
            // of sccache, and always read-write & path-preserving.
            for name in ["prek", "pre-commit"] {
                let want = format!("{home}/.cache/{name}");
                let m = mounts.iter().find(|m| m.host == want);
                let m = m.unwrap_or_else(|| panic!("{name} cache mount missing"));
                assert!(!m.ro && m.dest == want);
            }
        }
        // sccache off → no sccache mount.
        assert!(!mounts.iter().any(|m| m.host.ends_with("/sccache")));
    }

    #[test]
    fn sandbox_cache_mounts_leave_sccache_to_sandbox_authority() {
        let mut cfg = Config::default();
        cfg.disk.sccache = true;
        cfg.disk.sccache_dir = "/cache/sccache".into();
        cfg.disk.shared_target_dir = "/cache/target".into();
        let mounts = sandbox_cache_mounts(&cfg, Path::new("/repo"));
        assert!(!mounts.iter().any(|m| m.host == "/cache/sccache"));
        let lane = shared_target_lane(&cfg, Path::new("/repo"));
        assert!(
            mounts
                .iter()
                .any(|m| m.host == lane.to_string_lossy().as_ref() && !m.ro)
        );

        // An IN-tree target dir is already writable via the worktree bind → skip.
        cfg.disk.shared_target_dir = "target".into();
        let mounts = sandbox_cache_mounts(&cfg, Path::new("/repo"));
        assert!(!mounts.iter().any(|m| m.host == "/repo/target"));
    }

    #[test]
    fn sibling_shared_target_is_out_of_tree_and_mounted_normalized() {
        // `../shared-target` places the worktree lane beside the checkout under
        // the read-only $HOME: it must get a writable cache mount of the lane.
        let mut cfg = Config::default();
        cfg.disk.shared_target_dir = "../shared-target".into();
        let mounts = sandbox_cache_mounts_at_home(&cfg, Path::new("/home/u/src/repo"), None);
        let lane = shared_target_lane(&cfg, Path::new("/home/u/src/repo"));
        assert!(
            mounts
                .iter()
                .any(|m| Path::new(&m.host) == lexical_normalize(&lane)
                    && m.dest == m.host
                    && !m.ro),
            "{mounts:?}"
        );

        // A `./`-prefixed or `..`-round-tripping in-tree path stays skipped.
        cfg.disk.shared_target_dir = "./sub/../target".into();
        let mounts = sandbox_cache_mounts_at_home(&cfg, Path::new("/home/u/src/repo"), None);
        assert!(mounts.is_empty(), "{mounts:?}");
    }

    #[test]
    fn overmount_caches_noop_without_a_readonly_home() {
        // No read-only $HOME bind (open/all profile) → nothing overmounted.
        let mut mounts: Vec<Mount> = Vec::new();
        overmount_caches(&mut mounts, &Config::default(), Path::new("/repo"), "t");
        assert!(mounts.is_empty());
    }

    #[test]
    fn overmount_caches_overmounts_under_readonly_home() {
        let fixture = tempfile::tempdir().unwrap();
        let private_home = fixture.path().join("home");
        std::fs::create_dir(&private_home).unwrap();
        let home = private_home.to_str().unwrap();
        let config = Config::default();
        let cache_paths = ["prek", "pre-commit"].map(|name| private_home.join(".cache").join(name));
        let isolated: Vec<_> = cache_paths
            .iter()
            .map(|p| {
                isolate_cache_mount(
                    Mount {
                        host: p.to_string_lossy().into_owned(),
                        dest: p.to_string_lossy().into_owned(),
                        ro: false,
                        cache: true,
                    },
                    "iso-test",
                )
            })
            .collect();
        let home_mount = |ro| Mount {
            host: home.into(),
            dest: home.into(),
            ro,
            cache: false,
        };

        // No read-only parent means no directory creation or extra mounts,
        // including an explicitly writable home bind.
        for mut mounts in [Vec::new(), vec![home_mount(false)]] {
            let count = mounts.len();
            overmount_caches_at_home(&mut mounts, &config, fixture.path(), home, "iso-test");
            assert_eq!(mounts.len(), count);
            assert!(cache_paths.iter().all(|path| !path.exists()));
        }

        let mut mounts = vec![home_mount(true)];
        overmount_caches_at_home(&mut mounts, &config, fixture.path(), home, "iso-test");
        assert_eq!(mounts.len(), 3);
        assert!(mounts[0].ro, "the parent remains read-only");
        for (path, iso) in cache_paths.iter().zip(&isolated) {
            assert!(
                Path::new(&iso.host).is_dir(),
                "cold private cache must be created"
            );
            assert!(
                path.is_dir() && std::fs::read_dir(path).unwrap().next().is_none(),
                "the destination mountpoint must exist (empty) so bwrap need not mkdir under a read-only home"
            );
            assert!(
                mounts.iter().any(|mount| {
                    mount.host == iso.host
                        && Path::new(&mount.dest) == path.as_path()
                        && !mount.ro
                        && mount.cache
                }),
                "private cache needs a path-preserving writable overmount from a sandbox-private source"
            );
            assert!(mounts.iter().all(|m| Path::new(&m.host) != path.as_path()));
        }
    }

    #[test]
    fn isolated_overmount_creates_its_destination_mountpoint() {
        // Root cause of the stage-worker commit failure: with the private source
        // elsewhere, nothing created the in-sandbox destination, so bwrap had to
        // mkdir it under the read-only $HOME bind and exited 1.
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let dest = home.join(".cache/prek");
        let m = isolate_cache_mount(
            Mount {
                host: dest.to_string_lossy().into_owned(),
                dest: dest.to_string_lossy().into_owned(),
                ro: false,
                cache: true,
            },
            "mp-test",
        );
        let parent = Mount {
            host: home.to_string_lossy().into_owned(),
            dest: home.to_string_lossy().into_owned(),
            ro: true,
            cache: false,
        };
        std::fs::create_dir_all(&home).unwrap();
        assert!(!dest.exists());
        assert!(prepare_isolated_mount(&[parent], &m));
        assert!(
            dest.is_dir(),
            "destination mountpoint must exist before bwrap"
        );
        assert!(Path::new(&m.host).is_dir());
        assert_ne!(m.host, m.dest);
    }

    #[test]
    fn isolated_cache_sources_differ_per_sandbox_and_never_equal_dest() {
        let m = || Mount {
            host: "/home/u/.cache/prek".into(),
            dest: "/home/u/.cache/prek".into(),
            ro: false,
            cache: true,
        };
        let a = isolate_cache_mount(m(), "a");
        let b = isolate_cache_mount(m(), "b");
        assert_ne!(a.host, b.host);
        assert_ne!(a.host, a.dest);
        assert_eq!(a.dest, "/home/u/.cache/prek");
        let weird = isolate_cache_mount(m(), "../..");
        assert!(!weird.host.contains("/../"));
    }

    #[test]
    fn isolated_cache_keys_keep_sanitized_lookalikes_apart() {
        // `/` and `_` both sanitize to `_`, as does a space: without the raw
        // hash these pairs shared one private host directory.
        let mount = |dest: &str| Mount {
            host: dest.into(),
            dest: dest.into(),
            ro: false,
            cache: true,
        };
        assert_ne!(
            isolate_cache_mount(mount("/a/b_c"), "s").host,
            isolate_cache_mount(mount("/a_b/c"), "s").host
        );
        assert_ne!(isolated_cache_root("x y"), isolated_cache_root("x_y"));
        assert_ne!(
            isolate_cache_mount(mount("/a/b"), "x y").host,
            isolate_cache_mount(mount("/a/b"), "x_y").host
        );
        // Still stable and still a single safe path segment.
        assert_eq!(isolated_cache_root("x y"), isolated_cache_root("x y"));
        let root = isolated_cache_root("../..");
        assert_eq!(root.parent(), Some(sandbox_caches_base().as_path()));
        let long_a = format!("{}a", "x".repeat(249));
        let long_b = format!("{}b", "x".repeat(249));
        let bounded_a = format!("{}-{}", sanitize_segment(&long_a), short_hash(&long_a));
        let bounded_b = format!("{}-{}", sanitize_segment(&long_b), short_hash(&long_b));
        assert!(bounded_a.len() <= 255 && bounded_b.len() <= 255);
        assert_ne!(bounded_a, bounded_b, "digest covers the full raw value");
        let long_dest = format!("/{}", "d".repeat(250));
        let isolated = isolate_cache_mount(
            Mount {
                host: long_dest.clone(),
                dest: long_dest,
                ro: false,
                cache: true,
            },
            &"sandbox".repeat(40),
        );
        assert!(Path::new(&isolated.host).file_name().unwrap().len() <= 255);
        assert!(
            isolated_cache_root(&"sandbox".repeat(40))
                .file_name()
                .unwrap()
                .len()
                <= 255
        );
    }

    #[test]
    fn empty_home_does_not_resolve_a_root_level_sccache_dir() {
        let mut cfg = Config::default();
        cfg.disk.sccache = true;
        let repo = Path::new("/repo");
        // An empty $HOME is "could not be resolved", never `/.cache/sccache`.
        assert_eq!(sccache_dir_at_home(&cfg, repo, Some("")), None);
        assert_eq!(sccache_dir_at_home(&cfg, repo, None), None);
        assert_eq!(
            sccache_dir_at_home(&cfg, repo, Some("/home/u")),
            Some("/home/u/.cache/sccache".to_string())
        );
        // An explicit directory does not depend on $HOME at all.
        cfg.disk.sccache_dir = "/custom/sccache".into();
        assert_eq!(
            sccache_dir_at_home(&cfg, repo, Some("")),
            Some("/custom/sccache".to_string())
        );
    }

    #[test]
    fn fail_soft_wrapper_is_private_to_its_sandbox_and_bound_read_only() {
        // Regression: every sandbox shared one read-write wrapper directory,
        // so sandbox A could replace the RUSTC_WRAPPER sandbox B executes.
        let a = compiler_cache_dirs("sandbox-a");
        let b = compiler_cache_dirs("sandbox-b");
        assert_ne!(a.wrapper, b.wrapper);
        assert_ne!(a.log, b.log);
        assert!(a.wrapper.starts_with(isolated_cache_root("sandbox-a")));
        assert!(!a.log.starts_with(&a.wrapper) && !a.wrapper.starts_with(&a.log));

        let tmp = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let fake_sccache = tmp.path().join("sccache");
        let wrapper_dir = tmp.path().join("root").join(WRAPPER_DIR);
        let log_dir = tmp.path().join("root").join(LOG_DIR);
        let dirs = CompilerCacheDirs {
            wrapper: wrapper_dir.clone(),
            log: log_dir.clone(),
        };
        #[cfg(unix)]
        {
            let wrapper = write_fail_soft_wrapper_in(
                &fake_sccache.to_string_lossy(),
                &wrapper_dir,
                &log_dir,
                "/fixture/timeout",
            )
            .expect("the injected timeout path permits script materialization");
            assert!(Path::new(&wrapper).starts_with(&wrapper_dir));
            let script = std::fs::read_to_string(&wrapper).unwrap();
            assert!(
                script.contains(&*log_dir.join(FALLBACK_LOG).to_string_lossy()),
                "the wrapper logs into the writable log directory: {script}"
            );
            assert!(!script.contains(&*wrapper_dir.join(FALLBACK_LOG).to_string_lossy()));
        }

        // Under a read-only parent (the hardened $HOME bind) and with no parent
        // at all, the wrapper is read-only and only the log is writable.
        let parent = Mount {
            host: tmp.path().to_string_lossy().into_owned(),
            dest: tmp.path().to_string_lossy().into_owned(),
            ro: true,
            cache: false,
        };
        for existing in [vec![], vec![parent]] {
            let mounts = compiler_cache_mounts(&existing, &dirs);
            let wrapper_mount = mounts
                .iter()
                .find(|m| Path::new(&m.dest) == wrapper_dir)
                .expect("wrapper directory must be bound");
            assert!(wrapper_mount.ro, "the wrapper must be bound read-only");
            assert_eq!(wrapper_mount.host, wrapper_mount.dest);
            assert!(
                mounts
                    .iter()
                    .filter(|m| !m.ro)
                    .all(|m| !Path::new(&dirs.wrapper).starts_with(&m.host)),
                "no writable mount may contain the wrapper: {mounts:?}"
            );
            assert!(
                mounts
                    .iter()
                    .any(|m| !m.ro && Path::new(&m.dest) == log_dir && m.host == m.dest),
                "the fallback log stays writable: {mounts:?}"
            );
        }
    }

    #[test]
    fn wrapper_mount_is_rendered_read_only_with_conflicting_writable_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = CompilerCacheDirs {
            wrapper: tmp.path().join("private/wrapper"),
            log: tmp.path().join("private/log"),
        };
        let writable_parent = Mount {
            host: tmp.path().join("private").to_string_lossy().into_owned(),
            dest: tmp.path().join("private").to_string_lossy().into_owned(),
            ro: false,
            cache: false,
        };
        let conflicting = Mount {
            host: dirs.wrapper.to_string_lossy().into_owned(),
            dest: tmp
                .path()
                .join("other-destination")
                .to_string_lossy()
                .into_owned(),
            ro: false,
            cache: false,
        };
        std::fs::create_dir_all(&dirs.wrapper).unwrap();
        std::fs::create_dir_all(&conflicting.dest).unwrap();
        let mut spec = policy_bwrap_spec();
        spec.mounts
            .extend([writable_parent.clone(), conflicting.clone()]);
        spec.mounts
            .extend(compiler_cache_mounts(&spec.mounts, &dirs));
        let argv =
            thegn_core::sandbox::enter_argv(&spec, "true").expect("fixture bwrap plan renders");
        assert!(
            argv.windows(3).any(|args| {
                args[0] == "--ro-bind"
                    && args[1] == dirs.wrapper.to_string_lossy()
                    && args[2] == dirs.wrapper.to_string_lossy()
            }),
            "effective argv must bind the wrapper read-only: {argv:?}"
        );
        assert!(argv.windows(3).any(|args| {
            args[0] == "--bind"
                && args[1] == writable_parent.host
                && args[2] == writable_parent.dest
        }));
        assert!(argv.windows(3).any(|args| {
            args[0] == "--bind" && args[1] == conflicting.host && args[2] == conflicting.dest
        }));

        let cfg = Config {
            sandbox: thegn_core::config::SandboxConfig {
                compiler_cache: SandboxCompilerCache::Auto,
                ..Default::default()
            },
            disk: thegn_core::config::DiskConfig {
                sccache_dir: "/tmp/cache-policy-test".into(),
                ..Default::default()
            },
            ..Config::default()
        };
        let mut unsafe_spec = policy_bwrap_spec();
        let unsafe_dirs = compiler_cache_dirs_for_spec(&unsafe_spec);
        unsafe_spec.mounts.push(Mount {
            host: unsafe_dirs
                .wrapper
                .parent()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            dest: unsafe_dirs
                .wrapper
                .parent()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            ro: false,
            cache: false,
        });
        unsafe_spec.mounts.push(Mount {
            host: unsafe_dirs.wrapper.to_string_lossy().into_owned(),
            dest: unsafe_dirs.wrapper.to_string_lossy().into_owned(),
            ro: false,
            cache: false,
        });
        let decision = apply_sandbox_compiler_cache_with_tools(
            &mut unsafe_spec,
            &cfg,
            Path::new("/repo"),
            &[],
            Some("/fixture/sccache".into()),
            Some("/fixture/timeout".into()),
            |_, _, _, _| Some("/fixture/wrapper".into()),
            |_| panic!("unprotected wrapper source must decline before probe"),
        );
        assert!(!decision.active);
        assert!(decision.reason.contains("writable sandbox mount"));

        for access in [
            thegn_core::config::FileAccess::All,
            thegn_core::config::FileAccess::Host,
        ] {
            let mut unrestricted = policy_bwrap_spec();
            unrestricted.file_access = access;
            let decision = apply_sandbox_compiler_cache_with_tools(
                &mut unrestricted,
                &cfg,
                Path::new("/repo"),
                &[],
                Some("/fixture/sccache".into()),
                Some("/fixture/timeout".into()),
                |_, _, _, _| Some("/fixture/wrapper".into()),
                |_| panic!("unrestricted file access must decline before probe"),
            );
            assert!(!decision.active);
            assert!(decision.reason.contains("unrestricted file access"));
        }
    }

    #[test]
    fn sandbox_cache_auto_gives_each_sandbox_its_own_read_only_wrapper() {
        let mut cfg = Config::default();
        cfg.sandbox.compiler_cache = SandboxCompilerCache::Auto;
        cfg.disk.sccache_dir = "/tmp/thegn-sccache-policy-test-wrapper".into();
        let tools = tempfile::tempdir().unwrap();
        let binary = tools.path().join("sccache");
        let timeout = tools.path().join("timeout");
        std::fs::write(&binary, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::write(&timeout, "#!/bin/sh\nexit 0\n").unwrap();
        let launch = |worktree: &str| {
            let mut spec = policy_bwrap_spec();
            spec.name = thegn_core::sandbox::container_name_for_config_profile(worktree, "default");
            spec.worktree = Path::new(worktree).to_path_buf();
            let decision = apply_sandbox_compiler_cache_with_tools(
                &mut spec,
                &cfg,
                Path::new("/repo"),
                &[],
                Some(binary.to_string_lossy().into_owned()),
                Some(timeout.to_string_lossy().into_owned()),
                |_, wrapper, _, _| Some(wrapper.to_string_lossy().into_owned()),
                |_| true,
            );
            assert!(decision.active, "{}", decision.reason);
            spec
        };
        let a = launch("/tmp/work_x");
        let b = launch("/tmp/work-x");
        // THE-513 carries exact path identity into launch names, so paths that
        // share a slug no longer share a name; wrappers stay distinct either way.
        assert_ne!(
            a.name, b.name,
            "exact path identity keeps launch names apart"
        );
        let wrapper_a = &a.env_overrides["RUSTC_WRAPPER"];
        assert_ne!(wrapper_a, &b.env_overrides["RUSTC_WRAPPER"]);
        for spec in [&a, &b] {
            let wrapper = Path::new(&spec.env_overrides["RUSTC_WRAPPER"]);
            assert!(
                spec.mounts
                    .iter()
                    .filter(|m| !m.ro)
                    .all(|m| !wrapper.starts_with(&m.host)),
                "no writable mount may contain the wrapper: {:?}",
                spec.mounts
            );
        }
    }

    #[test]
    fn doctor_reports_the_newest_per_sandbox_fallback() {
        let base = tempfile::tempdir().unwrap();
        assert_eq!(latest_fallback_line(base.path()), None);
        let write = |sandbox: &str, line: &str| {
            let dir = base.path().join(sandbox).join(LOG_DIR);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(FALLBACK_LOG), format!("{line}\n")).unwrap();
        };
        write("older", "older fallback");
        let old = std::time::SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(base.path().join("older").join(LOG_DIR).join(FALLBACK_LOG))
            .unwrap()
            .set_modified(old)
            .unwrap();
        write("newer", "newer fallback");
        let invalid = base.path().join("invalid").join(LOG_DIR);
        std::fs::create_dir_all(&invalid).unwrap();
        let invalid_log = invalid.join(FALLBACK_LOG);
        std::fs::write(&invalid_log, [0xff, 0xfe]).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&invalid_log)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + Duration::from_secs(3600))
            .unwrap();
        for index in 0..4097 {
            std::fs::create_dir_all(base.path().join(format!("no-log-{index}"))).unwrap();
        }
        assert_eq!(
            latest_fallback_line(base.path()).as_deref(),
            Some("newer fallback")
        );
    }

    #[test]
    fn doctor_fallback_line_drops_terminal_control_sequences() {
        // The log is the one file a sandbox may write here, and the doctor
        // prints its last line on the host terminal.
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("hostile").join(LOG_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(FALLBACK_LOG),
            "first\n\x1b]0;owned\x07\x1b[2Jspoofed\rline\u{9b}31m\n",
        )
        .unwrap();
        let line = latest_fallback_line(base.path()).unwrap();
        assert!(!line.chars().any(char::is_control), "{line:?}");
        assert_eq!(line, "]0;owned[2Jspoofed line31m");

        std::fs::write(dir.join(FALLBACK_LOG), "x".repeat(4000)).unwrap();
        let line = latest_fallback_line(base.path()).unwrap();
        assert_eq!(
            line.chars().count(),
            FALLBACK_LINE_CHARS.min(FALLBACK_LINE_MAX_CHARS)
        );

        // A line with nothing printable is no fallback at all.
        std::fs::write(dir.join(FALLBACK_LOG), "\x1b\x07\n").unwrap();
        assert_eq!(latest_fallback_line(base.path()), None);
    }

    #[cfg(unix)]
    #[test]
    fn launch_decision_record_survives_a_non_utf8_repository_path() {
        use std::os::unix::ffi::OsStrExt;
        let repo = Path::new(std::ffi::OsStr::from_bytes(b"/srv/repo-\xff"));
        let decision = SandboxCacheDecision {
            active: false,
            reason: "disabled by [sandbox].compiler_cache=off".to_string(),
        };
        // Used to panic inside `json!`: serde refuses a non-UTF-8 `Path`.
        let value =
            sandbox_cache_decision_json(&Config::default(), repo, Backend::Bwrap, &decision);
        assert_eq!(value["repo"], "/srv/repo-\u{fffd}");
        assert_eq!(value["active"], false);
        assert_eq!(value["backend"], Backend::Bwrap.label());
    }

    #[test]
    fn sandbox_cache_off_strips_sccache_but_preserves_custom_wrappers() {
        let cfg = Config::default();
        let mut spec = policy_bwrap_spec();
        spec.env_overrides
            .insert("RUSTC_WRAPPER".into(), "sccache".into());
        spec.env_overrides
            .insert("SCCACHE_SERVER_UDS".into(), "/tmp/host.sock".into());
        let decision =
            apply_sandbox_compiler_cache_with(&mut spec, &cfg, Path::new("/repo"), &[], |_| {
                panic!("off must not probe")
            });
        assert!(!decision.active);
        assert!(!spec.env_overrides.contains_key("RUSTC_WRAPPER"));
        assert!(spec.env_block.iter().any(|k| k == "RUSTC_WRAPPER"));
        assert!(spec.env_block.iter().any(|k| k == "SCCACHE_SERVER_UDS"));

        spec.env_block.retain(|k| k != "RUSTC_WRAPPER");
        spec.env_overrides
            .insert("RUSTC_WRAPPER".into(), "/opt/custom/wrapper".into());
        let _ = apply_sandbox_compiler_cache_with(&mut spec, &cfg, Path::new("/repo"), &[], |_| {
            panic!("off must not probe")
        });
        assert_eq!(
            spec.env_overrides.get("RUSTC_WRAPPER").map(String::as_str),
            Some("/opt/custom/wrapper")
        );
        assert!(!spec.env_block.iter().any(|k| k == "RUSTC_WRAPPER"));
    }

    #[test]
    fn sandbox_cache_off_strips_kache_state_and_remote_credentials() {
        let cfg = Config::default();
        let mut spec = policy_bwrap_spec();
        for (key, value) in [
            ("RUSTC_WRAPPER", "kache"),
            ("KACHE_SOCKET_PATH", "/run/user/1000/kache.sock"),
            ("KACHE_RUNTIME_DIR", "/run/user/1000/kache"),
            ("KACHE_CACHE_DIR", "/home/u/.cache/kache"),
            ("KACHE_CONFIG", "/etc/kache/config.toml"),
            ("KACHE_HOST_CONFIG", "/etc/kache/host.toml"),
            ("KACHE_S3_BUCKET", "private-cache"),
            ("AWS_ACCESS_KEY_ID", "secret"),
        ] {
            spec.env_overrides.insert(key.into(), value.into());
        }
        spec.env
            .push(("AWS_SECRET_ACCESS_KEY".into(), "secret-in-spec-env".into()));
        spec.env.push(("PATH".into(), "/usr/bin".into()));
        let agent_env = vec![(
            "KACHE_S3_SECRET_ACCESS_KEY".into(),
            "secret-in-agent-env".into(),
        )];

        let decision = apply_sandbox_compiler_cache_with(
            &mut spec,
            &cfg,
            Path::new("/repo"),
            &agent_env,
            |_| panic!("off must not probe"),
        );

        assert!(!decision.active);
        for key in [
            "RUSTC_WRAPPER",
            "KACHE_SOCKET_PATH",
            "KACHE_RUNTIME_DIR",
            "KACHE_CACHE_DIR",
            "KACHE_CONFIG",
            "KACHE_HOST_CONFIG",
            "KACHE_S3_BUCKET",
            "AWS_ACCESS_KEY_ID",
            "KACHE_S3_SECRET_ACCESS_KEY",
        ] {
            assert!(!spec.env_overrides.contains_key(key));
            assert!(spec.env_block.iter().any(|blocked| blocked == key));
        }
        assert!(
            !spec
                .env
                .iter()
                .any(|(key, _)| key == "AWS_SECRET_ACCESS_KEY")
        );
        assert!(spec.env.iter().any(|(key, _)| key == "PATH"));
    }

    #[test]
    fn sandbox_cache_auto_custom_wrapper_still_strips_kache_credentials() {
        let mut cfg = Config::default();
        cfg.sandbox.compiler_cache = SandboxCompilerCache::Auto;
        let mut spec = policy_bwrap_spec();
        spec.env_overrides
            .insert("RUSTC_WRAPPER".into(), "/opt/custom/wrapper".into());
        spec.env_overrides
            .insert("KACHE_HOST_CONFIG".into(), "/etc/kache/config.toml".into());
        spec.env
            .push(("AWS_ACCESS_KEY_ID".into(), "test-secret".into()));

        let decision =
            apply_sandbox_compiler_cache_with(&mut spec, &cfg, Path::new("/repo"), &[], |_| {
                panic!("custom wrapper must return before the cache probe")
            });

        assert!(!decision.active);
        assert_eq!(
            spec.env_overrides.get("RUSTC_WRAPPER").map(String::as_str),
            Some("/opt/custom/wrapper")
        );
        assert!(!spec.env_overrides.contains_key("KACHE_HOST_CONFIG"));
        assert!(spec.env_block.iter().any(|key| key == "KACHE_HOST_CONFIG"));
        assert!(!spec.env.iter().any(|(key, _)| key == "AWS_ACCESS_KEY_ID"));
        assert!(spec.env_block.iter().any(|key| key == "AWS_ACCESS_KEY_ID"));
    }

    #[test]
    fn sandbox_cache_auto_does_not_replace_kache_with_sccache() {
        let mut cfg = Config::default();
        cfg.sandbox.compiler_cache = SandboxCompilerCache::Auto;
        let mut spec = policy_bwrap_spec();
        spec.env_overrides
            .insert("RUSTC_WRAPPER".into(), "kache".into());

        let decision =
            apply_sandbox_compiler_cache_with(&mut spec, &cfg, Path::new("/repo"), &[], |_| {
                panic!("unsupported kache must not enter the sccache probe")
            });

        assert!(!decision.active);
        assert!(decision.reason.contains("kache is not yet supported"));
        assert!(!spec.env_overrides.contains_key("RUSTC_WRAPPER"));
        assert!(spec.env_block.iter().any(|key| key == "RUSTC_WRAPPER"));
    }

    #[test]
    fn sandbox_cache_auto_installs_private_fail_soft_transport_after_probe() {
        if thegn_core::util::which_path("sccache").is_none() {
            return;
        }
        let mut cfg = Config::default();
        cfg.sandbox.compiler_cache = SandboxCompilerCache::Auto;
        cfg.disk.sccache_dir = "/tmp/thegn-sccache-policy-test".into();
        let mut spec = policy_bwrap_spec();
        spec.env_overrides
            .insert("RUSTC_WRAPPER".into(), "sccache".into());
        spec.env_overrides
            .insert("SCCACHE_SERVER_UDS".into(), "/tmp/inherited.sock".into());
        let decision =
            apply_sandbox_compiler_cache_with(&mut spec, &cfg, Path::new("/repo"), &[], |argv| {
                let rendered = argv.join(" ");
                assert!(
                    argv.iter().any(|v| v.ends_with("bwrap")),
                    "probe must enter bwrap: {argv:?}"
                );
                assert!(
                    rendered.contains("unset SCCACHE_IGNORE_SERVER_IO_ERROR"),
                    "probe must disable fail-soft mode: {argv:?}"
                );
                assert!(
                    rendered.contains("rustc"),
                    "probe must invoke rustc: {argv:?}"
                );
                assert!(
                    rendered.contains("--version"),
                    "probe must compile through sccache: {argv:?}"
                );
                true
            });
        assert!(decision.active);
        assert_eq!(
            spec.env_overrides
                .get("SCCACHE_SERVER_UDS")
                .map(String::as_str),
            Some("/tmp/thegn-sccache.sock")
        );
        assert!(
            !spec
                .env_overrides
                .contains_key("SCCACHE_IGNORE_SERVER_IO_ERROR")
        );
        assert!(
            spec.env_block
                .iter()
                .any(|key| key == "SCCACHE_IGNORE_SERVER_IO_ERROR")
        );
        assert!(spec.mounts.iter().any(|m| {
            m.dest == "/tmp/thegn-sccache-policy-test" && m.host != m.dest && !m.ro && m.cache
        }));
    }

    #[test]
    fn sandbox_cache_auto_probe_failure_is_plain_rustc() {
        if thegn_core::util::which_path("sccache").is_none() {
            return;
        }
        let mut cfg = Config::default();
        cfg.sandbox.compiler_cache = SandboxCompilerCache::Auto;
        cfg.disk.sccache_dir = "/tmp/thegn-sccache-policy-test-fail".into();
        let mut spec = policy_bwrap_spec();
        spec.env_overrides
            .insert("RUSTC_WRAPPER".into(), "sccache".into());
        let decision =
            apply_sandbox_compiler_cache_with(&mut spec, &cfg, Path::new("/repo"), &[], |_| false);
        assert!(!decision.active);
        assert!(!spec.env_overrides.contains_key("RUSTC_WRAPPER"));
        assert!(
            !spec
                .env_overrides
                .contains_key("SCCACHE_IGNORE_SERVER_IO_ERROR")
        );
        assert!(spec.env_block.iter().any(|k| k == "RUSTC_WRAPPER"));
    }

    #[test]
    fn sandbox_cache_volume_refusal_reason_names_the_fix() {
        if thegn_core::util::which_path("sccache").is_none() {
            return;
        }
        let mut cfg = Config::default();
        cfg.sandbox.compiler_cache = SandboxCompilerCache::Auto;
        cfg.disk.sccache_dir = format!("/tmp/thegn-sccache-volume-refusal-{}", std::process::id());
        let mut spec = SandboxSpec {
            volumes: vec![("/tmp/state".into(), "/mnt/state".into())],
            ..policy_bwrap_spec()
        };
        spec.env_overrides
            .insert("RUSTC_WRAPPER".into(), "sccache".into());

        let decision =
            apply_sandbox_compiler_cache_with(&mut spec, &cfg, Path::new("/repo"), &[], |_| {
                panic!("a refused probe spec must not be probed")
            });

        assert!(!decision.active);
        assert!(decision.reason.contains("[volume-name]"));
        assert!(decision.reason.contains("sandbox volume refused (pair 0;"));
    }

    #[test]
    fn doctor_separates_authority_inputs_and_contained_state() {
        let mut cfg = Config::default();
        cfg.sandbox.compiler_cache = SandboxCompilerCache::Auto;
        cfg.disk.sccache = true;
        let report =
            sandbox_cache_doctor_json(&cfg, None, &["sandbox.compiler_cache=auto".to_string()]);
        assert_eq!(report["authority"], "sandbox.compiler_cache");
        assert_eq!(report["mode"], "auto");
        assert_eq!(report["origin"], "runtime");
        assert_eq!(report["candidate_inputs"]["disk_sccache"], true);
        assert_eq!(report["contained"]["supported_backend"], "bwrap");
        assert_eq!(report["transport"]["endpoint"], "/tmp/thegn-sccache.sock");
        assert!(
            report["transport"]["fail_soft"]
                .as_str()
                .is_some_and(|text| text.contains("compiler-version transport probe"))
        );
        assert!(report["contained"]["grants"].as_array().unwrap().len() >= 2);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn fail_soft_wrapper_retries_transport_failure_but_not_compiler_failure() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let fake_sccache = temp.path().join("sccache");
        let fake_compiler = temp.path().join("rustc");
        let compiler_log = temp.path().join("compiler.log");
        std::fs::write(
            &fake_sccache,
            "#!/bin/sh\n[ -z \"${SCCACHE_IGNORE_SERVER_IO_ERROR:-}\" ] || exit 80\nif [ \"${2:-}\" = --version ]; then\n  [ \"${THEGN_FAKE_SCCACHE_ENDPOINT:-}\" = reachable ] && exit 0\n  exit 70\nfi\nexit 42\n",
        )
        .unwrap();
        std::fs::write(
            &fake_compiler,
            format!(
                "#!/bin/sh\nprintf invoked >> {}\nexit 0\n",
                thegn_core::util::sh_quote(&compiler_log.to_string_lossy())
            ),
        )
        .unwrap();
        for path in [&fake_sccache, &fake_compiler] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let fallback_log = temp.path().join("fallback.log");
        let wrapper = write_fail_soft_wrapper_in(
            &fake_sccache.to_string_lossy(),
            temp.path(),
            temp.path(),
            "/usr/bin/timeout",
        )
        .unwrap();

        #[expect(
            clippy::disallowed_methods,
            reason = "test-only wrapper smoke waits for a local fake compiler, never on the event loop"
        )]
        let compiler_failure = Command::new(&wrapper)
            .arg(&fake_compiler)
            .env("SCCACHE_IGNORE_SERVER_IO_ERROR", "1")
            .env("THEGN_FAKE_SCCACHE_ENDPOINT", "reachable")
            .status()
            .unwrap();
        assert_eq!(compiler_failure.code(), Some(42));
        assert!(!compiler_log.exists());
        assert!(!fallback_log.exists());

        let protected_target = temp.path().join("protected-target");
        std::fs::write(&protected_target, b"keep me").unwrap();
        std::os::unix::fs::symlink(&protected_target, &fallback_log).unwrap();
        #[expect(
            clippy::disallowed_methods,
            reason = "test-only wrapper smoke waits for a local fake compiler, never on the event loop"
        )]
        let transport_failure = Command::new(&wrapper)
            .arg(&fake_compiler)
            .env("SCCACHE_IGNORE_SERVER_IO_ERROR", "1")
            .env("THEGN_FAKE_SCCACHE_ENDPOINT", "unreachable")
            .status()
            .unwrap();
        assert!(transport_failure.success());
        assert!(compiler_log.exists());
        assert_eq!(std::fs::read(&protected_target).unwrap(), b"keep me");
        assert!(
            std::fs::symlink_metadata(&fallback_log)
                .is_ok_and(|metadata| metadata.file_type().is_file())
        );
        assert!(
            std::fs::read_to_string(&fallback_log)
                .is_ok_and(|log| log.contains("retried compiler directly"))
        );

        for _ in 0..100 {
            #[expect(
                clippy::disallowed_methods,
                reason = "test-only wrapper smoke waits for a local fake compiler, never on the event loop"
            )]
            let repeated_fallback = Command::new(&wrapper)
                .arg(&fake_compiler)
                .env("SCCACHE_IGNORE_SERVER_IO_ERROR", "1")
                .env("THEGN_FAKE_SCCACHE_ENDPOINT", "unreachable")
                .status()
                .unwrap();
            assert!(repeated_fallback.success());
        }
        assert!(
            std::fs::metadata(&fallback_log).is_ok_and(|metadata| metadata.len() < 256),
            "the diagnostic keeps only the latest fallback instead of growing per retry"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    #[ignore = "real bwrap+sccache smoke; run explicitly on a host with user namespaces"]
    fn real_bwrap_cache_hit_and_unreachable_transport_compile_fallback() {
        let sccache = thegn_core::util::which_path("sccache")
            .expect("real cache smoke requires sccache on PATH");
        let rustc =
            thegn_core::util::which_path("rustc").expect("real cache smoke requires rustc on PATH");
        assert!(
            status_with_timeout(
                &[
                    "bwrap".into(),
                    "--ro-bind".into(),
                    "/".into(),
                    "/".into(),
                    "--unshare-pid".into(),
                    "--die-with-parent".into(),
                    "--".into(),
                    "true".into(),
                ],
                Duration::from_secs(2),
            ),
            "real cache smoke requires a working bwrap user namespace"
        );
        let mut cfg = Config::default();
        cfg.sandbox.compiler_cache = SandboxCompilerCache::Auto;
        cfg.disk.sccache_dir = format!("/tmp/thegn-sccache-real-bwrap-{}", std::process::id());
        let mut spec = resolved_bwrap_spec(&cfg)
            .expect("real cache smoke requires a resolvable bwrap sandbox");
        assert!(
            status_with_timeout(
                &thegn_core::sandbox::enter_argv(&spec, "rustc --version >/dev/null")
                    .expect("valid volume names"),
                Duration::from_secs(10),
            ),
            "real cache smoke requires the fully resolved repository sandbox to run"
        );
        spec.env_overrides
            .insert("RUSTC_WRAPPER".into(), "sccache".into());
        let decision = apply_sandbox_compiler_cache(
            &mut spec,
            &cfg,
            Path::new(env!("CARGO_MANIFEST_DIR")),
            &[],
        );
        assert!(
            decision.active,
            "real cache smoke requires the contained readiness probe to pass: {}",
            decision.reason
        );
        let wrapper = spec.env_overrides["RUSTC_WRAPPER"].clone();
        let compile_twice = format!(
            "mkdir -p /tmp/thegn-cache-smoke-out && \
             printf 'fn main() {{}}\\n' >/tmp/thegn-cache-smoke.rs && \
             {wrapper} {rustc} --crate-name thegn_cache_smoke --crate-type rlib --emit=link --out-dir /tmp/thegn-cache-smoke-out /tmp/thegn-cache-smoke.rs && \
             {wrapper} {rustc} --crate-name thegn_cache_smoke --crate-type rlib --emit=link --out-dir /tmp/thegn-cache-smoke-out /tmp/thegn-cache-smoke.rs && \
             test -f /tmp/thegn-cache-smoke-out/libthegn_cache_smoke.rlib && \
             {sccache} --show-stats | grep -Eq 'Cache hits[[:space:]]+[1-9]'",
            wrapper = thegn_core::util::sh_quote(&wrapper),
            rustc = thegn_core::util::sh_quote(&rustc),
            sccache = thegn_core::util::sh_quote(&sccache),
        );
        assert!(
            status_with_timeout(
                &thegn_core::sandbox::enter_argv(&spec, &compile_twice)
                    .expect("valid volume names"),
                Duration::from_secs(20),
            ),
            "contained repeated compile did not produce a real sccache hit"
        );

        let fallback_log = compiler_cache_dirs_for_spec(&spec).log.join(FALLBACK_LOG);
        let _ = std::fs::remove_file(&fallback_log);
        let compiler_error = format!(
            "mkdir -p /tmp/thegn-cache-error-out; \
             printf 'fn main() {{ let _ = ; }}\\n' >/tmp/thegn-cache-error.rs; \
             ! {} {} --crate-name thegn_cache_error --crate-type rlib --emit=link --out-dir /tmp/thegn-cache-error-out /tmp/thegn-cache-error.rs",
            thegn_core::util::sh_quote(&wrapper),
            thegn_core::util::sh_quote(&rustc),
        );
        assert!(
            status_with_timeout(
                &thegn_core::sandbox::enter_argv(&spec, &compiler_error)
                    .expect("valid volume names"),
                Duration::from_secs(10),
            ),
            "a genuine compiler error must remain a failure"
        );
        assert!(
            !fallback_log.exists(),
            "a reachable sccache compiler error must not be retried or logged as transport fallback"
        );

        let unreachable = format!(
            "export SCCACHE_SERVER_UDS=/definitely-missing/thegn.sock; \
             mkdir -p /tmp/thegn-cache-fallback-out; \
             printf 'fn main() {{}}\\n' >/tmp/thegn-cache-fallback.rs; \
             {} {} --crate-name thegn_cache_fallback --crate-type rlib --emit=link --out-dir /tmp/thegn-cache-fallback-out /tmp/thegn-cache-fallback.rs && \
             test -f /tmp/thegn-cache-fallback-out/libthegn_cache_fallback.rlib",
            thegn_core::util::sh_quote(&wrapper),
            thegn_core::util::sh_quote(&rustc),
        );
        assert!(
            status_with_timeout(
                &thegn_core::sandbox::enter_argv(&spec, &unreachable).expect("valid volume names"),
                Duration::from_secs(10),
            ),
            "the fail-soft wrapper must run rustc when sccache transport fails"
        );
        assert!(
            std::fs::read_to_string(&fallback_log)
                .is_ok_and(|log| log.contains("retried compiler directly")),
            "runtime fallback must leave a durable diagnostic"
        );

        cfg.sandbox.compiler_cache = SandboxCompilerCache::Off;
        spec.env_overrides
            .insert("RUSTC_WRAPPER".into(), "sccache".into());
        spec.env_overrides.insert(
            "SCCACHE_SERVER_UDS".into(),
            "/tmp/inherited-host.sock".into(),
        );
        let off = apply_sandbox_compiler_cache_with(
            &mut spec,
            &cfg,
            Path::new(env!("CARGO_MANIFEST_DIR")),
            &[],
            |_| panic!("off must not probe"),
        );
        assert!(!off.active);
        assert!(status_with_timeout(
            &thegn_core::sandbox::enter_argv(
                &spec,
                "test -z \"${RUSTC_WRAPPER:-}\" && \
                 test -z \"${SCCACHE_SERVER_UDS:-}\" && \
                 test -z \"${SCCACHE_IGNORE_SERVER_IO_ERROR:-}\" && \
                 mkdir -p /tmp/thegn-cache-off-out && \
                 printf 'fn main() {}\\n' >/tmp/thegn-cache-off.rs && \
                 rustc --crate-name thegn_cache_off --crate-type rlib --emit=link \
                   --out-dir /tmp/thegn-cache-off-out /tmp/thegn-cache-off.rs && \
                 test -f /tmp/thegn-cache-off-out/libthegn_cache_off.rlib",
            )
            .expect("valid volume names"),
            Duration::from_secs(10),
        ));
    }
    #[test]
    fn status_probe_maps_exit_status_and_spawn_failure() {
        if !cfg!(unix) {
            return;
        }
        assert!(status_with_timeout(
            &["true".into()],
            Duration::from_secs(1)
        ));
        assert!(!status_with_timeout(
            &["/bin/sh".into(), "-c".into(), "exit 4".into()],
            Duration::from_secs(1),
        ));
        assert!(!status_with_timeout(
            &["/no/such/status-probe".into()],
            Duration::from_secs(1),
        ));
        assert!(!status_with_timeout(&[], Duration::from_secs(1)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn status_probe_timeout_kills_the_probe_group() {
        use std::time::Instant;

        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("grandchild.pid");
        let argv = vec![
            "/bin/sh".into(),
            "-c".into(),
            "sleep 30 & echo $! > \"$1\"; sleep 30".into(),
            "status-probe-test".into(),
            pidfile.to_string_lossy().into_owned(),
        ];
        let started = Instant::now();
        assert!(!status_with_timeout(&argv, Duration::from_millis(200)));
        assert!(started.elapsed() < Duration::from_secs(2));
        let pid = std::fs::read_to_string(pidfile).unwrap();
        let child_stat = Path::new("/proc").join(pid.trim()).join("stat");
        let deadline = Instant::now() + Duration::from_secs(2);
        while let Ok(stat) = std::fs::read_to_string(&child_stat) {
            let state = stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.trim().chars().next());
            if state == Some('Z') {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "grandchild still running: {stat}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
