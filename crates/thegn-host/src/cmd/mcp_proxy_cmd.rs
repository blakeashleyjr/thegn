//! `thegn mcp {status,reload,wire,secret,preset}` + the `emit --proxy` block.
//!
//! The stdio shim itself (`thegn mcp proxy`) is [`crate::mcp_proxy::run_shim`];
//! this module is the operator surface around it. The security-critical parts —
//! the secret-free wired entry, the default-deny exposure the status prints, the
//! keyring custody — are here; the pure merge/aggregate/filter they rely on is
//! in `thegn_core` (unit-tested).

use std::io::BufRead;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde_json::{Map, Value, json};
use thegn_core::config::Config;
use thegn_core::mcp::wire::{self, WireOutcome};
use thegn_core::outln;

use super::mcp::{PresetAction, SecretAction};

/// The command an agent runs for the proxy. Prefer an installed copy on PATH;
/// never persist a worktree build artifact, which can be replaced or removed.
fn proxy_command() -> String {
    installed_thegn_command(
        std::env::var_os("PATH")
            .into_iter()
            .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>()),
    )
}

fn installed_thegn_command(paths: impl IntoIterator<Item = PathBuf>) -> String {
    paths
        .into_iter()
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("thegn"))
        .find(|path| {
            is_executable(path)
                && std::fs::canonicalize(path).is_ok_and(|resolved| {
                    is_executable(&resolved)
                        && !is_build_tree_path(path)
                        && !is_build_tree_path(&resolved)
                })
        })
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|| "thegn".to_string())
}

fn is_executable(path: &Path) -> bool {
    path.metadata().is_ok_and(|metadata| {
        metadata.is_file() && crate::platform::gate_path::executable_bit(&metadata) != Some(false)
    })
}

fn is_build_tree_path(path: &Path) -> bool {
    path.components()
        .any(|part| part.as_os_str() == std::ffi::OsStr::new("target"))
}

/// The `emit --proxy` block: the secret-free proxy entry, in the same
/// `{ name: { command, args } }` shape `settings_block` produces (no `env`).
pub fn proxy_emit_block() -> Value {
    let mut map = Map::new();
    map.insert(
        wire::ENTRY_KEY.to_string(),
        wire::proxy_entry(&proxy_command()),
    );
    Value::Object(map)
}

// ── status ──────────────────────────────────────────────────────────────────

fn upstream_status_json(r: &crate::mcp_proxy::hub::UpstreamReport) -> Value {
    json!({
        "name": r.name,
        "scope": r.scope,
        "partition_key": r.partition_key,
        "running": r.running,
        "breaker": r.breaker,
        "health_age_ms": r.health_age_ms,
        "exposed_tools": r.exposed.len(),
        "hidden_tools": r.hidden.len(),
        "invalid_tools": r.invalid,
        "collision_tools": r.collisions,
        "exposed": r.exposed,
        "withheld_reason": r.withheld_reason,
        "error": r.error,
    })
}

/// Probe the configured upstreams live (spawn, handshake, filter) and report
/// per-upstream state. A live probe — like doctor — so counts are real.
pub fn status(cfg: &Config, as_json: bool) -> Result<()> {
    if !cfg.mcp_proxy.enabled {
        if as_json {
            outln!("{}", json!({ "enabled": false, "upstreams": [] }));
        } else {
            outln!("mcp proxy is disabled ([mcp_proxy] enabled = false)");
        }
        return Ok(());
    }
    let hub = crate::mcp_proxy::build_hub_for_cwd(cfg);
    let now = crate::mcp_proxy::now_ms();
    let reports = hub.reports(now);

    if as_json {
        let ups: Vec<Value> = reports.iter().map(upstream_status_json).collect();
        outln!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "enabled": true,
                "advertised_tools": hub.tool_count(),
                "upstreams": ups,
            }))?
        );
        return Ok(());
    }

    if reports.is_empty() {
        outln!(
            "no exposed upstreams (default-deny — add [mcp_servers.<name>.proxy] tools = [...])"
        );
        return Ok(());
    }
    outln!("mcp proxy: {} tool(s) advertised", hub.tool_count());
    for r in &reports {
        let state = if let Some(reason) = &r.withheld_reason {
            format!("withheld — {reason}")
        } else if let Some(err) = &r.error {
            format!("error — {err}")
        } else if r.running {
            format!("running (breaker={})", r.breaker)
        } else {
            "not running".to_string()
        };
        outln!("{} [scope={}] {state}", r.name, r.scope);
        if let Some(k) = &r.partition_key {
            outln!("  partition: {k}");
        }
        if r.withheld_reason.is_none() && r.error.is_none() {
            outln!(
                "  exposed: {} ({}) | hidden: {} | invalid: {} | collisions: {}",
                r.exposed.len(),
                r.exposed.join(", "),
                r.hidden.len(),
                r.invalid,
                r.collisions
            );
        }
    }
    Ok(())
}

// ── reload ──────────────────────────────────────────────────────────────────

/// Ask the daemon to re-read config and reconcile its upstreams. Standalone
/// (no daemon) re-reads config on each `thegn mcp proxy` launch, so reload is a
/// daemon-only verb.
pub fn reload(cfg: &Config) -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        match super::session::connect(cfg).await {
            Ok(client) => match client.mcp_proxy_reload().await {
                Ok(rep) => {
                    if rep.actions.is_empty() {
                        outln!("mcp proxy: already in sync (no changes)");
                    } else {
                        outln!("mcp proxy reconciled:");
                        for a in &rep.actions {
                            outln!("  {} {} [{}]", a.kind, a.upstream, a.partition_key);
                        }
                    }
                    if rep.tools_changed {
                        outln!("  → notified connected agents (tools/list_changed)");
                    }
                    Ok(())
                }
                Err(e) => bail!("reload failed: {e}"),
            },
            Err(_) => {
                outln!(
                    "no thegn daemon is running — the standalone proxy re-reads config on \
                     each `thegn mcp proxy` launch, so no reload is needed"
                );
                Ok(())
            }
        }
    })
}

// ── wire ──────────────────────────────────────────────────────────────────

use wire::WireFormat as Format;

/// A per-vendor MCP-settings adapter: where the file lives (under `$HOME`),
/// its format, the path to the object holding server entries, and the home
/// directory whose presence means the agent is installed. Vendor specifics are
/// confined here (the seam rule). Paths are best-effort per vendor; the merge
/// semantics (secret-free, marked, idempotent, non-clobbering) are the
/// unit-tested guarantee in `thegn_core::mcp::wire`.
#[derive(Debug)]
struct Adapter {
    kind: &'static str,
    rel_path: &'static str,
    format: Format,
    container: &'static [&'static str],
    /// Relative to `$HOME`: exists once the agent has been run or installed.
    detect: &'static str,
    /// Env var that relocates the agent's home (`CODEX_HOME`); `rel_path`'s
    /// first component is then replaced by its value.
    home_env: Option<&'static str>,
}

const ADAPTERS: &[Adapter] = &[
    Adapter {
        kind: "claude",
        rel_path: ".claude.json",
        format: Format::Json,
        container: &["mcpServers"],
        detect: ".claude",
        home_env: None,
    },
    Adapter {
        kind: "codex",
        rel_path: ".codex/config.toml",
        format: Format::Toml,
        container: &["mcp_servers"],
        detect: ".codex",
        home_env: Some("CODEX_HOME"),
    },
    Adapter {
        kind: "pi",
        rel_path: ".pi/agent/mcp.json",
        format: Format::Json,
        container: &["mcpServers"],
        detect: ".pi/agent",
        home_env: Some("PI_CODING_AGENT_DIR"),
    },
    Adapter {
        kind: "hermes",
        rel_path: ".hermes/config.yaml",
        format: Format::Yaml,
        container: &["mcp_servers"],
        detect: ".hermes",
        home_env: Some("HERMES_HOME"),
    },
    Adapter {
        kind: "cursor",
        rel_path: ".cursor/mcp.json",
        format: Format::Json,
        container: &["mcpServers"],
        detect: ".cursor",
        home_env: None,
    },
    Adapter {
        kind: "windsurf",
        rel_path: ".codeium/windsurf/mcp_config.json",
        format: Format::Json,
        container: &["mcpServers"],
        detect: ".codeium/windsurf",
        home_env: None,
    },
    Adapter {
        kind: "vscode",
        rel_path: ".config/Code/User/mcp.json",
        format: Format::Json,
        container: &["servers"],
        detect: ".config/Code",
        home_env: None,
    },
    Adapter {
        kind: "zed",
        rel_path: ".config/zed/settings.json",
        format: Format::Json,
        container: &["context_servers"],
        detect: ".config/zed",
        home_env: None,
    },
    Adapter {
        kind: "gemini",
        rel_path: ".gemini/settings.json",
        format: Format::Json,
        container: &["mcpServers"],
        detect: ".gemini",
        home_env: None,
    },
    Adapter {
        kind: "amp",
        rel_path: ".config/amp/settings.json",
        format: Format::Json,
        container: &["mcpServers"],
        detect: ".config/amp",
        home_env: None,
    },
];

fn adapter(kind: &str) -> Option<&'static Adapter> {
    ADAPTERS.iter().find(|a| a.kind == kind)
}

fn known_kinds() -> String {
    format!("{}, pi", adapter_kinds())
}

fn adapter_kinds() -> String {
    ADAPTERS
        .iter()
        .map(|a| a.kind)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The settings file an adapter writes. `home_env` (when set to an absolute
/// path) relocates the agent home: `$CODEX_HOME/config.toml`.
fn settings_path(
    a: &Adapter,
    home: &std::path::Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> PathBuf {
    if a.kind == "pi" {
        let directory = env("PI_CODING_AGENT_DIR");
        let cwd = std::env::current_dir().unwrap_or_else(|_| home.to_path_buf());
        return pi_settings_path(home, &cwd, directory.as_deref());
    }
    if let Some(var) = a.home_env
        && let Some(dir) = env(var).filter(|d| std::path::Path::new(d).is_absolute())
        && let Some((_, rest)) = a.rel_path.split_once('/')
    {
        return PathBuf::from(dir).join(rest);
    }
    home.join(a.rel_path)
}

fn pi_settings_path(
    home: &std::path::Path,
    cwd: &std::path::Path,
    override_dir: Option<&str>,
) -> PathBuf {
    let Some(dir) = override_dir.filter(|dir| !dir.is_empty()) else {
        return home.join(".pi/agent/mcp.json");
    };
    let expanded = if dir == "~" {
        home.to_path_buf()
    } else if let Some(rest) = dir.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(dir)
    };
    let directory = if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    };
    directory.join("mcp.json")
}

/// Whether the agent looks installed for this user: its home directory (or
/// its relocated home) exists.
fn detected(a: &Adapter, home: &std::path::Path, env: &dyn Fn(&str) -> Option<String>) -> bool {
    if a.kind == "pi" {
        let directory = env("PI_CODING_AGENT_DIR");
        let cwd = std::env::current_dir().unwrap_or_else(|_| home.to_path_buf());
        let path = pi_settings_path(home, &cwd, directory.as_deref());
        return path.parent().is_some_and(std::path::Path::is_dir);
    }
    if let Some(var) = a.home_env
        && let Some(dir) = env(var).filter(|d| std::path::Path::new(d).is_absolute())
    {
        return std::path::Path::new(&dir).is_dir();
    }
    home.join(a.detect).exists()
}

/// Which adapters a bare `thegn mcp wire` targets: every adapter whose kind
/// matches a configured `[[agents]]` name or provider, plus every agent that is
/// installed for this user — so wiring works on first run with no config.
fn default_targets(
    cfg: &Config,
    home: &std::path::Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<&'static Adapter> {
    let configured: std::collections::HashSet<String> = cfg
        .agents
        .iter()
        .flat_map(|a| {
            let mut ids = vec![a.name.to_ascii_lowercase()];
            if let Some(p) = &a.provider {
                ids.push(p.to_ascii_lowercase());
            }
            ids
        })
        .collect();
    ADAPTERS
        .iter()
        .filter(|a| configured.contains(a.kind) || detected(a, home, env))
        .collect()
}

/// Wire (or `--remove`) thegn's MCP entries into agent CLI settings: the
/// aggregated proxy (`thegn`) and thegn's own docs/state server
/// (`thegn-serve`).
pub fn wire(cfg: &Config, agent: Option<&str>, all: bool, remove: bool) -> Result<()> {
    let home = thegn_core::util::home();
    let env = |k: &str| -> Option<String> { std::env::var(k).ok() };
    let (targets, pi_target): (Vec<&Adapter>, bool) = if let Some(kind) = agent {
        if kind.eq_ignore_ascii_case("pi") {
            (Vec::new(), true)
        } else {
            match adapter(kind) {
                Some(a) => (vec![a], false),
                None => bail!("unknown agent `{kind}` — known: {}", known_kinds()),
            }
        }
    } else if all {
        (ADAPTERS.iter().collect(), true)
    } else {
        let hits = default_targets(cfg, &home, &env);
        let configured_pi_dir = configured_pi_dir(cfg);
        let pi_dir = env("PI_CODING_AGENT_DIR").or(configured_pi_dir);
        let pi_detected = cfg.agents.iter().any(|a| {
            a.name.eq_ignore_ascii_case("pi")
                || a.provider
                    .as_deref()
                    .is_some_and(|p| p.eq_ignore_ascii_case("pi"))
                || a.harness
                    .as_deref()
                    .is_some_and(|h| h.eq_ignore_ascii_case("pi"))
        }) || pi_dir
            .as_deref()
            .map(|dir| resolve_pi_dir(&home, dir))
            .unwrap_or_else(|| home.join(".pi"))
            .is_dir()
            || (pi_dir.is_none() && home.join(".pi").is_dir());
        if hits.is_empty() && !pi_detected {
            bail!(
                "no configured [[agents]] or installed agent matches a known adapter — \
                 pass --agent <kind> or --all (known: {})",
                known_kinds()
            );
        }
        (hits, pi_detected)
    };

    let command = proxy_command();
    if pi_target {
        outln!(
            "{}",
            wire_pi_extension(
                &home,
                env("PI_CODING_AGENT_DIR")
                    .or_else(|| configured_pi_dir(cfg))
                    .as_deref(),
                remove,
            )
        );
    }
    for a in targets {
        for line in wire_target(a, &home, &env, &command, remove) {
            outln!("{line}");
        }
    }
    Ok(())
}

const PI_EXTENSION_VERSION: &str = "1";
const PI_EXTENSION_BODY: &str = include_str!("../../../../extensions/pi/thegn-agent-state.ts");
const PI_EXTENSION_MARKER: &str = "// x-thegn-managed: version=";

fn pi_extension_content() -> String {
    use sha2::Digest as _;

    let digest = sha2::Sha256::digest(PI_EXTENSION_BODY.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("{PI_EXTENSION_MARKER}{PI_EXTENSION_VERSION} sha256={digest}\n{PI_EXTENSION_BODY}")
}

fn configured_pi_dir(cfg: &Config) -> Option<String> {
    cfg.agents
        .iter()
        .find(|role| {
            role.harness
                .as_deref()
                .is_some_and(|h| h.eq_ignore_ascii_case("pi"))
        })
        .and_then(|role| role.env.get("PI_CODING_AGENT_DIR").cloned())
}

fn resolve_pi_dir(home: &std::path::Path, dir: &str) -> PathBuf {
    if dir == "~" {
        home.to_path_buf()
    } else if let Some(rest) = dir.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(dir)
    }
}

/// Install/update or remove the managed pi extension. A user edit invalidates
/// the recorded body digest, so thegn leaves that file alone.
fn wire_pi_extension(home: &std::path::Path, pi_home: Option<&str>, remove: bool) -> String {
    use sha2::Digest as _;

    let path = pi_home
        .map(|dir| resolve_pi_dir(home, dir).join("extensions/thegn-agent-state.ts"))
        .unwrap_or_else(|| home.join(".pi/agent/extensions/thegn-agent-state.ts"));
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_file() => Some(metadata),
        Ok(_) => {
            return format!(
                "pi extension: skipped — non-regular file preserved ({})",
                path.display()
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return format!(
                "pi extension: skipped — cannot inspect {}: {error}",
                path.display()
            );
        }
    };
    let current = match metadata
        .as_ref()
        .map(|_| std::fs::read_to_string(&path))
        .transpose()
    {
        Ok(body) => body,
        Err(error) => {
            return format!(
                "pi extension: skipped — cannot read {}: {error}",
                path.display()
            );
        }
    };
    let Some(current) = current else {
        if remove {
            return format!("pi extension: nothing to remove ({})", path.display());
        }
        return match create_pi_extension(&path, &pi_extension_content()) {
            Ok(()) => format!("pi extension: installed ({})", path.display()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => format!(
                "pi extension: skipped — user-owned file preserved ({})",
                path.display()
            ),
            Err(error) => format!("pi extension: skipped — {error}"),
        };
    };

    let Some((header, body)) = current.split_once('\n') else {
        return format!(
            "pi extension: skipped — user-owned file preserved ({})",
            path.display()
        );
    };
    let Some(recorded) = header.strip_prefix(PI_EXTENSION_MARKER) else {
        return format!(
            "pi extension: skipped — user-owned file preserved ({})",
            path.display()
        );
    };
    let Some((_, expected_digest)) = recorded.split_once(" sha256=") else {
        return format!(
            "pi extension: skipped — invalid thegn marker ({})",
            path.display()
        );
    };
    let actual_digest = sha2::Sha256::digest(body.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    if actual_digest != expected_digest {
        return format!(
            "pi extension: skipped — edited file preserved ({})",
            path.display()
        );
    }
    if remove {
        let still_owned_inode = std::fs::symlink_metadata(&path)
            .ok()
            .zip(metadata.as_ref())
            .is_some_and(|(current_meta, old_meta)| same_file(&current_meta, old_meta));
        if !still_owned_inode {
            return format!(
                "pi extension: skipped — file changed during removal ({})",
                path.display()
            );
        }
        return match std::fs::remove_file(&path) {
            Ok(()) => format!("pi extension: removed ({})", path.display()),
            Err(error) => format!(
                "pi extension: skipped — cannot remove {}: {error}",
                path.display()
            ),
        };
    }
    let desired = pi_extension_content();
    if current == desired {
        format!("pi extension: unchanged ({})", path.display())
    } else {
        match metadata.as_ref().map_or_else(
            || {
                Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "managed file disappeared",
                ))
            },
            |original| replace_pi_extension(&path, &desired, original),
        ) {
            Ok(()) => format!("pi extension: updated ({})", path.display()),
            Err(error) => format!("pi extension: skipped — {error}"),
        }
    }
}

fn create_pi_extension(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = pi_temp_path(path);
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    file.write_all(contents.as_bytes())?;
    drop(file);
    let result = std::fs::hard_link(&temp, path);
    drop(std::fs::remove_file(temp));
    result?;
    Ok(())
}

fn pi_temp_path(path: &std::path::Path) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("extension.ts");
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    path.with_file_name(format!(".{name}.thegn-{}-{nonce}.tmp", std::process::id()))
}

fn replace_pi_extension(
    path: &std::path::Path,
    contents: &str,
    original: &std::fs::Metadata,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = pi_temp_path(path);
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    file.write_all(contents.as_bytes())?;
    drop(file);
    let current = std::fs::symlink_metadata(path)?;
    if !current.file_type().is_file() || !same_file(&current, original) {
        drop(std::fs::remove_file(&temp));
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "managed file identity changed",
        ));
    }
    let result = std::fs::rename(&temp, path);
    if result.is_err() {
        drop(std::fs::remove_file(temp));
    }
    result
}

#[cfg(unix)]
fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(not(unix))]
fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    a.len() == b.len() && a.modified().ok() == b.modified().ok()
}

/// Wire (or remove) one agent end to end: its MCP entries, then its lifecycle
/// hooks. Returns the report lines; a refusal is a line, never an error, so
/// one agent's foreign entry never blocks the next.
fn wire_target(
    a: &Adapter,
    home: &std::path::Path,
    env: &dyn Fn(&str) -> Option<String>,
    command: &str,
    remove: bool,
) -> Vec<String> {
    let mut lines = Vec::new();
    let path = settings_path(a, home, env);
    match wire_file(a, &path, command, remove) {
        Ok(outcomes) => {
            for (key, outcome) in outcomes {
                lines.push(format!(
                    "{} {key}: {} ({})",
                    a.kind,
                    outcome.as_str(),
                    path.display()
                ));
            }
        }
        Err(e) => lines.push(format!("{}: skipped — {e}", a.kind)),
    }
    if let Some(hook_path) = hooks_path(a, home, env) {
        match wire_hooks_file(a, &hook_path, command, remove) {
            Ok(outcome) => lines.push(format!(
                "{} hooks: {} ({})",
                a.kind,
                outcome.as_str(),
                hook_path.display()
            )),
            Err(e) => lines.push(format!("{} hooks: skipped — {e}", a.kind)),
        }
    }
    lines
}

/// The agents that have lifecycle hooks thegn can write (`claude`, `codex`).
pub fn hook_capable(kind: &str) -> bool {
    matches!(kind, "claude" | "codex")
}

/// Agent kinds installed for this user that thegn can wire and that are not
/// fully wired yet (an MCP entry or a lifecycle hook is missing). The welcome
/// tour offers exactly these; an empty answer means there is nothing to offer.
pub fn unwired_detected_agents(_cfg: &Config) -> Vec<String> {
    let home = thegn_core::util::home();
    let env = |k: &str| -> Option<String> { std::env::var(k).ok() };
    let command = proxy_command();
    unwired_detected_in(&home, &env, &command)
}

/// Installed hook-capable agents that are not fully wired. Configured-but-not-
/// installed agents are never offered, so detection is the only filter on the
/// adapter list (configured names cannot add an offer on their own).
fn unwired_detected_in(
    home: &std::path::Path,
    env: &dyn Fn(&str) -> Option<String>,
    command: &str,
) -> Vec<String> {
    unwired_detected_in_with(home, env, command, |a| detected(a, home, env))
}

fn unwired_detected_in_with(
    home: &std::path::Path,
    env: &dyn Fn(&str) -> Option<String>,
    command: &str,
    mut is_detected: impl FnMut(&Adapter) -> bool,
) -> Vec<String> {
    ADAPTERS
        .iter()
        .filter(|a| hook_capable(a.kind))
        .filter(|a| is_detected(a))
        .filter(|a| !is_wired(a, home, env, command))
        .map(|a| a.kind.to_string())
        .collect()
}

/// Whether wiring the agent now would change nothing (dry run on the text).
fn is_wired(
    a: &Adapter,
    home: &std::path::Path,
    env: &dyn Fn(&str) -> Option<String>,
    command: &str,
) -> bool {
    let read = |p: &std::path::Path| match std::fs::read_to_string(p) {
        Ok(body) => Ok(body),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error),
    };
    // A file thegn cannot wire (unparseable, foreign entry) counts as done: an
    // offer to wire it could only fail.
    let mcp_ok = match read(&settings_path(a, home, env)) {
        Ok(body) => match wire::apply_all(a.format, &body, a.container, command, &[], false) {
            Ok((_, outcomes)) => outcomes.iter().all(|(_, o)| *o == WireOutcome::Unchanged),
            Err(_) => true,
        },
        Err(_) => true,
    };
    // Same rule for the hooks file: `wire_hooks_file` refuses an unparseable
    // one, so treating it as empty here would offer a wire that always fails.
    let hooks_ok = hooks_path(a, home, env).is_none_or(|p| {
        let Ok(body) = read(&p) else {
            return true;
        };
        let outcome = match a.kind {
            "claude" => {
                let parsed = if body.trim().is_empty() {
                    Ok(Value::Object(Map::new()))
                } else {
                    serde_json::from_str::<Value>(&body)
                };
                let Ok(mut v) = parsed else {
                    return true;
                };
                wire::apply_claude_hooks(&mut v, command, false)
            }
            _ => {
                let Ok(mut doc) = body.parse::<toml_edit::DocumentMut>() else {
                    return true;
                };
                wire::apply_codex_notify(&mut doc, command, false)
            }
        };
        matches!(outcome, Ok(WireOutcome::Unchanged) | Err(_))
    });
    mcp_ok && hooks_ok
}

/// Wire the named agent kinds (MCP entries + lifecycle hooks), as the welcome
/// tour's one-key accept does. Returns one report line per write.
pub fn wire_kinds(kinds: &[String]) -> Result<Vec<String>> {
    let home = thegn_core::util::home();
    let env = |k: &str| -> Option<String> { std::env::var(k).ok() };
    let command = proxy_command();
    let mut lines = Vec::new();
    for kind in kinds {
        let Some(a) = adapter(kind) else {
            bail!("unknown agent `{kind}` — known: {}", adapter_kinds());
        };
        lines.extend(wire_target(a, &home, &env, &command, false));
    }
    Ok(lines)
}

/// Where an agent's lifecycle-hook settings live: Claude's `settings.json`
/// (relocated by an absolute `CLAUDE_CONFIG_DIR`) or Codex's `config.toml`.
fn hooks_path(
    a: &Adapter,
    home: &std::path::Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<PathBuf> {
    match a.kind {
        "claude" => Some(
            env("CLAUDE_CONFIG_DIR")
                .filter(|d| std::path::Path::new(d).is_absolute())
                .map(|d| PathBuf::from(d).join("settings.json"))
                .unwrap_or_else(|| home.join(".claude/settings.json")),
        ),
        "codex" => Some(settings_path(a, home, env)),
        _ => None,
    }
}

/// Apply thegn's lifecycle hooks to one agent's settings file. Same rules as
/// `wire_file`: nothing is written unless something changed, an unparseable
/// file is refused, and `--remove` never creates a file.
fn wire_hooks_file(
    a: &Adapter,
    path: &std::path::Path,
    command: &str,
    remove: bool,
) -> Result<WireOutcome> {
    let body = match std::fs::read_to_string(path) {
        Ok(body) => Some(body),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => bail!("cannot read {}: {e}", path.display()),
    };
    if remove && body.is_none() {
        return Ok(WireOutcome::NothingToRemove);
    }
    let body = body.unwrap_or_default();
    let (outcome, rendered) = match a.kind {
        "claude" => {
            let mut settings: Value = if body.trim().is_empty() {
                Value::Object(Map::new())
            } else {
                serde_json::from_str(&body)
                    .map_err(|e| anyhow::anyhow!("{} is not valid JSON: {e}", path.display()))?
            };
            let outcome = wire::apply_claude_hooks(&mut settings, command, remove)
                .map_err(|e| anyhow::anyhow!(e))?;
            (outcome, serde_json::to_string_pretty(&settings)?)
        }
        _ => {
            let mut doc: toml_edit::DocumentMut = body
                .parse()
                .map_err(|e| anyhow::anyhow!("{} is not valid TOML: {e}", path.display()))?;
            let outcome = wire::apply_codex_notify(&mut doc, command, remove)
                .map_err(|e| anyhow::anyhow!(e))?;
            (outcome, doc.to_string())
        }
    };
    if !matches!(
        outcome,
        WireOutcome::Unchanged | WireOutcome::NothingToRemove
    ) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        write_settings_atomic(path, rendered.as_bytes())?;
    }
    Ok(outcome)
}

/// Apply every [`wire::WIRED_ENTRIES`] row to one settings file, writing it
/// only when something changed. A file that does not parse is refused — never
/// clobbered — and a foreign entry of the same name fails the whole file
/// before anything is written.
fn wire_file(
    a: &Adapter,
    path: &std::path::Path,
    command: &str,
    remove: bool,
) -> Result<Vec<(&'static str, WireOutcome)>> {
    let body = match std::fs::read_to_string(path) {
        Ok(body) => Some(body),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => bail!("cannot read {}: {e}", path.display()),
    };
    if remove && body.is_none() {
        return Ok(wire::WIRED_ENTRIES
            .iter()
            .map(|(key, _)| (*key, WireOutcome::NothingToRemove))
            .collect());
    }
    let body = match body {
        Some(body) if body.trim().is_empty() => {
            bail!(
                "{} exists but is empty or whitespace-only; refusing to rewrite it",
                path.display()
            )
        }
        Some(body) => body,
        None => String::new(),
    };

    let merged = if a.kind == "pi" {
        wire::apply_all_pi(&body, a.container, command, &[], remove)
    } else {
        wire::apply_all(a.format, &body, a.container, command, &[], remove)
    };
    let (rendered, outcomes) = merged.map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;

    let changed = outcomes
        .iter()
        .any(|(_, o)| !matches!(o, WireOutcome::Unchanged | WireOutcome::NothingToRemove));
    if changed {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        write_settings_atomic(path, rendered.as_bytes())?;
    }
    Ok(outcomes)
}

/// Replace an agent settings / config file without ever leaving it truncated.
///
/// `std::fs::write` truncates first, so a crash or ENOSPC midway left e.g.
/// `~/.claude.json` (which holds unrelated user state) empty or half-written.
/// Instead the bytes go to a sibling temp file that is synced and then renamed
/// over the target. A symlinked settings file (dotfile managers) is resolved
/// first so the link survives and its target is what gets replaced. Existing
/// destinations must be regular, writable files, and their permissions are
/// carried over to the replacement.
fn write_settings_atomic(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    let target = match std::fs::canonicalize(path) {
        Ok(resolved) => resolved,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if matches!(
                std::fs::symlink_metadata(path),
                Ok(meta) if meta.file_type().is_symlink()
            ) {
                bail!(
                    "cannot replace dangling settings symlink {}",
                    path.display()
                );
            }
            path.to_path_buf()
        }
        Err(e) => bail!("cannot resolve {}: {e}", path.display()),
    };
    let existing = match std::fs::symlink_metadata(&target) {
        Ok(meta) => {
            if !meta.file_type().is_file() {
                bail!(
                    "refusing to replace non-regular settings destination {}",
                    target.display()
                );
            }
            if meta.permissions().readonly() {
                bail!(
                    "refusing to replace read-only settings destination {}",
                    target.display()
                );
            }
            Some(meta)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => bail!("cannot inspect {}: {error}", target.display()),
    };
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut staged = tempfile::Builder::new()
        .prefix(&format!(".{name}.tmp-"))
        .tempfile_in(parent)
        .map_err(|e| anyhow::anyhow!("cannot stage {}: {e}", target.display()))?;
    staged.write_all(bytes)?;
    if let Some(meta) = existing {
        staged.as_file().set_permissions(meta.permissions())?;
    }
    staged.as_file().sync_all()?;
    // `persist` renames over the target; on failure the temp file is dropped
    // (and removed) and the original is untouched.
    staged
        .persist(&target)
        .map_err(|e| anyhow::anyhow!("cannot replace {}: {}", target.display(), e.error))?;
    if let Err(error) = thegn_core::fsperm::sync_parent_dir(parent) {
        tracing::debug!(%error, path = %target.display(), "settings dir sync failed after replace");
    }
    Ok(())
}

// ── secret ──────────────────────────────────────────────────────────────────

/// Manage keyring entries the proxy resolves at spawn. Backed by the canonical
/// `SecretStore` seam (`crate::secret`) plus the MCP names-only index.
pub fn secret(action: SecretAction) -> Result<()> {
    match action {
        SecretAction::Set { name } => {
            // Read one line from stdin — keeps the value out of argv / shell
            // history. Stop before allocating beyond the broker's value cap.
            let value = read_secret_stdin(std::io::stdin().lock())?;
            crate::secret::mcp_secret_set(&name, &value).map_err(|e| anyhow::anyhow!("{e}"))?;
            outln!("stored keyring:{name} (agents resolve it only at spawn)");
            Ok(())
        }
        SecretAction::Rm { name } => {
            crate::secret::mcp_secret_rm(&name).map_err(|e| anyhow::anyhow!("{e}"))?;
            outln!("removed keyring:{name}");
            Ok(())
        }
        SecretAction::List => {
            let names = crate::secret::mcp_secret_list().map_err(|e| anyhow::anyhow!("{e}"))?;
            if names.is_empty() {
                outln!("no thegn-managed keyring entries");
            } else {
                for n in names {
                    outln!("keyring:{n}");
                }
            }
            Ok(())
        }
    }
}

fn read_secret_stdin(input: impl BufRead) -> Result<String> {
    let mut input = input.take(crate::secret::MAX_SECRET_BYTES + 2);
    let mut value = String::new();
    input.read_line(&mut value)?;
    let value = value.trim_end_matches(['\n', '\r']).to_string();
    if value.len() as u64 > crate::secret::MAX_SECRET_BYTES {
        bail!(
            "secret value exceeds the {} byte limit",
            crate::secret::MAX_SECRET_BYTES
        );
    }
    if value.is_empty() {
        bail!("no value provided on stdin");
    }
    Ok(value)
}

// ── preset ──────────────────────────────────────────────────────────────────

/// List / show curated presets; `--write` appends after printing.
pub fn preset(_cfg: &Config, config_path: PathBuf, action: PresetAction) -> Result<()> {
    use thegn_core::mcp::presets;
    match action {
        PresetAction::List => {
            for p in presets::PRESETS {
                let req = if p.requires.is_empty() {
                    "local (no API key)".to_string()
                } else {
                    format!("requires: {}", p.requires.join("; "))
                };
                outln!("{} [{}] — {}", p.name, p.category, req);
                outln!("  {}", p.description);
            }
            Ok(())
        }
        PresetAction::Show { name, write } => {
            let Some(p) = presets::find(&name) else {
                bail!("no such preset `{name}` (see `thegn mcp preset list`)");
            };
            // Always print first — presets never silently edit config.
            outln!("{}", p.toml);
            if write {
                append_preset_to_config(&config_path, p)?;
                outln!(
                    "# appended [mcp_servers.{}] to {}",
                    p.name,
                    config_path.display()
                );
                if !p.requires.is_empty() {
                    outln!("# NOTE: this preset needs — {}", p.requires.join("; "));
                }
            }
            Ok(())
        }
    }
}

fn append_preset_to_config(
    config_path: &std::path::Path,
    p: &thegn_core::mcp::presets::Preset,
) -> Result<()> {
    let existing = match std::fs::read_to_string(config_path) {
        Ok(body) => body,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if matches!(
                std::fs::symlink_metadata(config_path),
                Ok(meta) if meta.file_type().is_symlink()
            ) {
                bail!(
                    "cannot read dangling settings symlink {}",
                    config_path.display()
                );
            }
            String::new()
        }
        Err(error) => bail!("cannot read {}: {error}", config_path.display()),
    };
    let marker = format!("[mcp_servers.{}]", p.name);
    if existing.contains(&marker) {
        bail!("config already has {marker} — edit it directly rather than appending a duplicate");
    }
    if let Some(parent) = config_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut body = existing;
    if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    body.push('\n');
    body.push_str(p.toml);
    write_settings_atomic(config_path, body.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod wire_tests {
    use super::*;

    /// THE-3305: a settings write never truncates the target in place: the
    /// new bytes arrive via a renamed sibling (a fresh inode), no staging file
    /// is left behind, permissions are kept and a symlink stays a symlink.
    #[test]
    fn settings_write_replaces_via_rename_and_leaves_no_staging_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".claude.json");
        std::fs::write(&path, r#"{"theme":"dark"}"#).unwrap();
        // A second hard link observes the ORIGINAL inode: an in-place
        // truncate+write would change what it reads, a rename does not.
        let witness = tmp.path().join("witness");
        std::fs::hard_link(&path, &witness).unwrap();

        write_settings_atomic(&path, br#"{"theme":"light"}"#).unwrap();

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            r#"{"theme":"light"}"#
        );
        assert_eq!(
            std::fs::read_to_string(&witness).unwrap(),
            r#"{"theme":"dark"}"#,
            "target was rewritten in place instead of replaced by rename"
        );
        let names: Vec<String> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().all(|n| !n.contains(".tmp-")), "{names:?}");
    }

    #[test]
    fn settings_write_keeps_mode_and_follows_symlinked_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("dotfiles-claude.json");
        std::fs::write(&real, "{}").unwrap();
        if crate::platform::test_set_mode(&real, 0o640).is_err() {
            return;
        }
        let link = tmp.path().join(".claude.json");
        if crate::platform::test_symlink(&real, &link).is_err() {
            return;
        }

        write_settings_atomic(&link, b"{\"a\":1}").unwrap();

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "{\"a\":1}");
        assert_eq!(thegn_core::fsperm::mode_bits(&real).unwrap(), Some(0o640));
    }

    #[test]
    fn settings_write_creates_a_missing_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        write_settings_atomic(&path, b"x = 1\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "x = 1\n");
    }

    #[test]
    fn wire_file_replaces_existing_settings_atomically() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        std::fs::write(&path, "{}").unwrap();
        let witness = tmp.path().join("wire-file-witness");
        std::fs::hard_link(&path, &witness).unwrap();

        wire_file(adapter("claude").unwrap(), &path, "/bin/thegn", false).unwrap();

        assert_eq!(std::fs::read_to_string(&witness).unwrap(), "{}");
        assert_ne!(std::fs::read_to_string(&path).unwrap(), "{}");
    }

    #[test]
    fn wire_hooks_replaces_existing_settings_atomically() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        std::fs::write(&path, "{}").unwrap();
        let witness = tmp.path().join("hooks-witness");
        std::fs::hard_link(&path, &witness).unwrap();

        wire_hooks_file(adapter("claude").unwrap(), &path, "/bin/thegn", false).unwrap();

        assert_eq!(std::fs::read_to_string(&witness).unwrap(), "{}");
        assert_ne!(std::fs::read_to_string(&path).unwrap(), "{}");
    }

    #[test]
    fn append_preset_replaces_existing_config_atomically() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "model = 'test'\n").unwrap();
        let witness = tmp.path().join("preset-witness");
        std::fs::hard_link(&path, &witness).unwrap();

        append_preset_to_config(&path, &thegn_core::mcp::presets::PRESETS[0]).unwrap();

        assert_eq!(
            std::fs::read_to_string(&witness).unwrap(),
            "model = 'test'\n"
        );
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("[mcp_servers.")
        );
    }

    #[test]
    fn settings_write_refuses_dangling_symlinks_and_non_regular_destinations() {
        let tmp = tempfile::tempdir().unwrap();
        let missing_target = tmp.path().join("missing-target");
        let dangling = tmp.path().join("settings-link");
        if !crate::platform::test_symlink_supported()
            || crate::platform::test_symlink(&missing_target, &dangling).is_err()
        {
            return;
        }
        assert!(write_settings_atomic(&dangling, b"x").is_err());
        assert!(
            std::fs::symlink_metadata(&dangling)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!missing_target.exists());

        let directory = tmp.path().join("settings-directory");
        std::fs::create_dir(&directory).unwrap();
        assert!(write_settings_atomic(&directory, b"x").is_err());
        assert!(directory.is_dir());
    }

    #[test]
    fn settings_write_refuses_read_only_files_and_keeps_their_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("read-only.json");
        let original = b"{\"user\":true}";
        std::fs::write(&path, original).unwrap();
        if crate::platform::test_set_mode(&path, 0o440).is_err() {
            return;
        }

        let result = write_settings_atomic(&path, b"{\"thegn\":true}");
        assert!(crate::platform::test_set_mode(&path, 0o640).is_ok());
        assert!(result.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    #[test]
    fn preset_read_failure_preserves_existing_config() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("private.toml");
        let original = b"model = 'private'\n";
        std::fs::write(&path, original).unwrap();
        if crate::platform::test_set_mode(&path, 0).is_err() {
            return;
        }
        if std::fs::read(&path).is_ok() {
            assert!(crate::platform::test_set_mode(&path, 0o600).is_ok());
            return;
        }

        let result = append_preset_to_config(&path, &thegn_core::mcp::presets::PRESETS[0]);
        assert!(crate::platform::test_set_mode(&path, 0o600).is_ok());
        assert!(result.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn wire_command_skips_build_tree_binaries_and_falls_back_to_path_lookup() {
        let tmp = tempfile::tempdir().unwrap();
        let build = tmp.path().join("worktree/target/release");
        let installed = tmp.path().join("home/user/.local/bin");
        std::fs::create_dir_all(&build).unwrap();
        std::fs::create_dir_all(&installed).unwrap();
        std::fs::write(build.join("thegn"), "build").unwrap();
        std::fs::write(installed.join("thegn"), "installed").unwrap();
        crate::platform::make_shim_executable(&installed.join("thegn")).unwrap();
        assert_eq!(
            installed_thegn_command([build.clone(), installed.clone()]),
            installed.join("thegn").to_string_lossy().into_owned()
        );
        assert_eq!(
            installed_thegn_command([build]),
            "thegn",
            "fallback is resolved by the agent's PATH at launch"
        );
    }

    #[test]
    fn wire_command_skips_non_executable_shadows_and_relative_path_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let shadow = tmp.path().join("shadow");
        let installed = tmp.path().join("installed");
        std::fs::create_dir_all(&shadow).unwrap();
        std::fs::create_dir_all(&installed).unwrap();
        std::fs::write(shadow.join("thegn"), "not executable").unwrap();
        std::fs::write(installed.join("thegn"), "installed").unwrap();
        crate::platform::make_shim_executable(&installed.join("thegn")).unwrap();

        assert_eq!(
            installed_thegn_command([shadow, installed.clone()]),
            installed.join("thegn").to_string_lossy()
        );
        assert_eq!(installed_thegn_command([PathBuf::from(".")]), "thegn");
    }

    #[cfg(unix)]
    #[test]
    fn wire_command_rejects_build_symlinks_and_keeps_stable_installed_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let build = tmp.path().join("repo/target/debug/thegn");
        let shadow = tmp.path().join("shadow");
        let build_shadow = tmp.path().join("build-shadow");
        let profile = tmp.path().join("profile/bin");
        let store = tmp.path().join("nix/store/thegn");
        std::fs::create_dir_all(build.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&shadow).unwrap();
        std::fs::create_dir_all(&build_shadow).unwrap();
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::create_dir_all(store.parent().unwrap()).unwrap();
        std::fs::write(&build, "build").unwrap();
        std::fs::write(shadow.join("thegn"), "non-executable shadow").unwrap();
        std::fs::write(&store, "installed").unwrap();
        crate::platform::make_shim_executable(&build).unwrap();
        crate::platform::make_shim_executable(&store).unwrap();
        std::os::unix::fs::symlink(&build, build_shadow.join("thegn")).unwrap();
        std::os::unix::fs::symlink(&store, profile.join("thegn")).unwrap();

        let command = installed_thegn_command([shadow, build_shadow.clone(), profile.clone()]);
        assert_eq!(
            command,
            profile.join("thegn").to_string_lossy().into_owned()
        );
        let settings = tmp.path().join("config.toml");
        wire_file(adapter("codex").unwrap(), &settings, &command, false).unwrap();
        let document: toml::Value =
            toml::from_str(&std::fs::read_to_string(settings).unwrap()).unwrap();
        assert_eq!(
            document["mcp_servers"]["thegn"]["command"].as_str(),
            Some(command.as_str())
        );
        assert_eq!(installed_thegn_command([build_shadow]), "thegn");
    }

    #[test]
    fn mcp_secret_stdin_is_bounded_and_does_not_echo_oversized_input() {
        let sentinel = "SECRET_SENTINEL_MCP_VALUE";
        let too_large = format!(
            "{}{}",
            "x".repeat(crate::secret::MAX_SECRET_BYTES as usize),
            sentinel
        );
        let error = read_secret_stdin(std::io::Cursor::new(too_large)).unwrap_err();
        assert!(error.to_string().contains("byte limit"));
        assert!(!error.to_string().contains(sentinel));

        assert_eq!(
            read_secret_stdin(std::io::Cursor::new(format!("{sentinel}\n"))).unwrap(),
            sentinel
        );
        assert_eq!(
            read_secret_stdin(std::io::Cursor::new(format!("{sentinel}\nignored"))).unwrap(),
            sentinel
        );
    }

    #[test]
    fn every_adapter_kind_is_unique_and_codex_is_toml_hermes_yaml() {
        let kinds: std::collections::HashSet<&str> = ADAPTERS.iter().map(|a| a.kind).collect();
        assert_eq!(kinds.len(), ADAPTERS.len());
        let codex = adapter("codex").unwrap();
        assert_eq!(codex.format, Format::Toml);
        assert_eq!(codex.container, &["mcp_servers"]);
        let hermes = adapter("hermes").unwrap();
        assert_eq!(hermes.format, Format::Yaml);
        assert_eq!(hermes.container, &["mcp_servers"]);
        let pi = adapter("pi").unwrap();
        assert_eq!(pi.rel_path, ".pi/agent/mcp.json");
        assert_eq!(pi.container, &["mcpServers"]);
        assert_eq!(pi.home_env, Some("PI_CODING_AGENT_DIR"));
        for a in ADAPTERS
            .iter()
            .filter(|a| a.kind != "codex" && a.kind != "hermes")
        {
            assert_eq!(a.format, Format::Json, "{}", a.kind);
        }
    }

    #[test]
    fn codex_home_relocates_the_settings_file() {
        let home = std::path::Path::new("/home/u");
        let codex = adapter("codex").unwrap();
        assert_eq!(
            settings_path(codex, home, &no_env),
            PathBuf::from("/home/u/.codex/config.toml")
        );
        let relocated = |k: &str| (k == "CODEX_HOME").then(|| "/srv/codex".to_string());
        assert_eq!(
            settings_path(codex, home, &relocated),
            PathBuf::from("/srv/codex/config.toml")
        );
        // A relative CODEX_HOME is ignored rather than resolved against cwd.
        let relative = |k: &str| (k == "CODEX_HOME").then(|| "codex".to_string());
        assert_eq!(
            settings_path(codex, home, &relative),
            PathBuf::from("/home/u/.codex/config.toml")
        );
        let claude = adapter("claude").unwrap();
        assert_eq!(
            settings_path(claude, home, &relocated),
            PathBuf::from("/home/u/.claude.json")
        );
        let pi = adapter("pi").unwrap();
        assert_eq!(
            settings_path(pi, home, &no_env),
            PathBuf::from("/home/u/.pi/agent/mcp.json")
        );
        let relocated_pi = |k: &str| (k == "PI_CODING_AGENT_DIR").then(|| "/srv/pi".to_string());
        assert_eq!(
            settings_path(pi, home, &relocated_pi),
            PathBuf::from("/srv/pi/mcp.json")
        );
        assert_eq!(
            pi_settings_path(home, std::path::Path::new("/repo"), Some("~/.config/pi")),
            PathBuf::from("/home/u/.config/pi/mcp.json")
        );
        assert_eq!(
            pi_settings_path(home, std::path::Path::new("/repo"), Some(".pi/agent")),
            PathBuf::from("/repo/.pi/agent/mcp.json")
        );
        assert_eq!(
            pi_settings_path(home, std::path::Path::new("/repo"), Some("/srv/pi")),
            PathBuf::from("/srv/pi/mcp.json")
        );
    }

    #[test]
    fn pi_extension_install_update_remove_and_user_ownership() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".pi/agent/extensions/thegn-agent-state.ts");

        assert!(wire_pi_extension(tmp.path(), None, false).contains("installed"));
        let installed = std::fs::read_to_string(&path).unwrap();
        assert!(installed.starts_with(PI_EXTENSION_MARKER));
        assert!(wire_pi_extension(tmp.path(), None, false).contains("unchanged"));

        // A prior version with an intact owned body is eligible for update.
        let previous = installed.replacen(
            &format!("{PI_EXTENSION_MARKER}{PI_EXTENSION_VERSION}"),
            &format!("{PI_EXTENSION_MARKER}0"),
            1,
        );
        std::fs::write(&path, previous).unwrap();
        assert!(wire_pi_extension(tmp.path(), None, false).contains("updated"));

        let edited = format!(
            "{}\n// user edit\n",
            std::fs::read_to_string(&path).unwrap()
        );
        std::fs::write(&path, &edited).unwrap();
        assert!(wire_pi_extension(tmp.path(), None, false).contains("edited file preserved"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);
        assert!(wire_pi_extension(tmp.path(), None, true).contains("edited file preserved"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);

        std::fs::write(&path, installed).unwrap();
        assert!(wire_pi_extension(tmp.path(), None, true).contains("removed"));
        assert!(!path.exists());
        assert!(wire_pi_extension(tmp.path(), None, true).contains("nothing to remove"));
    }

    #[test]
    fn pi_extension_does_not_claim_unmarked_files_or_follow_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let pi_dir = tmp.path().join("relocated");
        let path = pi_dir.join("extensions/thegn-agent-state.ts");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "export const userOwned = true;\n").unwrap();
        assert!(
            wire_pi_extension(tmp.path(), Some(pi_dir.to_str().unwrap()), false)
                .contains("user-owned file preserved")
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "export const userOwned = true;\n"
        );
        assert!(
            wire_pi_extension(tmp.path(), Some(pi_dir.to_str().unwrap()), true)
                .contains("user-owned file preserved")
        );

        let linked_dir = tmp.path().join("linked");
        let link = linked_dir.join("extensions/thegn-agent-state.ts");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(tmp.path().join("missing.ts"), &link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(tmp.path().join("missing.ts"), &link).unwrap();
        let result = wire_pi_extension(tmp.path(), Some(linked_dir.to_str().unwrap()), false);
        assert!(result.contains("non-regular file preserved"), "{result}");
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn pi_extension_resolves_pi_directory_and_relocated_install_path() {
        let home = std::path::Path::new("/home/build-host-1");
        assert_eq!(
            resolve_pi_dir(home, "~/profiles/work"),
            home.join("profiles/work")
        );
        let tmp = tempfile::tempdir().unwrap();
        let pi_dir = tmp.path().join("profiles/pi");
        let display = wire_pi_extension(tmp.path(), Some(pi_dir.to_str().unwrap()), false);
        let extension = pi_dir.join("extensions/thegn-agent-state.ts");
        assert!(display.contains("installed"));
        assert!(extension.is_file());
        assert!(
            wire_pi_extension(tmp.path(), Some(pi_dir.to_str().unwrap()), true).contains("removed")
        );
    }

    #[test]
    fn default_targets_include_installed_agents_without_config() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".claude")).unwrap();
        std::fs::create_dir_all(tmp.path().join(".codex")).unwrap();
        std::fs::create_dir_all(tmp.path().join(".pi/agent")).unwrap();
        let kinds: Vec<&str> = default_targets(&Config::default(), tmp.path(), &no_env)
            .iter()
            .map(|a| a.kind)
            .collect();
        assert!(kinds.contains(&"claude"), "{kinds:?}");
        assert!(kinds.contains(&"codex"), "{kinds:?}");
        assert!(kinds.contains(&"pi"), "{kinds:?}");
        assert!(!kinds.contains(&"cursor"), "{kinds:?}");
    }

    #[test]
    fn pi_detection_uses_the_relocated_agent_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let relocated = tmp.path().join("pi-profile");
        std::fs::create_dir_all(&relocated).unwrap();
        let env = |key: &str| {
            (key == "PI_CODING_AGENT_DIR").then(|| relocated.to_string_lossy().into_owned())
        };

        assert!(detected(adapter("pi").unwrap(), &home, &env));
        assert_eq!(
            settings_path(adapter("pi").unwrap(), &home, &env),
            relocated.join("mcp.json")
        );
    }

    #[test]
    fn pi_json_wire_is_idempotent_reversible_and_keeps_user_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("mcp.json");
        let user = r#"{"mcpServers":{"git":{"command":"git-mcp"}}}"#;
        std::fs::write(&path, user).unwrap();
        let pi = adapter("pi").unwrap();

        let first = wire_file(pi, &path, "/bin/thegn", false).unwrap();
        assert_eq!(
            first,
            vec![
                ("thegn", WireOutcome::Added),
                ("thegn-serve", WireOutcome::Added)
            ]
        );
        let wired = std::fs::read_to_string(&path).unwrap();
        assert!(wired.contains("git-mcp"));
        let wired_bytes = std::fs::read(&path).unwrap();
        let second = wire_file(pi, &path, "/bin/thegn", false).unwrap();
        assert_eq!(second[0].1, WireOutcome::Unchanged);
        assert_eq!(second[1].1, WireOutcome::Unchanged);
        assert_eq!(std::fs::read(&path).unwrap(), wired_bytes);
        let parsed: Value = serde_json::from_slice(&wired_bytes).unwrap();
        assert!(parsed["mcpServers"].get("thegn").is_some());
        assert!(parsed["mcpServers"].get("thegn-serve").is_some());
        wire_file(pi, &path, "/bin/thegn", true).unwrap();
        let removed: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(removed["mcpServers"]["git"]["command"], "git-mcp");
        assert!(removed["mcpServers"].get("thegn").is_none());
        assert!(removed["mcpServers"].get("thegn-serve").is_none());
    }

    #[test]
    fn pi_user_owned_thegn_entry_is_never_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("mcp.json");
        let user = r#"{"mcpServers":{"thegn":{"command":"mine"}}}"#;
        std::fs::write(&path, user).unwrap();
        let pi = adapter("pi").unwrap();
        assert!(wire_file(pi, &path, "/bin/thegn", false).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), user);
    }

    #[test]
    fn pi_wire_creates_missing_file_and_refuses_existing_whitespace_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("mcp.json");
        let pi = adapter("pi").unwrap();
        let created = wire_file(pi, &path, "/bin/thegn", false).unwrap();
        assert_eq!(created[0].1, WireOutcome::Added);
        assert_eq!(created[1].1, WireOutcome::Added);

        for invalid in [&b""[..], &b" \n\t"[..]] {
            std::fs::write(&path, invalid).unwrap();
            assert!(wire_file(pi, &path, "/bin/thegn", false).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), invalid);
        }
    }

    #[test]
    fn pi_override_file_is_used_for_wire_and_remove() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let relocated = tmp.path().join("pi-profile");
        let pi = adapter("pi").unwrap();
        let env = |key: &str| {
            (key == "PI_CODING_AGENT_DIR").then(|| relocated.to_string_lossy().into_owned())
        };
        let path = settings_path(pi, &home, &env);

        wire_file(pi, &path, "/bin/thegn", false).unwrap();
        assert!(path.is_file());
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains("thegn-serve"));
        wire_file(pi, &path, "/bin/thegn", true).unwrap();
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("thegn-serve")
        );
        assert!(!home.join(".pi/agent/mcp.json").exists());
    }

    #[test]
    fn pi_normalized_name_collision_preserves_user_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("mcp.json");
        let user = r#"{"mcpServers":{"thegn_serve":{"command":"mine"}}}"#;
        std::fs::write(&path, user).unwrap();

        assert!(wire_file(adapter("pi").unwrap(), &path, "/bin/thegn", false).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), user);
    }

    #[test]
    fn claude_json_wire_is_idempotent_reversible_and_keeps_user_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".claude.json");
        let user = r#"{"theme":"dark","mcpServers":{"git":{"command":"git-mcp"}}}"#;
        std::fs::write(&path, user).unwrap();
        let claude = adapter("claude").unwrap();

        let first = wire_file(claude, &path, "/bin/thegn", false).unwrap();
        assert_eq!(
            first,
            vec![
                ("thegn", WireOutcome::Added),
                ("thegn-serve", WireOutcome::Added)
            ]
        );
        let wired: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(wired["theme"], "dark");
        assert_eq!(wired["mcpServers"]["git"]["command"], "git-mcp");
        assert_eq!(
            wired["mcpServers"]["thegn"]["args"],
            json!(["mcp", "proxy"])
        );
        assert_eq!(
            wired["mcpServers"]["thegn-serve"]["args"],
            json!(["mcp", "serve"])
        );
        assert!(wired["mcpServers"]["thegn-serve"].get("env").is_none());

        let before = std::fs::read_to_string(&path).unwrap();
        let again = wire_file(claude, &path, "/bin/thegn", false).unwrap();
        assert!(again.iter().all(|(_, o)| *o == WireOutcome::Unchanged));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);

        let removed = wire_file(claude, &path, "/bin/thegn", true).unwrap();
        assert!(removed.iter().all(|(_, o)| *o == WireOutcome::Removed));
        let back: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let original: Value = serde_json::from_str(user).unwrap();
        assert_eq!(back, original);
    }

    #[test]
    fn foreign_entry_refuses_the_whole_file_without_writing() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".claude.json");
        let user = r#"{"mcpServers":{"thegn-serve":{"command":"mine"}}}"#;
        std::fs::write(&path, user).unwrap();
        let err = wire_file(adapter("claude").unwrap(), &path, "/bin/thegn", false).unwrap_err();
        assert!(err.to_string().contains("refusing to overwrite"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), user);
    }

    #[test]
    fn unparseable_settings_are_refused_not_clobbered() {
        let tmp = tempfile::tempdir().unwrap();
        let json_path = tmp.path().join(".claude.json");
        std::fs::write(&json_path, "{ not json").unwrap();
        assert!(wire_file(adapter("claude").unwrap(), &json_path, "t", false).is_err());
        assert_eq!(std::fs::read_to_string(&json_path).unwrap(), "{ not json");

        let toml_path = tmp.path().join("config.toml");
        std::fs::write(&toml_path, "model = [").unwrap();
        assert!(wire_file(adapter("codex").unwrap(), &toml_path, "t", false).is_err());
        assert_eq!(std::fs::read_to_string(&toml_path).unwrap(), "model = [");
    }

    #[test]
    fn codex_toml_wire_round_trips_and_remove_on_absent_file_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".codex/config.toml");
        let codex = adapter("codex").unwrap();

        let none = wire_file(codex, &path, "/bin/thegn", true).unwrap();
        assert!(none.iter().all(|(_, o)| *o == WireOutcome::NothingToRemove));
        assert!(!path.exists(), "remove must not create the file");

        let added = wire_file(codex, &path, "/bin/thegn", false).unwrap();
        assert!(added.iter().all(|(_, o)| *o == WireOutcome::Added));
        let text = std::fs::read_to_string(&path).unwrap();
        let parsed: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(
            parsed["mcp_servers"]["thegn"]["command"].as_str(),
            Some("/bin/thegn")
        );
        assert_eq!(
            parsed["mcp_servers"]["thegn-serve"]["args"][1].as_str(),
            Some("serve")
        );

        let again = wire_file(codex, &path, "/bin/thegn", false).unwrap();
        assert!(again.iter().all(|(_, o)| *o == WireOutcome::Unchanged));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn claude_hooks_round_trip_on_disk_and_remove_on_absent_file_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".claude/settings.json");
        let claude = adapter("claude").unwrap();
        assert_eq!(
            wire_hooks_file(claude, &path, "/bin/thegn", true).unwrap(),
            WireOutcome::NothingToRemove
        );
        assert!(!path.exists());
        assert_eq!(
            wire_hooks_file(claude, &path, "/bin/thegn", false).unwrap(),
            WireOutcome::Added
        );
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(
            v["hooks"]["Stop"][0]["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .contains("agent hook claude stop")
        );
        let before = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            wire_hooks_file(claude, &path, "/bin/thegn", false).unwrap(),
            WireOutcome::Unchanged
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        assert_eq!(
            wire_hooks_file(claude, &path, "/bin/thegn", true).unwrap(),
            WireOutcome::Removed
        );
        let back: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(back, json!({}));
    }

    #[test]
    fn codex_notify_shares_config_toml_with_the_mcp_tables_and_refuses_foreign() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let codex = adapter("codex").unwrap();
        wire_file(codex, &path, "/bin/thegn", false).unwrap();
        assert_eq!(
            wire_hooks_file(codex, &path, "/bin/thegn", false).unwrap(),
            WireOutcome::Added
        );
        let parsed: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed["notify"][2].as_str(), Some("hook"));
        assert_eq!(
            parsed["mcp_servers"]["thegn"]["command"].as_str(),
            Some("/bin/thegn")
        );
        wire_hooks_file(codex, &path, "/bin/thegn", true).unwrap();
        wire_file(codex, &path, "/bin/thegn", true).unwrap();

        let theirs = tmp.path().join("theirs.toml");
        std::fs::write(&theirs, "notify = [\"mine\"]\n").unwrap();
        assert!(wire_hooks_file(codex, &theirs, "/bin/thegn", false).is_err());
        assert_eq!(
            std::fs::read_to_string(&theirs).unwrap(),
            "notify = [\"mine\"]\n"
        );
    }

    #[test]
    fn unwired_detection_flips_once_wired() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".claude")).unwrap();
        let claude = adapter("claude").unwrap();
        assert!(!is_wired(claude, tmp.path(), &no_env, "/bin/thegn"));
        let lines = wire_target(claude, tmp.path(), &no_env, "/bin/thegn", false);
        assert!(
            lines.iter().any(|l| l.starts_with("claude hooks: added")),
            "{lines:?}"
        );
        assert!(is_wired(claude, tmp.path(), &no_env, "/bin/thegn"));
        wire_target(claude, tmp.path(), &no_env, "/bin/thegn", true);
        assert!(!is_wired(claude, tmp.path(), &no_env, "/bin/thegn"));
    }

    #[test]
    fn unwired_detection_only_lists_installed_hook_capable_agents() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".cursor")).unwrap();
        assert!(
            unwired_detected_in(tmp.path(), &no_env, "/bin/thegn").is_empty(),
            "an installed non-hook agent is never offered"
        );
        std::fs::create_dir_all(tmp.path().join(".claude")).unwrap();
        assert_eq!(
            unwired_detected_in(tmp.path(), &no_env, "/bin/thegn"),
            vec!["claude".to_string()]
        );
    }

    #[test]
    fn unwired_detection_checks_only_hook_capable_adapters_once() {
        let tmp = tempfile::tempdir().unwrap();
        let counts = std::cell::RefCell::new(std::collections::HashMap::<String, usize>::new());
        {
            let env = |key: &str| -> Option<String> {
                *counts.borrow_mut().entry(key.to_owned()).or_insert(0) += 1;
                None
            };
            assert!(unwired_detected_in(tmp.path(), &env, "/bin/thegn").is_empty());
        }
        let counts = counts.into_inner();
        assert_eq!(counts.get("CODEX_HOME").copied(), Some(1), "{counts:?}");
        assert_eq!(
            counts.get("HERMES_HOME").copied().unwrap_or(0),
            0,
            "{counts:?}"
        );
        assert_eq!(
            counts.get("PI_CODING_AGENT_DIR").copied().unwrap_or(0),
            0,
            "{counts:?}"
        );

        let mut seen = Vec::new();
        let offered = unwired_detected_in_with(tmp.path(), &no_env, "/bin/thegn", |a| {
            seen.push(a.kind);
            true
        });
        assert_eq!(seen, vec!["claude", "codex"]);
        assert_eq!(offered, vec!["claude".to_string(), "codex".to_string()]);
    }

    #[test]
    fn unparseable_hooks_file_counts_as_wired_so_the_tour_does_not_offer_a_failing_wire() {
        let tmp = tempfile::tempdir().unwrap();
        let claude = adapter("claude").unwrap();
        // MCP entries wired; the hooks file is not JSON, so wiring would refuse it.
        wire_file(
            claude,
            &tmp.path().join(".claude.json"),
            "/bin/thegn",
            false,
        )
        .unwrap();
        let hooks = tmp.path().join(".claude/settings.json");
        std::fs::create_dir_all(hooks.parent().unwrap()).unwrap();
        std::fs::write(&hooks, "{ not json").unwrap();
        assert!(wire_hooks_file(claude, &hooks, "/bin/thegn", false).is_err());
        assert!(is_wired(claude, tmp.path(), &no_env, "/bin/thegn"));

        let codex = adapter("codex").unwrap();
        let codex_home = tmp.path().join("codex-home");
        std::fs::create_dir_all(&codex_home).unwrap();
        std::fs::write(codex_home.join("config.toml"), "model = [").unwrap();
        let env = |k: &str| (k == "CODEX_HOME").then(|| codex_home.display().to_string());
        assert!(is_wired(codex, tmp.path(), &env, "/bin/thegn"));
    }

    #[test]
    fn invalid_utf8_hooks_file_is_not_offered_but_missing_file_is() {
        let tmp = tempfile::tempdir().unwrap();
        let claude = adapter("claude").unwrap();
        wire_file(
            claude,
            &tmp.path().join(".claude.json"),
            "/bin/thegn",
            false,
        )
        .unwrap();
        assert!(
            !is_wired(claude, tmp.path(), &no_env, "/bin/thegn"),
            "a missing settings file is eligible for wiring"
        );

        let hooks = tmp.path().join(".claude/settings.json");
        std::fs::create_dir_all(hooks.parent().unwrap()).unwrap();
        std::fs::write(&hooks, b"{\xff\xfe}").unwrap();
        assert!(wire_hooks_file(claude, &hooks, "/bin/thegn", false).is_err());
        assert!(
            is_wired(claude, tmp.path(), &no_env, "/bin/thegn"),
            "an unreadable settings file must not be offered for wiring"
        );
    }

    #[test]
    fn preset_append_refuses_an_unreadable_config_instead_of_replacing_it() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        // Not UTF-8: `read_to_string` fails with InvalidData, not NotFound.
        let original: &[u8] = b"[ui]\ntitle = \"\xff\xfe\"\n";
        std::fs::write(&path, original).unwrap();
        let preset = &thegn_core::mcp::presets::PRESETS[0];
        let err = append_preset_to_config(&path, preset).unwrap_err();
        assert!(err.to_string().contains("cannot read"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), original);

        // A missing file is still created with just the preset.
        let fresh = tmp.path().join("new/config.toml");
        append_preset_to_config(&fresh, preset).unwrap();
        assert!(
            std::fs::read_to_string(&fresh)
                .unwrap()
                .contains(preset.toml)
        );
    }

    #[test]
    fn hermes_home_relocates_and_is_detected() {
        let home = std::path::Path::new("/home/u");
        let hermes = adapter("hermes").unwrap();
        assert_eq!(
            settings_path(hermes, home, &no_env),
            PathBuf::from("/home/u/.hermes/config.yaml")
        );
        let relocated = |k: &str| (k == "HERMES_HOME").then(|| "/srv/hermes".to_string());
        assert_eq!(
            settings_path(hermes, home, &relocated),
            PathBuf::from("/srv/hermes/config.yaml")
        );
        let tmp = tempfile::tempdir().unwrap();
        assert!(!detected(hermes, tmp.path(), &no_env));
        std::fs::create_dir_all(tmp.path().join(".hermes")).unwrap();
        assert!(detected(hermes, tmp.path(), &no_env));
        let kinds: Vec<&str> = default_targets(&Config::default(), tmp.path(), &no_env)
            .iter()
            .map(|a| a.kind)
            .collect();
        assert_eq!(kinds, vec!["hermes"]);
    }

    #[test]
    fn hermes_yaml_wire_is_idempotent_reversible_and_keeps_user_text() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".hermes/config.yaml");
        let hermes = adapter("hermes").unwrap();

        let none = wire_file(hermes, &path, "/bin/thegn", true).unwrap();
        assert!(none.iter().all(|(_, o)| *o == WireOutcome::NothingToRemove));
        assert!(!path.exists(), "remove must not create the file");

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let user = "# my hermes\nmodel: nous-hermes\nmcp_servers:\n  git:\n    command: git-mcp\n";
        std::fs::write(&path, user).unwrap();
        let added = wire_file(hermes, &path, "/bin/thegn", false).unwrap();
        assert_eq!(
            added,
            vec![
                ("thegn", WireOutcome::Added),
                ("thegn-serve", WireOutcome::Added)
            ]
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.starts_with("# my hermes\nmodel: nous-hermes\n"),
            "{text}"
        );
        assert!(text.contains("  git:\n    command: git-mcp\n"), "{text}");
        assert!(text.contains("command: \"/bin/thegn\""), "{text}");

        let again = wire_file(hermes, &path, "/bin/thegn", false).unwrap();
        assert!(again.iter().all(|(_, o)| *o == WireOutcome::Unchanged));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);

        let removed = wire_file(hermes, &path, "/bin/thegn", true).unwrap();
        assert!(removed.iter().all(|(_, o)| *o == WireOutcome::Removed));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), user);
    }

    #[test]
    fn hermes_foreign_entry_is_refused_without_writing() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.yaml");
        let user = "mcp_servers:\n  thegn-serve:\n    command: mine\n";
        std::fs::write(&path, user).unwrap();
        let hermes = adapter("hermes").unwrap();
        assert!(wire_file(hermes, &path, "/bin/thegn", false).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), user);
    }

    #[test]
    fn status_json_reports_dropped_tool_counts() {
        let report = crate::mcp_proxy::hub::UpstreamReport {
            name: "a".into(),
            scope: "global".into(),
            partition_key: Some("global".into()),
            running: true,
            breaker: "closed".into(),
            health_age_ms: None,
            exposed: vec!["ok".into()],
            hidden: vec!["hidden".into()],
            invalid: 2,
            collisions: 1,
            withheld_reason: None,
            error: None,
        };
        let row = upstream_status_json(&report);
        assert_eq!(row["exposed_tools"], 1);
        assert_eq!(row["hidden_tools"], 1);
        assert_eq!(row["invalid_tools"], 2);
        assert_eq!(row["collision_tools"], 1);
    }
}
