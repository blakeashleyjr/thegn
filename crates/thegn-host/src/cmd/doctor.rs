//! `thegn doctor` — report the detected terminal capabilities and the
//! feature degradation that follows from them. The manual test surface for the
//! whole terminal-compatibility layer: it shows the raw environment, what
//! `thegn_core::termcaps::detect` makes of it, the effective `[theme]` modes,
//! and the final resolved capabilities (after config overrides) — so you can
//! confirm what a given terminal gets without launching the compositor.

use anyhow::Result;
use clap::Subcommand;
use std::path::PathBuf;
use thegn_core::capabilities::{Capabilities, IsolationClass};
use thegn_core::config::{
    Config, EnvProviderKind, FileAccess, IsolationFloor, SandboxBackend, SandboxGitMode,
    SandboxProfile,
};

use thegn_core::db::Db;
use thegn_core::hooks::HookEvent;
use thegn_core::managed_tool::{ManagedTool, Resolution};
use thegn_core::outln;
use thegn_core::placement::{Placement, RuntimeProbe};
use thegn_core::sandbox::Backend;
use thegn_core::seam::Kind as _;
use thegn_core::store::HostStore;
use thegn_core::tailnet::IdentityDetail;
use thegn_core::termcaps::{ColorDepth, TermCaps, TermEnv, UnicodeLevel};
use thegn_svc::worker::doctor::DoctorRow;

use super::config_health::ConfigHealth;

/// Sub-verbs of `thegn doctor`. `bundle` lives here (not under `thegn debug`).
#[derive(Subcommand, Clone)]
pub enum Action {
    /// Write a redacted debug support bundle (doctor JSON, redacted config,
    /// bounded log tails, crash reports) as one tar.gz, printing a manifest.
    Bundle {
        #[command(flatten)]
        args: crate::cmd::bundle::BundleArgs,
    },
}

fn color_str(d: ColorDepth) -> &'static str {
    match d {
        ColorDepth::Truecolor => "truecolor (24-bit)",
        ColorDepth::Ansi256 => "256-color",
        ColorDepth::Ansi16 => "16-color",
        ColorDepth::None => "monochrome (no color)",
    }
}

fn unicode_str(l: UnicodeLevel) -> &'static str {
    match l {
        UnicodeLevel::Full => "full (Unicode + wide glyphs)",
        UnicodeLevel::Basic => "basic (Unicode BMP)",
        UnicodeLevel::Ascii => "ascii (7-bit fallback)",
    }
}

fn yn(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

/// How the outer terminal answered the startup keyboard probe, as the
/// `keyboard` row of `Resolved capabilities`.
///
/// `None` (no probe, or a terminal that stayed silent) is reported as *unknown*
/// and never as broken — thegn assumes the chords work unless the terminal said
/// otherwise. See THE-70.
fn keyboard_str(ctrl_digits: Option<bool>) -> &'static str {
    match ctrl_digits {
        Some(true) => "modifyOtherKeys=2 (Ctrl+<digit> chords OK)",
        Some(false) => "not reported (Ctrl+1..9 / Ctrl+Alt+1..9 cannot reach thegn)",
        None => "unknown (no probe — assuming supported)",
    }
}

/// The actionable remedy printed under a broken `keyboard` row. `in_tmux`
/// selects the multiplexer fix, which is by far the most common cause (tmux
/// swallows `CSI > 4 ; 2 m` unless extended keys are enabled).
fn keyboard_remedy(in_tmux: bool) -> Vec<&'static str> {
    let mut out = Vec::new();
    if in_tmux {
        out.push("inside tmux: set -g extended-keys on");
        out.push("  (tmux 3.4+ also: set -as terminal-features '*:extkeys')");
    } else {
        out.push("use a terminal supporting xterm modifyOtherKeys level 2,");
        out.push("  or rebind in [keybinds]: summon-project-1 … -9 and");
        out.push("  summon-pin-1 … -9, e.g. summon-project-1 = \"Ctrl Alt q\"");
    }
    out
}

#[derive(Clone, Copy)]
enum CopyTerminal {
    Ghostty,
    Kitty,
    WezTerm,
}

fn copy_terminal(name: &str) -> Option<CopyTerminal> {
    let name = name.to_ascii_lowercase();
    if name.contains("ghostty") {
        Some(CopyTerminal::Ghostty)
    } else if name.contains("kitty") {
        Some(CopyTerminal::Kitty)
    } else if name.contains("wezterm") {
        Some(CopyTerminal::WezTerm)
    } else {
        None
    }
}

fn copy_binding_status(terminal: CopyTerminal) -> &'static str {
    let text = std::fs::read_to_string(terminal_config_path(terminal)).unwrap_or_default();
    match terminal {
        CopyTerminal::Ghostty if ghostty_has_performable_copy_rebind(&text) => {
            "performable copy binding found"
        }
        CopyTerminal::Ghostty => "default binding may consume the key; add performable: rebind",
        CopyTerminal::Kitty if kitty_has_copy_or_noop(&text) => "copy_or_noop binding found",
        CopyTerminal::Kitty => "copy binding not confirmed; use copy_or_noop",
        CopyTerminal::WezTerm if wezterm_has_safe_copy_rebind(&text) => {
            "conditional copy binding found"
        }
        CopyTerminal::WezTerm => {
            "copy binding not confirmed; use a selection test and SendKey fallback"
        }
    }
}

fn ghostty_has_performable_copy_rebind(config: &str) -> bool {
    config.lines().any(|line| {
        let line = line.trim();
        !line.starts_with('#')
            && line.starts_with("keybind = performable:ctrl+shift+c=copy_to_clipboard")
    })
}

fn kitty_has_copy_or_noop(config: &str) -> bool {
    config.lines().any(|line| {
        let line = line.trim();
        !line.starts_with('#') && line.starts_with("map ctrl+shift+c copy_or_noop")
    })
}

fn wezterm_has_safe_copy_rebind(config: &str) -> bool {
    config.contains("key = 'c'")
        && config.contains("mods = 'CTRL|SHIFT'")
        && config.contains("action_callback")
        && config.contains("CopyTo('Clipboard')")
        && config.contains("get_selection_text_for_pane")
        && config.contains("SendKey")
}

const WEZTERM_REPAIR: &str = concat!(
    "-- thegn: copy selection, or pass Ctrl+Shift+C through when empty\n",
    "config.keys = config.keys or {}\n",
    "table.insert(config.keys, {\n",
    "  key = 'c', mods = 'CTRL|SHIFT',\n",
    "  action = wezterm.action_callback(function(window, pane)\n",
    "    local selection = window:get_selection_text_for_pane(pane)\n",
    "    if selection and selection ~= '' then\n",
    "      window:perform_action(wezterm.action.CopyTo('Clipboard'), pane)\n",
    "    else\n",
    "      window:perform_action(wezterm.action.SendKey({ key = 'c', mods = 'CTRL|SHIFT' }), pane)\n",
    "    end\n",
    "  end),\n",
    "})\n",
    "config.bypass_mouse_reporting_modifiers = 'ALT'\n",
);

fn terminal_mouse_guidance(terminal: CopyTerminal) -> &'static [&'static str] {
    match terminal {
        CopyTerminal::Ghostty => &["Shift drag is passed through by XTSHIFTESCAPE."],
        CopyTerminal::Kitty => {
            &["remove kitty's grabbed Shift+left press mapping: mouse_map shift+left press grabbed"]
        }
        CopyTerminal::WezTerm => {
            &["set bypass_mouse_reporting_modifiers = 'ALT' so Shift drag reaches the host"]
        }
    }
}

fn terminal_config_path(terminal: CopyTerminal) -> std::path::PathBuf {
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    match terminal {
        CopyTerminal::Ghostty => config.join("ghostty/config"),
        CopyTerminal::Kitty => config.join("kitty/kitty.conf"),
        CopyTerminal::WezTerm => {
            let xdg = config.join("wezterm/wezterm.lua");
            if xdg.exists() {
                xdg
            } else {
                home.join(".wezterm.lua")
            }
        }
    }
}

fn fix_terminal_copy_binding(probe: Option<&thegn_core::termcaps::ProbeResult>) -> Result<()> {
    let Some(terminal) = probe
        .and_then(|probe| probe.terminal_name.as_deref())
        .and_then(copy_terminal)
    else {
        anyhow::bail!("terminal probe did not identify Ghostty, kitty, or WezTerm");
    };
    let path = terminal_config_path(terminal);
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let (already_fixed, remedy) = match terminal {
        CopyTerminal::Ghostty => (
            ghostty_has_performable_copy_rebind(&existing),
            "keybind = performable:ctrl+shift+c=copy_to_clipboard\n",
        ),
        CopyTerminal::Kitty => (
            kitty_has_copy_or_noop(&existing)
                && existing.contains("mouse_map shift+left press grabbed"),
            "map ctrl+shift+c copy_or_noop\nmouse_map shift+left press grabbed\n",
        ),
        CopyTerminal::WezTerm => (wezterm_has_safe_copy_rebind(&existing), WEZTERM_REPAIR),
    };
    if already_fixed {
        outln!(
            "terminal copy binding already appears configured in {}",
            path.display()
        );
        return Ok(());
    }
    outln!("Terminal repair for {}:\n{}", path.display(), remedy);
    if !super::confirm("Append this terminal configuration repair?") {
        outln!("terminal repair cancelled");
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if matches!(terminal, CopyTerminal::WezTerm) {
        if !existing.trim().is_empty()
            && (!existing.contains("local config") || !existing.contains("local wezterm"))
        {
            anyhow::bail!(
                "WezTerm config does not expose the expected local config and wezterm values; add the shown binding manually"
            );
        }
        let template = if existing.trim().is_empty() {
            "local wezterm = require 'wezterm'\nlocal config = {}\n"
        } else {
            ""
        };
        let suffix = if existing.trim().is_empty() {
            "return config\n"
        } else {
            ""
        };
        let insertion = existing.rfind("return config").unwrap_or(existing.len());
        let updated = format!(
            "{}{}{}{}{}",
            template,
            &existing[..insertion],
            remedy,
            &existing[insertion..],
            suffix,
        );
        std::fs::write(&path, updated)?;
        outln!("inserted terminal repair in {}", path.display());
        return Ok(());
    }
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    if !existing.is_empty() && !existing.ends_with('\n') {
        file.write_all(b"\n")?;
    }
    file.write_all(remedy.as_bytes())?;
    outln!("appended terminal repair to {}", path.display());
    Ok(())
}

/// The honest boundary class a named backend resolves to at `Local` placement,
/// under the configured OCI runtime (`runsc`/`krun` raise it only for engines
/// that accept `--runtime`).
fn isolation_of(backend_name: &str, oci_runtime: Option<&str>) -> Option<IsolationClass> {
    isolation_of_on(
        backend_name,
        oci_runtime,
        thegn_core::sandbox_backend::host_os(),
    )
}

/// `isolation_of` with the OS explicit, so the reported class can be tested
/// for every platform from one machine. A local OCI container on macOS runs in
/// a VM, so it reports `guest-kernel` there and `shared-kernel` on Linux.
fn isolation_of_on(
    backend_name: &str,
    oci_runtime: Option<&str>,
    os: thegn_core::sandbox_backend::HostOs,
) -> Option<IsolationClass> {
    let backend = Backend::parse(backend_name)?;
    Some(
        Capabilities::from_parts_on(
            backend,
            &Placement::Local,
            thegn_core::config::Network::Nat,
            false,
            oci_runtime,
            os,
        )
        .isolation,
    )
}

/// The configured `[sandbox] oci_runtime`, or `None` when unset (daemon default).
fn cfg_oci_runtime(cfg: &Config) -> Option<&str> {
    (!cfg.sandbox.oci_runtime.trim().is_empty()).then_some(cfg.sandbox.oci_runtime.as_str())
}

/// A `" (…)"` availability suffix for the configured OCI runtime: whether its
/// binary (and read-write access to `/dev/kvm`, for libkrun) works on THIS host,
/// so the user learns a strong runtime would silently fall back before they rely
/// on it. OCI engines without a `--runtime` flag never use the value, so probe
/// nothing and say it is ignored — the same predicate `Capabilities` derives
/// from. `None` (an `auto` chain) still probes: each chain row below states
/// which engines ignore the runtime.
fn oci_runtime_status(backend: Option<Backend>, rt: &str) -> String {
    if let Some(backend) = backend
        && backend.is_oci()
        && !backend.accepts_runtime_flag()
    {
        return format!(" (ignored: {} has no --runtime)", backend.label());
    }
    oci_runtime_status_with(
        rt,
        &|binary| thegn_core::util::which_path(binary).is_some(),
        &thegn_core::util::kvm_accessible,
    )
}

/// `oci_runtime_status` with both probes injected, so the reported suffix is
/// testable without a `/dev/kvm` node or a runtime binary on the runner.
fn oci_runtime_status_with(
    rt: &str,
    binary_probe: &dyn Fn(&str) -> bool,
    kvm_probe: &dyn Fn() -> bool,
) -> String {
    use thegn_core::sandbox_runtime::{RuntimeDecision, decide, runtime_req};
    let Some(req) = runtime_req(rt.trim()) else {
        return String::new(); // runc/crun/unknown: no extra requirement to report.
    };
    let binary_present = binary_probe(req.binary);
    let kvm_present = kvm_probe();
    match decide(Some(rt), binary_present, kvm_present) {
        RuntimeDecision::Keep => " (available)".to_string(),
        RuntimeDecision::Degrade(reason) => format!(" (unavailable — {reason})"),
    }
}

/// A one-line summary of the OS-isolation knobs a hardening preset imposes.
fn profile_policy(p: SandboxProfile) -> String {
    let mut parts = Vec::new();
    if p.forces_no_network() {
        parts.push("network=none".to_string());
    }
    if p.read_only_root() {
        parts.push("read-only root".to_string());
    }
    if p.no_new_privileges() {
        parts.push("no-new-privs".to_string());
    }
    if let Some(n) = p.pids_limit() {
        parts.push(format!("pids\u{2264}{n}"));
    }
    parts.push(if p.drop_capabilities().iter().any(|c| c == "ALL") {
        "caps: drop ALL".to_string()
    } else {
        "caps: runtime default".to_string()
    });
    parts.join(", ")
}

/// The candidate backends doctor reports for the human shell — the concrete
/// configured backend, or the `backend_chain` when `backend = auto`.
fn shell_chain(cfg: &Config) -> Vec<String> {
    if Backend::from_config(cfg.sandbox.backend).is_some() {
        vec![cfg.sandbox.backend.as_str().to_string()]
    } else {
        cfg.sandbox.backend_chain.clone()
    }
}

fn sandbox_json(cfg: &Config) -> serde_json::Value {
    let report = local_backend_report(cfg);
    let (backend, actual) = effective_first_ready(cfg, &report);
    let mut value = sandbox_json_with(cfg, backend, actual);
    value["local_agents"] = super::doctor_local_agents::inspect(cfg, backend).json();
    value["git_metadata"] =
        git_metadata_json(&git_metadata_for_config(cfg, backend), cfg.sandbox.git.mode);
    value
}

fn sandbox_json_with(cfg: &Config, backend: Backend, actual: IsolationClass) -> serde_json::Value {
    let chain: Vec<serde_json::Value> = shell_chain(cfg)
        .iter()
        .map(|name| {
            serde_json::json!({
                "backend": name,
                "isolation": isolation_of(name, cfg_oci_runtime(cfg)).map(|c| c.as_str()),
            })
        })
        .collect();
    serde_json::json!({
        "active_escape_hatches": active_escape_hatches(cfg),
        "enabled": cfg.sandbox.enabled,
        "backend": cfg.sandbox.backend.as_str(),
        "selected_backend": backend.label(),
        "candidates": chain,
        "network": cfg.sandbox.network.as_str(),
        "shell_profile": {
            "name": cfg.sandbox.profile.as_str(),
            "policy": profile_policy(cfg.sandbox.profile),
        },
        "limits": limits_json(cfg),
        "isolation_floor": thegn_core::sandbox_floor::floor_in_force(&cfg.sandbox, false).as_str(),
        "isolation_floor_source": if cfg.sandbox.isolation_floor.is_some() {
            "configured"
        } else {
            "default"
        },
        "on_floor_miss": thegn_core::sandbox_floor::miss_policy_in_force(&cfg.sandbox).as_str(),
        "containment": thegn_core::sandbox_floor::containment_summary(
            cfg.sandbox.enabled,
            actual,
        )
        .as_str(),
        "file_access_enforced": thegn_core::sandbox_floor::file_access_enforced(
            backend,
            cfg.sandbox.file_access,
        ),
        "enforcement_matrix": enforcement_matrix_json(),
        "home": home_json(cfg),
        "network_rules": network_rules_line(&cfg.sandbox, backend),
        "admission_routes": crate::sandbox_admission::routes_json(),
        "isolation": isolation_json(&thegn_core::sandbox_floor::isolation_report(
            &cfg.sandbox,
            backend,
            actual,
            actual,
        )),
    })
}

/// Serialize the shared isolation model without changing the legacy doctor keys.
fn isolation_json(report: &thegn_core::sandbox_floor::IsolationReport) -> serde_json::Value {
    serde_json::json!({
        "requested": {
            "profile": report.requested.profile.as_str(),
            "network": report.requested.network.as_str(),
            "isolation_floor": report.requested.floor.as_str(),
            "isolation_floor_source": if report.requested.floor_configured {
                "configured"
            } else {
                "default"
            },
            "on_floor_miss": report.requested.on_floor_miss.as_str(),
            "file_access": thegn_core::sandbox_floor::file_access_str(report.requested.file_access),
        },
        "resolved": {
            "backend": report.resolved.backend.label(),
            "class": report.resolved.class.as_str(),
            "network": report.requested.network.resolved().as_str(),
        },
        "enforced": {
            "floor": report.enforced.floor.as_str(),
            "containment": report.enforced.containment.as_str(),
            "file_access": report.enforced.file_access,
            "network": enforced_network_label(
                report.requested.network,
                report.resolved.backend,
                report.resolved.class,
            ),
        },
    })
}

fn enforced_network_label(
    requested: thegn_core::config::Network,
    backend: thegn_core::sandbox::Backend,
    class: thegn_core::capabilities::IsolationClass,
) -> &'static str {
    use thegn_core::config::Network;
    use thegn_core::sandbox::Backend;
    if class == thegn_core::capabilities::IsolationClass::ProviderManaged {
        return "provider-managed (unverified)";
    }
    match (backend, requested.resolved()) {
        (Backend::None, _) => "host",
        (Backend::Apple, Network::None | Network::Host) => "nat (requested mode unsupported)",
        (_, Network::Allowlist) => "none",
        (_, network) => network.as_str(),
    }
}

/// Token-level warning heuristic for harnesses that offer a full-access mode.
/// This does not interpret shell syntax; exact command tokens are used so a
/// mention in a prompt or a longer option name cannot trigger the warning.
fn has_full_access_token(command: &str) -> bool {
    command.split_whitespace().any(|token| {
        let token = token.trim_matches(['\'', '"']);
        let value = token
            .rsplit_once('=')
            .map(|(_, value)| value)
            .unwrap_or(token)
            .trim_matches(['\'', '"']);
        matches!(
            token,
            "--dangerously-skip-permissions"
                | "--dangerously-bypass-approvals-and-sandbox"
                | "--yolo"
                | "danger-full-access"
        ) || value == "danger-full-access"
    })
}

fn unsafe_full_access_stages(cfg: &Config, backend: Backend) -> Vec<(String, String)> {
    if cfg.sandbox.enabled && backend != Backend::None {
        return Vec::new();
    }
    cfg.pipeline
        .stages
        .iter()
        .filter_map(|stage| {
            let agent =
                thegn_core::agent_task::effective_agent(cfg, &stage.agent, Some(&stage.name))
                    .ok()?;
            let command = agent.interactive_command().ok()?;
            has_full_access_token(&command).then(|| (stage.name.clone(), agent.name.clone()))
        })
        .collect()
}

/// The backend the stage-worker rows judge containment against: the first
/// ready backend of the local shell chain, else [`Backend::None`].
fn stage_worker_backend(cfg: &Config) -> Backend {
    let report = thegn_core::sandbox_support::support_report(
        &shell_chain(cfg),
        &Placement::Local,
        cfg_oci_runtime(cfg),
    );
    thegn_core::sandbox_support::first_ready(&report)
        .map(|row| row.backend)
        .unwrap_or(Backend::None)
}

fn stage_worker_access_report(cfg: &Config) {
    let backend = stage_worker_backend(cfg);
    for (stage, agent) in unsafe_full_access_stages(cfg, backend) {
        outln!(
            "  UNSAFE        pipeline stage `{stage}` agent `{agent}` has a full-access command token while no containment is resolved (heuristic)"
        );
    }
    stage_worker_readiness_report(cfg);
}

fn stage_worker_readiness(
    sandbox_enabled: bool,
    backend: Backend,
    mounts: &[thegn_core::sandbox::Mount],
    worktree: &std::path::Path,
    git_common_dir: Option<&std::path::Path>,
    callback: (bool, bool),
    provider_home: (Option<&std::path::Path>, bool),
) -> thegn_core::sandbox_worker_ready::WorkerReadiness {
    use thegn_core::sandbox_worker_ready::{CallbackBinary, WorkerFacts, classify_worker};

    let (backend, mounts) = if sandbox_enabled {
        (backend, mounts)
    } else {
        (Backend::None, &[][..])
    };
    let facts = WorkerFacts {
        linux_host: callback.1,
        backend,
        mounts,
        worktree,
        git_common_dir,
        callback: if callback.0 {
            CallbackBinary::Present
        } else {
            CallbackBinary::Missing
        },
        provider_home: provider_home.0,
        provider_home_exists: provider_home.1,
    };
    classify_worker(&facts)
}

fn worker_readiness_line(
    readiness: thegn_core::sandbox_worker_ready::WorkerReadiness,
    backend: Backend,
) -> String {
    use thegn_core::sandbox_worker_ready::WorkerReadiness;

    match readiness {
        WorkerReadiness::Ready => format!(
            "  worker        ready         stage workers can write the worktree and git metadata under `{}` and reach the callback binary",
            backend.label()
        ),
        WorkerReadiness::UnsupportedPlatform | WorkerReadiness::UnsupportedBackend => format!(
            "  NOT PROVEN    stage worker containment is {}: this platform or backend is not supported here, which is not a pass",
            readiness.as_str()
        ),
        WorkerReadiness::ContainmentAbsent => format!(
            "  NOT READY     stage worker: {} \u{2014} no sandbox backend resolved; see Backend selection above",
            readiness.as_str()
        ),
        WorkerReadiness::CannotWriteWorktree => format!(
            "  NOT READY     stage worker: {} \u{2014} the worktree is not a writable mount",
            readiness.as_str()
        ),
        WorkerReadiness::CannotWriteGitMetadata => format!(
            "  NOT READY     stage worker: {} \u{2014} the git object store is not a writable mount (a branch outside the lane namespace gets a read-only .git)",
            readiness.as_str()
        ),
        WorkerReadiness::CallbackUnavailable => format!(
            "  NOT READY     stage worker: {} \u{2014} the thegn binary was replaced or removed since launch; restart thegn",
            readiness.as_str()
        ),
        WorkerReadiness::ProviderHomeUnavailable => format!(
            "  NOT READY     stage worker: {} \u{2014} the provider home is missing or not writable",
            readiness.as_str()
        ),
    }
}

fn stage_provider_homes(cfg: &Config) -> Vec<(String, std::path::PathBuf)> {
    let home_vars = thegn_core::account::providers()
        .iter()
        .map(|provider| provider.home_env)
        .filter(|env| !env.is_empty())
        .collect::<Vec<&str>>();
    let mut homes = Vec::new();

    for stage in &cfg.pipeline.stages {
        let Ok(effective) =
            thegn_core::agent_task::effective_agent(cfg, &stage.agent, Some(&stage.name))
        else {
            continue;
        };
        for home in thegn_core::sandbox_worker_ready::relocated_provider_homes(
            &effective.expanded_env(),
            &home_vars,
        ) {
            homes.push((stage.name.clone(), home));
        }
    }

    homes
}

fn provider_home_line(stage: &str, home: &std::path::Path) -> String {
    format!(
        "  NOT READY     stage worker: provider-home-unavailable — stage `{stage}` relocates its credential home to `{}`, which is missing or not a directory",
        home.display()
    )
}

fn refused_line(reason: &str) -> String {
    format!("  NOT READY     stage worker: sandbox-refused \u{2014} {reason}")
}

/// The decision behind the stage-worker readiness row, shared by the text
/// printer and the `--json` report so both state the same thing.
#[derive(Debug, Clone, PartialEq, Eq)]
enum StageWorkerStatus {
    NoStages,
    NotInWorktree,
    /// `[sandbox] on_missing = "fail"` refuses to launch here at all.
    Refused {
        reason: String,
    },
    Readiness {
        readiness: thegn_core::sandbox_worker_ready::WorkerReadiness,
        backend: Backend,
    },
    ProviderHome {
        stage: String,
        home: std::path::PathBuf,
        backend: Backend,
    },
}

fn stage_worker_status(cfg: &Config) -> StageWorkerStatus {
    if cfg.pipeline.stages.is_empty() {
        return StageWorkerStatus::NoStages;
    }
    let Some(worktree) = current_worktree_root() else {
        return StageWorkerStatus::NotInWorktree;
    };
    stage_worker_status_in(cfg, worktree)
}

fn stage_worker_status_in(cfg: &Config, worktree: std::path::PathBuf) -> StageWorkerStatus {
    let loc = thegn_core::remote::GitLoc::Local(worktree.clone());
    let name = worktree
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("stage-worker");
    // A refusal is reported as itself, not as absent containment.
    let spec = match thegn_core::sandbox::resolve(&cfg.sandbox, &loc, name) {
        Ok(spec) => spec,
        Err(error) => return StageWorkerStatus::Refused { reason: error.0 },
    };
    let git_common_dir = thegn_core::util::git_out_path(
        &worktree,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .ok();
    let callback_ok =
        thegn_core::util::self_exe_path().is_some() && !thegn_core::util::self_exe_is_stale();
    let linux_host = std::env::consts::OS == "linux";
    let backend = spec.as_ref().map_or(Backend::None, |s| s.backend);
    let mounts = spec.as_ref().map_or(&[][..], |s| &s.mounts[..]);
    let readiness = stage_worker_readiness(
        cfg.sandbox.enabled,
        backend,
        mounts,
        &worktree,
        git_common_dir.as_deref(),
        (callback_ok, linux_host),
        (None, true),
    );
    if !readiness.is_ready() {
        return StageWorkerStatus::Readiness { readiness, backend };
    }
    for (stage, home) in stage_provider_homes(cfg) {
        let carved = thegn_core::sandbox_worker_ready::with_provider_home_mount(mounts, &home);
        let readiness = stage_worker_readiness(
            cfg.sandbox.enabled,
            backend,
            &carved,
            &worktree,
            git_common_dir.as_deref(),
            (callback_ok, linux_host),
            (Some(&home), home.is_dir()),
        );
        if !readiness.is_ready() {
            return StageWorkerStatus::ProviderHome {
                stage,
                home,
                backend,
            };
        }
    }
    StageWorkerStatus::Readiness { readiness, backend }
}

fn stage_worker_readiness_report(cfg: &Config) {
    match stage_worker_status(cfg) {
        StageWorkerStatus::NoStages => {}
        StageWorkerStatus::NotInWorktree => {
            outln!("  worker        (not inside a git worktree; nothing to probe)");
        }
        StageWorkerStatus::Refused { reason } => {
            outln!("{}", refused_line(&reason));
        }
        StageWorkerStatus::Readiness { readiness, backend } => {
            outln!("{}", worker_readiness_line(readiness, backend));
        }
        StageWorkerStatus::ProviderHome { stage, home, .. } => {
            outln!("{}", provider_home_line(&stage, &home));
        }
    }
}

/// Pure JSON form of a `StageWorkerStatus`. `ready` is true only for a ready
/// worker; `proven` is false whenever containment could not be judged at all
/// (no stages, no worktree, unsupported platform or backend).
fn stage_worker_json_from(
    status: &StageWorkerStatus,
    unsafe_stages: &[(String, String)],
) -> serde_json::Value {
    use thegn_core::sandbox_worker_ready::WorkerReadiness;
    let (state, ready, proven, backend, provider_home) = match status {
        StageWorkerStatus::NoStages => ("no-stages", false, false, None, None),
        StageWorkerStatus::NotInWorktree => ("not-in-worktree", false, false, None, None),
        StageWorkerStatus::Refused { .. } => ("sandbox-refused", false, true, None, None),
        StageWorkerStatus::Readiness { readiness, backend } => (
            readiness.as_str(),
            *readiness == WorkerReadiness::Ready,
            !matches!(
                readiness,
                WorkerReadiness::UnsupportedPlatform | WorkerReadiness::UnsupportedBackend
            ),
            Some(backend.label()),
            None,
        ),
        StageWorkerStatus::ProviderHome {
            stage,
            home,
            backend,
        } => (
            WorkerReadiness::ProviderHomeUnavailable.as_str(),
            false,
            true,
            Some(backend.label()),
            Some(serde_json::json!({ "stage": stage, "path": home.display().to_string() })),
        ),
    };
    let reason = match status {
        StageWorkerStatus::Refused { reason } => Some(reason),
        _ => None,
    };
    serde_json::json!({
        "state": state,
        "reason": reason,
        "ready": ready,
        "proven": proven,
        "backend": backend,
        "provider_home": provider_home,
        "unsafe_full_access": unsafe_stages
            .iter()
            .map(|(stage, agent)| serde_json::json!({ "stage": stage, "agent": agent }))
            .collect::<Vec<_>>(),
    })
}

fn stage_worker_json(cfg: &Config) -> serde_json::Value {
    let backend = stage_worker_backend(cfg);
    stage_worker_json_from(
        &stage_worker_status(cfg),
        &unsafe_full_access_stages(cfg, backend),
    )
}

fn devcontainer_json(cfg: &Config) -> serde_json::Value {
    let Some(root) = current_repo_root() else {
        return serde_json::json!({
            "mode": cfg.sandbox.devcontainer.as_str(),
            "repo": null,
            "candidates": [],
            "selected": null,
        });
    };
    // Environment selection and devcontainer discovery are worktree-scoped,
    // not cwd-scoped.  In a linked worktree `root` is the common checkout's
    // root, while `--show-toplevel` is the worktree the user is diagnosing.
    let worktree = current_worktree_root().unwrap_or_else(|| root.clone());
    let doctor_db = doctor_db();
    if !matches!(&doctor_db, DoctorDb::Ready(_) | DoctorDb::Absent) {
        let reason = doctor_db.describe();
        return serde_json::json!({
            "mode": cfg.sandbox.devcontainer.as_str(),
            "repo": root.display().to_string(),
            "candidates": [],
            "selected": null,
            "error": reason.clone(),
            "status": { "variant": "", "state": "unknown", "reason": reason }
        });
    }
    // An absent database means no selection has ever been stored. Unavailable
    // and mismatched databases were returned above instead of using defaults.
    let db = doctor_db.ready();
    let approvals = db
        .as_ref()
        .map(|db| crate::handlers::repo_trust::approvals_for(db, &root.to_string_lossy()))
        .unwrap_or_else(thegn_core::config_resolve::Approvals::deny_all);
    let environment = match crate::handlers::repo_trust::effective_environment_for_worktree(
        cfg,
        db.as_ref(),
        &root,
        &worktree,
        None,
        &approvals,
    ) {
        Ok(environment) => environment,
        Err(error) => {
            let reason = format!("{error:#}");
            return serde_json::json!({
                "mode": cfg.sandbox.devcontainer.as_str(),
                "repo": root.display().to_string(),
                "candidates": [],
                "selected": null,
                "error": reason.clone(),
                "status": { "variant": "", "state": "unknown", "reason": reason }
            });
        }
    };
    let sandbox = environment.sandbox.clone();
    if sandbox.devcontainer == thegn_core::config::DevcontainerMode::Off {
        return serde_json::json!({
            "mode": "off",
            "repo": root.display().to_string(),
            "candidates": [],
            "selected": null,
            "status": { "variant": "", "state": "off", "reason": "disabled by repo sandbox policy" },
        });
    }
    if !environment.allows_devcontainer() {
        let reason = if sandbox.enabled {
            "effective local environment is explicitly uncontained"
        } else {
            "sandboxing is disabled in the effective environment"
        };
        return serde_json::json!({
            "mode": sandbox.devcontainer.as_str(),
            "repo": root.display().to_string(),
            "candidates": [],
            "selected": null,
            "status": { "variant": "", "state": "off", "reason": reason },
        });
    }
    let selection = thegn_core::devcontainer_select::select_and_parse(
        &worktree,
        Some(&cfg.repo_devcontainer_selector(&root)),
    );
    let candidates: Vec<String> = selection
        .candidates
        .iter()
        .map(|p| {
            thegn_core::devcontainer_select::relative_path(&worktree, p)
                .display()
                .to_string()
        })
        .collect();
    let selected = selection.selected.as_ref().map(|p| {
        thegn_core::devcontainer_select::relative_path(&worktree, p)
            .display()
            .to_string()
    });
    let error = selection.error.as_ref().map(ToString::to_string);
    let probe = crate::devcontainer_provider::probe();
    let provider = serde_json::json!({
        "state": format!("{:?}", probe.state).to_lowercase(),
        "executable": probe.executable.clone(),
        "version": probe.version.clone(),
        "reason": probe.reason.clone(),
    });
    let Some(config) = selection.config.as_ref() else {
        return serde_json::json!({
            "mode": sandbox.devcontainer.as_str(),
            "repo": root.display().to_string(),
            "candidates": candidates,
            "selected": selected,
            "error": error,
            "provider": provider,
        });
    };
    let allowed = sandbox.env_passthrough.clone();
    let firewall = thegn_core::profile::CredentialFirewall::active();
    let local_env = |key: &str| {
        (allowed.iter().any(|allowed_key| allowed_key == key) && firewall.admits(key))
            .then(|| thegn_core::secret_env::var(key))
            .flatten()
    };
    let allow_local_env =
        |key: &str| allowed.iter().any(|allowed_key| allowed_key == key) && firewall.admits(key);
    let ctx = thegn_core::devcontainer::SubstCtx {
        local_workspace_folder: worktree.to_string_lossy().into_owned(),
        container_workspace_folder: worktree.to_string_lossy().into_owned(),
        local_env: &local_env,
        container_env: &|_| None,
    };
    let mut folded = sandbox.clone();
    let gated = thegn_core::devcontainer_overlay::apply_gated_with_policy(
        config,
        &mut folded,
        &ctx,
        &worktree.to_string_lossy(),
        &approvals,
        &allow_local_env,
    );
    let inventory = thegn_core::devcontainer::recognized_unapplied(config);
    let honorability = Backend::from_config(folded.backend).map(|backend| {
        format!(
            "{:?}",
            thegn_core::devcontainer_overlay::backend_honorability_for(config, backend)
        )
    });
    let status = crate::devcontainer_provider::status_for_selected(
        config, &selection, &worktree, &sandbox, &approvals, &probe,
    );
    serde_json::json!({
        "mode": sandbox.devcontainer.as_str(),
        "repo": root.display().to_string(),
        "candidates": candidates,
        "selected": selected,
        "error": error,
        "status": { "variant": status.variant, "state": status.state_label(), "reason": status.reason },
        "provider": provider,
        "trust": {
            "approved": inventory.applied,
            "pending": gated.pending.iter().map(|p| p.key.clone()).collect::<Vec<_>>(),
            "refused": inventory.refused,
            "reserved": inventory.reserved,
            "editor_only": inventory.editor_only,
            "unknown": inventory.unknown,
        },
        "backend_honorability": honorability,
    })
}

fn devcontainer_report(cfg: &Config) {
    let report = devcontainer_json(cfg);
    outln!("Devcontainer support");
    outln!(
        "  mode          {}",
        report["mode"].as_str().unwrap_or("unknown")
    );
    if let Some(repo) = report["repo"].as_str() {
        outln!("  repo          {repo}");
    } else {
        outln!("  repo          (not inside a repository)");
    }
    let candidates = report["candidates"].as_array().cloned().unwrap_or_default();
    let candidate_text = candidates
        .iter()
        .filter_map(|v| v.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    outln!(
        "  candidates    {}",
        if candidate_text.is_empty() {
            "(none)"
        } else {
            &candidate_text
        }
    );
    outln!(
        "  selected      {}",
        report["selected"].as_str().unwrap_or("(none)")
    );
    if let Some(error) = report["error"].as_str() {
        outln!("  selection     {error}");
    }
    let provider = &report["provider"];
    outln!(
        "  provider      {}",
        provider["state"].as_str().unwrap_or("unknown")
    );
    if let Some(status) = report["status"]["state"].as_str() {
        outln!(
            "  status        {status} ({})",
            report["status"]["variant"].as_str().unwrap_or("default")
        );
    }
    outln!(
        "  trust         {} pending, {} refused/reserved/unknown",
        report["trust"]["pending"].as_array().map_or(0, Vec::len),
        report["trust"]["refused"].as_array().map_or(0, Vec::len)
            + report["trust"]["reserved"].as_array().map_or(0, Vec::len)
            + report["trust"]["unknown"].as_array().map_or(0, Vec::len)
    );
    if let Some(honor) = report["backend_honorability"].as_str() {
        outln!("  backend       {honor}");
    }
}

fn preview_renderers_json() -> serde_json::Value {
    let previewed = current_worktree_root()
        .map(|root| root.join(".git"))
        .filter(|path| path.exists())
        .or_else(|| std::env::current_dir().ok());
    let Some(previewed) = previewed else {
        return serde_json::json!({"error": "could not resolve a path for preview renderer checks"});
    };
    let report = crate::rasterize::renderer_doctor_report(&previewed);
    serde_json::json!({
        "bwrap": report.bwrap.map(|path| path.display().to_string()),
        "bwrap_usable": report.bwrap_usable,
        "renderers": report.rows.into_iter().map(|row| serde_json::json!({
            "program": row.program,
            "state": row.state,
            "path": row.path.map(|path| path.display().to_string()),
            "detail": row.detail,
            "contained": row.contained,
            "containment": row.containment,
        })).collect::<Vec<_>>(),
    })
}

/// One vercel env's doctor row. `token` is the resolved token, held in memory
/// only to classify its shape; nothing derived from its text is returned.
fn vercel_row(
    name: &str,
    pc: &thegn_core::config::EnvProviderConfig,
    token: Option<&str>,
    now_s: i64,
) -> serde_json::Value {
    let disclosure = thegn_core::vercel::creds::disclosure(pc.model_credentials);
    let token_kind = token.map(|t| {
        thegn_core::vercel::token::describe(thegn_core::vercel::token::classify(t), now_s)
    });
    serde_json::json!({
        "env": name,
        "model_credentials": disclosure.mode,
        "leaves_machine": disclosure.leaves_machine,
        "token_kind": token_kind,
    })
}

fn vercel_rows(cfg: &Config) -> Vec<serde_json::Value> {
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    cfg.env
        .iter()
        .filter(|(_, e)| {
            e.placement == thegn_core::config::PlacementMode::Provider
                && e.provider.provider.trim() == "vercel"
        })
        .map(|(name, e)| {
            let key = crate::env_ui::effective_token_env(&e.provider);
            let token = (!key.is_empty())
                .then(|| crate::secret::resolve(&key))
                .flatten();
            vercel_row(name, &e.provider, token.as_deref(), now_s)
        })
        .collect()
}

/// `vercel` doctor object: per-env rows + the count of unpulled-result markers.
fn vercel_json(cfg: &Config) -> serde_json::Value {
    let rows = vercel_rows(cfg);
    let unpulled = if rows.is_empty() {
        0
    } else {
        crate::vercel_pull_marker::count()
    };
    serde_json::json!({ "envs": rows, "unpulled": unpulled })
}

/// Text lines for the vercel section; empty when no vercel env is configured.
fn vercel_lines(report: &serde_json::Value) -> Vec<String> {
    let rows = report["envs"].as_array().cloned().unwrap_or_default();
    if rows.is_empty() {
        return Vec::new();
    }
    let mut lines = vec!["Vercel sandbox".to_string()];
    for row in &rows {
        let name = row["env"].as_str().unwrap_or("?");
        lines.push(format!(
            "  {name}: model credentials {} (leaves machine: {})",
            row["model_credentials"].as_str().unwrap_or("?"),
            row["leaves_machine"].as_str().unwrap_or("?"),
        ));
        lines.push(format!(
            "  {name}: token kind {}",
            row["token_kind"].as_str().unwrap_or("no token resolved"),
        ));
    }
    lines.push(format!(
        "  results not pulled: {} (run `thegn env pull --worktree <path>` \
         or `thegn env down --worktree <path>`)",
        report["unpulled"].as_u64().unwrap_or(0)
    ));
    lines
}

fn vercel_report(cfg: &Config) {
    let lines = vercel_lines(&vercel_json(cfg));
    if lines.is_empty() {
        return;
    }
    outln!("");
    for line in lines {
        outln!("{line}");
    }
}

fn preview_renderers_report() {
    let report = preview_renderers_json();
    outln!("Document preview renderers");
    if let Some(error) = report["error"].as_str() {
        outln!("  containment   unavailable: {error}");
        return;
    }
    let bwrap_usable = report["bwrap_usable"].as_bool().unwrap_or(false);
    if bwrap_usable {
        outln!(
            "  containment   bwrap at {}",
            report["bwrap"].as_str().unwrap_or("(unresolved)")
        );
    } else {
        outln!(
            "  containment   unavailable: no usable bwrap; PDF and Mermaid previews are refused (source or note shown)"
        );
    }
    for row in report["renderers"].as_array().into_iter().flatten() {
        let program = row["program"].as_str().unwrap_or("unknown");
        let state = row["state"].as_str().unwrap_or("unverifiable");
        let location = row["path"]
            .as_str()
            .or_else(|| row["detail"].as_str())
            .unwrap_or("");
        let containment = if row["contained"].as_bool() == Some(true) {
            "contained: bwrap"
        } else {
            row["containment"].as_str().unwrap_or("not run")
        };
        outln!("  {program:<13} {state} {location} ({containment})");
    }
}

/// The derived enforcement matrix for the running host, as JSON — one object per
/// reachable backend with its honest cells. Aggregation-only (see
/// `enforcement_matrix_report`).
fn enforcement_matrix_json() -> serde_json::Value {
    let os = thegn_core::sandbox_backend::host_os();
    let probed = thegn_core::sandbox_cpucap::detect_cap_facts();
    let rows: Vec<serde_json::Value> = thegn_core::sandbox_matrix::column_for(os)
        .into_iter()
        .map(|r| {
            serde_json::json!({
                "backend": r.backend.label(),
                "fs": r.fs.as_str(),
                "net": r.net.as_str(),
                "ceiling": r.ceiling_label(Some(probed)),
                "memory": r.memory_label(Some(probed)),
                "pids": r.pids.as_str(),
                "scoping": r.scoping.as_str(),
                "class": r.class.as_str(),
                "verified": r.verified,
            })
        })
        .collect();
    serde_json::json!({ "host_os": os.as_str(), "rows": rows })
}

/// The resolved CPU/memory caps + enforcement mechanism for `--json`.
fn limits_json(cfg: &Config) -> serde_json::Value {
    let limits = &cfg.sandbox.limits;
    // `physical_ncpu`, not `available_parallelism` — the same source
    // `set_aggregate_caps` publishes from, so doctor reports the number that
    // would actually be written rather than this process's cgroup share.
    let ncpu = thegn_core::sandbox_cpucap::physical_ncpu();
    let live = live_slice_caps();
    let facts = thegn_core::sandbox_cpucap::detect_cap_facts();
    serde_json::json!({
        "cpu_per_pane": limits.cpu,
        "cpu_total": thegn_core::sandbox_cpucap::resolve_cpu_total(
            limits.cpu_total.as_deref().unwrap_or("auto"), ncpu),
        "memory": limits.memory,
        "cpu_enforcement": cpu_cap_key(facts.cap()),
        "cpu_scope_note": thegn_core::sandbox_cpucap::detected_scope_skipped_note(),
        "cpu_soft_reason": facts.soft_reason(),
        "slice_live": live.as_ref().map(|l| serde_json::json!({
            "unit": thegn_core::sandbox_cpucap::CPU_SLICE,
            "cpu_quota": l.cpu_quota,
            "cpu_weight": l.cpu_weight,
            "memory_high": l.memory_high,
        })),
        "nested_instance": thegn_core::sandbox_cpucap::inside_thegn_slice(),
    })
}

/// What the shared `thegn.slice` is carrying **right now**, read back from the
/// user manager. Configured-vs-live is the diagnostic that matters here: the
/// slice is one process-wide object written by `systemctl set-property`, so its
/// live value can differ from this config for entirely legitimate reasons (the
/// user raised it by hand) and for bad ones (an older thegn, or a nested
/// instance, wrote a smaller ceiling). Neither is visible from the config alone.
pub(super) struct LiveSliceCaps {
    cpu_quota: Option<String>,
    cpu_weight: Option<String>,
    pub(super) memory_high: Option<String>,
}

/// Read the live slice properties. `None` when the probe fails, the output is
/// incomplete, or no usable properties are returned — best-effort, never a
/// failure: doctor reports what it can observe and stays silent about what it cannot.
// off-loop: doctor is a synchronous CLI verb
pub(super) fn live_slice_caps() -> Option<LiveSliceCaps> {
    let mut command = std::process::Command::new("systemctl");
    command.args([
        "--user",
        "show",
        thegn_core::sandbox_cpucap::CPU_SLICE,
        "-p",
        "CPUQuotaPerSecUSec",
        "-p",
        "CPUWeight",
        "-p",
        "MemoryHigh",
    ]);
    live_slice_caps_from(command)
}

/// `live_slice_caps` with the `systemctl show` invocation injected. Runs it
/// under the doctor probe bound: a user manager that stops answering D-Bus must
/// cost doctor a few seconds and an "unreadable" line, not hang it.
fn live_slice_caps_from(command: std::process::Command) -> Option<LiveSliceCaps> {
    let run = doctor_probe(command);
    if !(run.success()
        && run.group == thegn_proc::GroupState::Drained
        && run.stdout.eof
        && !run.stdout.truncated)
    {
        return None;
    }
    let text = String::from_utf8_lossy(&run.stdout.bytes);
    let get = |key: &str| -> Option<String> {
        text.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty() && v != "[not set]")
    };
    // `infinity` means "nothing set here", which is a real answer worth showing
    // as "unset" rather than as a value. The byte count is re-spelled the way
    // `[sandbox.limits]` spells one, so the live line and the configured line
    // are directly comparable by eye as well as by value.
    let memory_high = get("MemoryHigh")
        .as_deref()
        .and_then(thegn_core::sandbox_cpucap::mem_bytes)
        .map(thegn_core::sandbox_cpucap::format_mem_bytes);
    Some(LiveSliceCaps {
        cpu_quota: get("CPUQuotaPerSecUSec")
            .as_deref()
            .and_then(thegn_core::sandbox_cpucap::quota_usec_to_percent),
        cpu_weight: get("CPUWeight"),
        memory_high,
    })
}

/// The personal-shell-layer summary for `--json`: the global strategy and any
/// per-env strategy overrides.
fn home_json(cfg: &Config) -> serde_json::Value {
    let mut envs: Vec<(&String, &str)> = cfg
        .env
        .iter()
        .filter_map(|(n, e)| {
            e.sandbox
                .home
                .as_ref()
                .and_then(|h| h.strategy)
                .map(|s| (n, s.as_str()))
        })
        .collect();
    envs.sort_by(|a, b| a.0.cmp(b.0));
    let env_overrides: serde_json::Map<String, serde_json::Value> = envs
        .into_iter()
        .map(|(n, s)| (n.clone(), serde_json::Value::from(s)))
        .collect();
    let xdg_omissions = current_xdg_omissions(cfg)
        .iter()
        .map(|entry| {
            serde_json::json!({
                "path": entry.path.to_string_lossy(),
                "reason": entry.reason.as_str(),
            })
        })
        .collect::<Vec<_>>();
    serde_json::json!({
        "strategy": cfg.sandbox.home.strategy.as_str(),
        "portable_dotfiles_only": cfg.sandbox.home.portable_dotfiles_only,
        "env_overrides": env_overrides,
        "xdg_carveout_omissions": xdg_omissions,
    })
}

fn current_xdg_omissions(cfg: &Config) -> Vec<thegn_core::sandbox_mounts::XdgOmissionEntry> {
    let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
        return Vec::new();
    };
    let (_, omissions) =
        thegn_core::sandbox_mounts::xdg_carveout_report_at(cfg.sandbox.profile, &home, &|key| {
            std::env::var_os(key)
        });
    omissions
}

fn format_xdg_omissions(omissions: &[thegn_core::sandbox_mounts::XdgOmissionEntry]) -> Vec<String> {
    omissions
        .iter()
        .map(|entry| format!("{} — {}", entry.path.display(), entry.reason.as_str()))
        .collect()
}

/// Every provider the loaded config selects, with its probe (the
/// provider-seams registry). Reserved kinds show up as unavailable with the
/// reason, so "why is CI empty?" has a one-line answer. `detail` threads the
/// doctor identity mode: the tailnet row's tailnet name and control URL print
/// verbatim only under `IdentityDetail::Full` (`thegn doctor --full`); the
/// default and `doctor bundle` use the redacted view.
fn providers_json(cfg: &Config, detail: IdentityDetail) -> serde_json::Value {
    let mut providers =
        serde_json::to_value(thegn_svc::seam::registry::probes_with_detail(cfg, detail))
            .unwrap_or_default();
    let credential_rows = ci_credential_placement_rows(cfg)
        .into_iter()
        .map(|row| row.json())
        .collect::<Vec<_>>();
    if let Some(rows) = providers.as_array_mut() {
        for provider in rows {
            if provider["seam"] == "ci" && !credential_rows.is_empty() {
                provider["credential_placements"] =
                    serde_json::Value::Array(credential_rows.clone());
            }
        }
    }
    providers
}

fn ci_credential_placement_rows(cfg: &Config) -> Vec<thegn_svc::ci_credential_report::Row> {
    use thegn_core::secretref::BareAs;
    use thegn_svc::ci_credential_report;

    // `auto` yields both providers' rows: the resolver may pick either per
    // worktree origin.
    ci_credential_report::placement_rows(cfg.ci.provider, || {
        ci_credential_report::gitlab_mode(
            &cfg.ci.gitlab.token,
            &thegn_svc::secret::resolve_outcome(&cfg.ci.gitlab.token, BareAs::Literal, "ci:gitlab"),
        )
    })
}

fn ci_credential_placement_report(cfg: &Config) {
    let rows = ci_credential_placement_rows(cfg);
    if rows.is_empty() {
        return;
    }
    outln!("CI credential placement");
    for row in rows {
        outln!("  {}", row.note());
    }
}

fn toolchain_json(cfg: &Config) -> serde_json::Value {
    let worktree = std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir());
    let root = thegn_core::repo::main_worktree(&worktree).unwrap_or_else(|| worktree.clone());
    let db = doctor_db().ready();
    serde_json::to_value(crate::mise_provider::doctor_status(
        cfg,
        &worktree,
        &root,
        db.as_ref(),
    ))
    .unwrap_or_default()
}

fn toolchain_report(cfg: &Config) {
    let report = toolchain_json(cfg);
    outln!("Worktree toolchain (cached, presence-only)");
    for key in ["provider", "tier", "inject", "state", "trust"] {
        outln!("  {key:<13} {}", report[key].as_str().unwrap_or("unknown"));
    }
    let files = report["files"]
        .as_array()
        .map(|files| {
            files
                .iter()
                .filter_map(|file| file.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    outln!(
        "  files         {}",
        if files.is_empty() { "(none)" } else { &files }
    );
    if let Some(shims) = report["shims"].as_str() {
        outln!("  shims         {shims}");
    }
    if let Some(reason) = report["reason"].as_str() {
        outln!("  reason        {reason}");
    }
    if let Some(version) = report["version"].as_str() {
        outln!("  version       {version}");
    }
    let missing = report["missing_tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    outln!(
        "  missing       {}",
        if missing.is_empty() { "none" } else { &missing }
    );
}

/// Text twin of `providers_json`. Never affects the exit status: a missing
/// optional binary is information, not a doctor failure. The tailnet row
/// redacts the tailnet name and control URL unless `detail` is
/// [`IdentityDetail::Full`] (`thegn doctor --full`, alias `--unredacted`);
/// the redacted view's note names the flag, so the reveal is discoverable.
fn providers_report(cfg: &Config, detail: IdentityDetail) {
    use thegn_core::seam::Availability;
    outln!("Providers (seam → provider: availability)");
    for r in thegn_svc::seam::registry::probes_with_detail(cfg, detail) {
        let (state, why) = match &r.availability {
            Availability::Ready => ("ready", String::new()),
            Availability::Degraded(w) => ("degraded", format!(" — {w}")),
            Availability::Unavailable(w) => ("unavailable", format!(" — {w}")),
        };
        outln!("  {:<9} {:<24} {state}{why}", r.seam, r.id);
        for n in &r.notes {
            if n.starts_with("credential placement:") {
                continue;
            }
            outln!("  {:<9} {:<24}   {n}", "", "");
        }
    }
    ci_credential_placement_report(cfg);
    let sound = crate::notification_sound::SoundRuntime::report(&cfg.notifications.sound);
    let provider = &sound["provider"];
    let availability = provider["availability"]["state"]
        .as_str()
        .unwrap_or("unknown");
    outln!(
        "  {:<9} {:<24} {availability}{}",
        "sound",
        provider["id"].as_str().unwrap_or("none"),
        provider["availability"]["reason"]
            .as_str()
            .map(|reason| format!(" — {reason}"))
            .unwrap_or_default(),
    );
    outln!(
        "  {:<9} {:<24} formats: {}; volume: {}",
        "",
        "",
        provider["caps"]["formats"]
            .as_array()
            .map(|formats| {
                formats
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default(),
        provider["caps"]["volume"].as_bool().map_or("unknown", |v| {
            if v { "supported" } else { "unsupported" }
        }),
    );
    outln!(
        "  {:<9} {:<24} pack: {}; entries: {}",
        "",
        "",
        sound["pack"].as_str().unwrap_or("(none)"),
        sound["pack_entries"].as_u64().unwrap_or(0),
    );
    if let Some(reason) = sound["fallback"].as_str() {
        outln!("  {:<9} {:<24} fallback: {reason}", "", "");
    }
}

/// Find hard-linked secret staging files that can retain replaced contents.
fn secret_hard_link_notes(state_thegn: &std::path::Path) -> Vec<String> {
    fn append_directory_notes(dir: &std::path::Path, notes: &mut Vec<String>) {
        match thegn_core::fsperm::hard_linked_files(dir) {
            Ok(files) => {
                for (path, extra) in files {
                    if let Some(note) = thegn_core::fsperm::hard_link_residue_note(&path, extra) {
                        notes.push(note);
                    }
                }
            }
            Err(error) => notes.push(format!("could not inspect {}: {error}", dir.display())),
        }
    }

    let mut notes = Vec::new();
    append_directory_notes(&state_thegn.join("sandbox-env"), &mut notes);

    let vpn_dir = state_thegn.join("vpn");
    match std::fs::read_dir(&vpn_dir) {
        Ok(entries) => {
            for entry in entries {
                match entry {
                    Ok(entry) => {
                        let dir = entry.path();
                        match std::fs::symlink_metadata(&dir) {
                            Ok(metadata)
                                if metadata.file_type().is_dir()
                                    && !metadata.file_type().is_symlink() =>
                            {
                                append_directory_notes(&dir, &mut notes);
                            }
                            Ok(_) => {}
                            Err(error) => {
                                notes.push(format!("could not inspect {}: {error}", dir.display()))
                            }
                        }
                    }
                    Err(error) => {
                        notes.push(format!("could not inspect {}: {error}", vpn_dir.display()))
                    }
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => notes.push(format!("could not inspect {}: {error}", vpn_dir.display())),
    }
    notes.sort();
    notes
}

/// The `Secrets` section: one probe row per backend kind (keyring/file/env,
/// with `exec` reserved), then one presence-only line per configured secret
/// field — its backend and `resolves`/`missing`, never a value (THE-66).
fn secrets_report(cfg: &Config) {
    use thegn_core::seam::Availability;
    outln!("Secrets (broker backend → availability)");
    for r in crate::secret::probes() {
        let (state, why) = match &r.availability {
            Availability::Ready => ("ready", String::new()),
            Availability::Degraded(w) => ("degraded", format!(" — {w}")),
            Availability::Unavailable(w) => ("unavailable", format!(" — {w}")),
        };
        outln!("  {:<9} {state}{why}", r.id);
    }
    let refs = thegn_core::secret_scan::secret_refs(cfg);
    if refs.is_empty() {
        outln!("  (no secret refs configured)");
    } else {
        outln!("  configured refs (field → backend: presence, never a value):");
        for f in &refs {
            let present = if crate::secret::present(&f.reference) {
                "resolves"
            } else {
                "missing"
            };
            outln!(
                "  {:<44} {:<8} {}",
                f.path,
                f.reference.backend_kind(),
                present
            );
        }
    }
    for note in secret_hard_link_notes(&thegn_core::util::xdg_state_home().join("thegn")) {
        outln!("  note: {note}");
    }
    if !crate::secret::keyring_available() {
        match crate::secret::unsealed_file_entries() {
            Ok(entries) if !entries.is_empty() => {
                let hint = if cfg.secrets.key_source.is_some() {
                    "run `thegn secret seal` to encrypt them"
                } else {
                    "configure [secrets].key_source, then run `thegn secret seal`"
                };
                outln!(
                    "  finding: {} managed file secret(s) are unsealed and no OS keyring is available; {hint}",
                    entries.len()
                );
            }
            Err(error) => outln!("  note: could not inspect managed secret sealing state: {error}"),
            _ => {}
        }
    }
}

/// The host-key policy table: the four connection classes → policy →
/// justification (THE-66). One checkable place for "what host-key posture does
/// each kind of ssh connection get, and why".
fn hostkey_report() {
    use thegn_core::hostkey::HostKeyClass;
    outln!("SSH host-key policy (class → policy — justification)");
    for class in HostKeyClass::ALL {
        outln!("  {:<18} {}", class.label(), class.policy_summary());
        outln!("  {:<18}   ({})", "", class.justification());
    }
}

/// The iroh host-reach dependency row: `dumbpipe` backs `dumbpipe:<ticket>`
/// hosts and iroh peer share.
fn dumbpipe_line(path: Option<&str>) -> String {
    match path {
        Some(p) => format!("  dumbpipe       {p} (iroh host reach + peer share)"),
        None => format!(
            "  NOT READY     dumbpipe not on PATH — `dumbpipe:<ticket>` hosts and iroh peer share will fail; {}",
            thegn_svc::host::DUMBPIPE_INSTALL_HINT
        ),
    }
}

fn iroh_reach_report() {
    outln!("Iroh host reach");
    outln!(
        "{}",
        dumbpipe_line(thegn_core::util::which_path("dumbpipe").as_deref())
    );
}

/// The `agent sock` wording for one sandbox tier. The socket is reachable only
/// when BOTH the variable is passed through and its directory (`/run/user`) is
/// mounted; either half alone is reported as such.
fn agent_sock_exposure(seals: bool, sock_passed: bool, bus_mount: bool) -> &'static str {
    match (seals, sock_passed, bus_mount) {
        (true, _, _) => "sealed (SSH_AUTH_SOCK dropped; /run/user not mounted)",
        (false, true, true) => "reachable (SSH_AUTH_SOCK + /run/user mounted)",
        (false, true, false) => {
            "SSH_AUTH_SOCK passed, but /run/user not mounted (socket unreachable)"
        }
        (false, false, true) => {
            "/run/user mounted, but SSH_AUTH_SOCK not passed (socket not advertised)"
        }
        (false, false, false) => "not exposed",
    }
}

/// Whether a configured mount exposes a host `/run/user` path at a matching
/// guest `/run/user` destination. Both sides must retain the path components.
fn has_user_runtime_mount(mounts: &[String]) -> bool {
    let runtime_dir = std::path::Path::new("/run/user");
    mounts.iter().any(|spec| {
        thegn_core::sandbox_mounts::parse_mount_paths(spec).is_some_and(|(source, destination)| {
            source.starts_with(runtime_dir) && destination.starts_with(runtime_dir)
        })
    })
}

/// The per-tier secret-exposure listing: exactly which secret-bearing env vars,
/// sockets, and mounts each sandbox tier's effective config would hand a pane
/// (THE-66). Makes the trade visible before it bites.
fn exposure_report(cfg: &Config) {
    use thegn_core::config::SandboxProfile;
    outln!("Sandbox secret exposure (per tier, from the effective [sandbox] config)");
    let pass = &cfg.sandbox.env_passthrough;
    let mounts = &cfg.sandbox.mounts;
    // Secret-bearing env vars named in the passthrough (this shows what the
    // config WOULD expose if the var is set in the launching env).
    let secret_env: Vec<&str> = pass
        .iter()
        .map(String::as_str)
        .filter(|k| {
            thegn_core::redact::is_sensitive(k)
                || matches!(*k, "SSH_AUTH_SOCK" | "GH_TOKEN" | "GITHUB_TOKEN")
        })
        .collect();
    let bus_mount = has_user_runtime_mount(mounts);
    let sock_passed = pass.iter().any(|k| k == "SSH_AUTH_SOCK");
    let gpg_mount = mounts.iter().find(|m| m.contains(".gnupg"));
    for tier in [
        SandboxProfile::Open,
        SandboxProfile::Hardened,
        SandboxProfile::Sealed,
        SandboxProfile::SealedTunnel,
    ] {
        outln!("  [{}]", tier);
        if matches!(tier, SandboxProfile::Open) {
            outln!(
                "    (no sandbox — a pane has the full user session: dotfiles, ~/.ssh, keyring)"
            );
            continue;
        }
        // The sealed tiers clamp the agent socket regardless of the passthrough.
        let seals = tier.seals_agent_socket();
        let names: Vec<&str> = secret_env
            .iter()
            .copied()
            .filter(|k| !(seals && *k == "SSH_AUTH_SOCK"))
            .collect();
        if names.is_empty() {
            outln!("    env         (none of the secret-bearing passthrough vars)");
        } else {
            outln!("    env         {}", names.join(", "));
        }
        outln!(
            "    agent sock  {}",
            agent_sock_exposure(seals, sock_passed, bus_mount)
        );
        match gpg_mount {
            Some(m) => outln!("    gpg home    {m}"),
            None => outln!("    gpg home    (not mounted)"),
        }
    }
    let firewall = thegn_core::profile::CredentialFirewall::active();
    if firewall.is_named() {
        let profile_name = thegn_core::profile::name();
        let effective_pass = cfg
            .profiles
            .get(&profile_name)
            .and_then(|profile| profile.sandbox.env_passthrough.clone())
            .unwrap_or_else(|| pass.to_vec());
        let denied = firewall.denied(&effective_pass);
        let shares = thegn_core::profile::profile_shares(cfg, &profile_name);
        outln!("  profile firewall ({profile_name}): ambient credentials denied by default");
        let denied_names = if denied.is_empty() {
            "(none)".to_owned()
        } else {
            denied.join(", ")
        };
        let shared_names = if shares.is_empty() {
            "(none)".to_owned()
        } else {
            shares.join(", ")
        };
        outln!("    denied  {denied_names}");
        outln!("    shared  {shared_names}");
        outln!("    share one with [profiles.{profile_name}.sandbox] env_passthrough = [...]");
    }
    outln!("  note: `/run/user` is not a default mount (keyring/agent unreachable);");
    outln!("        add it to [sandbox] mounts only if a pane needs the session bus.");
}

/// One-line control-surface coverage summary (cells implemented / declared,
/// gap count). The full per-surface ledger is `thegn api coverage`.
fn local_control_security_json(cfg: &Config) -> serde_json::Value {
    local_control_security_json_with_legacy_state(cfg, None)
}

fn local_control_security_json_with_legacy_state(
    cfg: &Config,
    legacy_state_override: Option<&str>,
) -> serde_json::Value {
    let socket = crate::daemon::socket_path(&cfg.daemon);
    let endpoint = thegn_svc::ipc::IpcEndpoint::for_socket_path(&socket);
    let legacy_path = thegn_core::config_daemon::legacy_socket_path(
        &thegn_core::util::xdg_state_home().join("thegn"),
    );
    let legacy_state =
        legacy_state_override.unwrap_or_else(|| match crate::daemon::legacy_socket_state() {
            crate::daemon::LegacySocketState::Live => "live",
            crate::daemon::LegacySocketState::Stale => "stale",
            crate::daemon::LegacySocketState::Absent => "absent",
        });
    let legacy_socket = serde_json::json!({
        "path": legacy_path.display().to_string(),
        "state": legacy_state,
    });
    if !cfg.serve.local_admin {
        return serde_json::json!({
            "endpoint": endpoint.display(),
            "legacy_socket": legacy_socket,
            "auth": "token-required",
            "peer_identity": "not-used",
            "hardening": "not-required",
        });
    }
    let security = crate::platform::local_control_security(&socket);
    serde_json::json!({
        "endpoint": endpoint.display(),
        "legacy_socket": legacy_socket,
        "auth": security.auth,
        "peer_identity": security.peer_identity,
        "hardening": security.hardening,
        "error": security.error,
    })
}

fn remote_control_transport_json(cfg: &Config) -> serde_json::Value {
    match cfg.serve.resolve_transport(None, false) {
        Ok(policy) => serde_json::json!({
            "status": policy.exposure.as_str(),
            "topology": cfg.serve.topology.as_str(),
            "backend_bind": policy.bind.to_string(),
            "advertised_origin": policy.advertised_origin(policy.bind.port()),
            "http": policy.http_scheme(),
            "websocket": policy.websocket_scheme(),
            "scoped_tokens_required": true,
            "unsafe_opt_in": cfg.serve.unsafe_allow_plaintext_non_loopback,
        }),
        Err(error) => serde_json::json!({
            "status": "invalid",
            "topology": cfg.serve.topology.as_str(),
            "backend_bind": cfg.serve.bind,
            "scoped_tokens_required": true,
            "unsafe_opt_in": cfg.serve.unsafe_allow_plaintext_non_loopback,
            "error": error,
        }),
    }
}

fn control_surface_report(cfg: &Config) {
    let report = crate::cmd::api::coverage_report();
    let ledgers = &report.surfaces;
    let implemented: usize = ledgers.iter().map(|l| l.implemented + l.stub).sum();
    let declared: usize = ledgers.iter().map(|l| l.declared).sum();
    let stubs: usize = ledgers.iter().map(|l| l.stub).sum();
    let gaps: usize = ledgers.iter().map(|l| l.excused).sum();
    outln!("Control-surface coverage (see `thegn api coverage`)");
    outln!("  revision     {}", report.revision);
    outln!("  schema_version {}", report.schema_version);
    outln!(
        "  cells         {implemented}/{declared} implemented ({stubs} stub, {gaps} excused gap{})",
        if gaps == 1 { "" } else { "s" }
    );
    let local = local_control_security_json(cfg);
    outln!(
        "  local auth    {}",
        local["auth"].as_str().unwrap_or("unknown")
    );
    outln!(
        "  peer identity {}",
        local["peer_identity"].as_str().unwrap_or("unknown")
    );
    match local["hardening"].as_str().unwrap_or("unknown") {
        "failed" => outln!(
            "  hardening     FAILED: {}",
            local["error"].as_str().unwrap_or("unknown error")
        ),
        status => outln!("  hardening     {status}"),
    }
    let remote = remote_control_transport_json(cfg);
    outln!(
        "  remote        {} ({})",
        remote["status"].as_str().unwrap_or("invalid"),
        remote["topology"].as_str().unwrap_or("unknown")
    );
    if remote["status"] == "invalid" {
        outln!(
            "  remediation   {}",
            remote["error"].as_str().unwrap_or("invalid [serve] config")
        );
    } else {
        outln!(
            "  advertised    {} · WebSocket {}",
            remote["advertised_origin"].as_str().unwrap_or("unknown"),
            remote["websocket"].as_str().unwrap_or("unknown"),
        );
    }
}

/// Where shell completions are installed for `thegn` and `tg`, and whether they
/// are current — the detection half of the completions story (a package
/// regenerates the file with the binary, but a hand-installed one can drift and
/// nothing else would ever say so). Logic lives in
/// `crate::completions_health`; this only renders it.
///
/// A healthy install collapses to one line: only rows that need the user to do
/// something are worth scrolling, and those carry the exact fix command. Either
/// way it closes with `value_source_report` — the seam's own projection.
fn completions_report() {
    use crate::completions_health::State;
    let report = crate::completions_health::report();
    outln!("Completions");
    if !report.needs_attention() {
        let dynamic = report
            .rows
            .iter()
            .filter(|r| r.state == State::Dynamic)
            .count();
        outln!(
            "  {} installed and current ({dynamic} dynamic shim{}, which never go stale)",
            report.rows.len(),
            if dynamic == 1 { "" } else { "s" }
        );
        value_source_report();
        return;
    }
    for row in &report.rows {
        let path = row.path.display();
        let detail = match row.state {
            State::Fresh => format!("{path}"),
            State::Dynamic => format!("{path}  (shim — asks the binary, never stale)"),
            State::Stale => format!("{path} — run: {}", row.fix),
            State::Absent => format!("— run: {}", row.fix),
        };
        outln!(
            "  {:<6} {:<6} {:<8} {detail}",
            row.shell.as_str(),
            row.command,
            row.state.as_str()
        );
    }
    value_source_report();
}

/// The value-source seam's projection into doctor: how many kinds a `<TAB>`
/// serves, and every kind that is `reserved` with the reason it is not served.
///
/// This is the third leg of the seam idiom (`docs/ARCHITECTURE.md` §5 — trait,
/// implemented-or-`reserved` kind, probe). Without it the reasons live in
/// `thegn_core::completion::SourceKind` where only a reader of the source can
/// find them, and "branch names do not complete" reads as a bug rather than as
/// the fast-path contract holding. Describes the build, not the machine, so it
/// is the same handful of lines on every run.
fn value_source_report() {
    use thegn_core::completion::SourceKind;
    let live = SourceKind::ALL
        .iter()
        .filter(|k| k.is_implemented())
        .count();
    // Reserved kinds share reasons (pr and issue are both "network"), so group
    // by reason rather than repeating it.
    let mut groups: Vec<(&'static str, Vec<&'static str>)> = Vec::new();
    for kind in SourceKind::ALL {
        let Some(reason) = kind.reserved_reason() else {
            continue;
        };
        match groups.iter_mut().find(|(r, _)| *r == reason) {
            Some((_, kinds)) => kinds.push(kind.kind()),
            None => groups.push((reason, vec![kind.kind()])),
        }
    }
    let reserved: usize = groups.iter().map(|(_, k)| k.len()).sum();
    outln!("  value sources  {live} live, {reserved} reserved");
    for (reason, kinds) in &groups {
        // A colon, not the "— reason" dash the provider rows use: two of these
        // reasons already contain a dash, and "reserved — network — a <TAB> …"
        // reads as a stutter.
        outln!("    {:<16} reserved: {reason}", kinds.join(", "));
    }
}

/// Text twin of `completions_report` for `--json`: one object per
/// (shell, command) pair.
fn completions_json() -> serde_json::Value {
    let rows: Vec<serde_json::Value> = crate::completions_health::report()
        .rows
        .iter()
        .map(|r| {
            serde_json::json!({
                "shell": r.shell.as_str(),
                "command": r.command,
                "state": r.state.as_str(),
                "path": r.path.display().to_string(),
            })
        })
        .collect();
    serde_json::Value::Array(rows)
}

/// The release channel + per-feature allow table for `--json`.
fn channel_json() -> serde_json::Value {
    let channel = crate::channel_state::current();
    let features: serde_json::Map<String, serde_json::Value> = thegn_core::channel::Feature::ALL
        .iter()
        .map(|f| {
            (
                f.id().to_string(),
                serde_json::Value::from(f.allowed_in(channel)),
            )
        })
        .collect();
    serde_json::json!({
        "channel": channel.as_str(),
        "features": features,
        "iroh_reach": if thegn_svc::iroh_reach::BUILT { "built" } else { "not built" },
    })
}

/// Report the resolved release channel and which gated features it allows —
/// the authoritative answer to "why is remote/AI/lead disabled?".
/// The mcp-proxy hub section: the keyring credential backend, plus a live probe
/// of each exposed upstream (spawn/handshake, exposed/hidden tool counts,
/// scope). Skipped entirely when no `[mcp_servers.<name>.proxy]` opts in — the
/// default-deny floor means an unconfigured proxy is silent and free.
fn mcp_proxy_report(cfg: &Config) {
    use thegn_core::mcp::config::McpServerConfig;
    use thegn_core::seam::Availability;

    let any_exposed = cfg
        .mcp_servers
        .values()
        .any(McpServerConfig::is_proxy_exposed);
    if !any_exposed {
        return;
    }

    outln!("");
    outln!("MCP proxy hub ([mcp_proxy] + [mcp_servers.<name>.proxy])");

    // Keyring credential backend Probe (custody for `keyring:` refs).
    {
        let probe = crate::secret::mcp_keyring_probe();
        let (state, detail) = match &probe.availability {
            Availability::Ready => ("ready", String::new()),
            Availability::Degraded(w) => ("degraded", format!(" — {w}")),
            Availability::Unavailable(w) => ("unavailable", format!(" — {w}")),
        };
        outln!("  keyring backend  {state}{detail}");
    }

    // Live probe: spawn each exposed upstream, handshake, count exposed/hidden/
    // invalid/collision tools.
    let hub = crate::mcp_proxy::build_hub_for_cwd(cfg);
    let now = crate::mcp_proxy::now_ms();
    outln!("  advertised tools {}", hub.tool_count());
    for r in hub.reports(now) {
        let state = if let Some(reason) = &r.withheld_reason {
            format!("withheld — {reason}")
        } else if let Some(err) = &r.error {
            format!("error — {err}")
        } else if r.running {
            format!(
                "ok (exposed {}, hidden {}, invalid {}, collisions {}, breaker {})",
                r.exposed.len(),
                r.hidden.len(),
                r.invalid,
                r.collisions,
                r.breaker
            )
        } else {
            "not running".to_string()
        };
        outln!("  {:<16} [scope={}] {state}", r.name, r.scope);
    }
}

/// What the running daemon's channel means for this CLI (THE-2007): `daemon`
/// is `None` when no daemon is running, `Some(None)` for a daemon that does
/// not report its channel (older build), `Some(Some(ch))` otherwise.
fn daemon_channel_line(cli: thegn_core::channel::Channel, daemon: Option<Option<&str>>) -> String {
    use thegn_core::channel::Channel;
    match daemon {
        None => "not running".to_string(),
        Some(None) => "unknown (older daemon)".to_string(),
        Some(Some(ch)) if ch == cli.as_str() => format!("{ch} (matches)"),
        Some(Some(ch)) if ch == Channel::Stable.as_str() && cli == Channel::Dev => {
            format!(
                "{ch} — MISMATCH: this CLI is dev; restart the daemon from the dev instance (`thegn --instance dev daemon stop`, then rerun) or after setting channel = \"dev\" in the instance's config.toml"
            )
        }
        Some(Some(ch)) => format!("{ch} (this CLI is {})", cli.as_str()),
    }
}

/// Probe an already-running daemon for its channel: probes this state dir's
/// unix socket only; never opens the state DB or spawns.
pub(super) fn probe_daemon_channel(cfg: &Config) -> Option<Option<String>> {
    use crate::daemon::client::{StopProbe, daemon_channel, probe_stop_target};
    use thegn_svc::control::client::{ControlAddr, ControlClient};
    let socket = crate::daemon::socket_path(&cfg.daemon);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    rt.block_on(async {
        let client = ControlClient::new(ControlAddr::Unix(socket));
        let probe = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            probe_stop_target(&client, &crate::daemon::scope_aliases()),
        )
        .await;
        match probe {
            Ok(StopProbe::Ours) => Some(daemon_channel(&client).await),
            _ => None,
        }
    })
}

fn channel_report(cfg: &Config) {
    let channel = crate::channel_state::current();
    outln!("Release channel");
    outln!("  channel          {}", channel.as_str());
    let daemon = probe_daemon_channel(cfg);
    outln!(
        "  daemon           {}",
        daemon_channel_line(channel, daemon.as_ref().map(Option::as_deref))
    );
    for f in thegn_core::channel::Feature::ALL {
        outln!("  {:<16} {}", f.id(), feature_state_line(f, channel));
    }
    outln!(
        "  {:<16} {}",
        "iroh reach",
        if thegn_svc::iroh_reach::BUILT {
            "built in (THEGN_IROH=1 enables it)"
        } else {
            "not built (release and Nix builds include it)"
        }
    );
    if matches!(channel, thegn_core::channel::Channel::Stable) {
        outln!("  note             experimental features need the dev build (`nix run .#dev`)");
        outln!(
            "                   or {}. GitHub PR/issue viewing stays available.",
            crate::channel_state::enable_hint()
        );
    }
}

/// One feature row's state text for the `doctor` release-channel table. Stable
/// graduated features report as enabled; only experimental features report as
/// dev-only on stable. The sandbox programme row still notes that its future
/// config-defined/plugin backends are not yet implemented.
fn feature_state_line(
    feature: thegn_core::channel::Feature,
    channel: thegn_core::channel::Channel,
) -> String {
    let state = if feature.allowed_in(channel) {
        "enabled"
    } else {
        "disabled (dev-only)"
    };
    if feature == thegn_core::channel::Feature::SandboxBackends {
        // The row names the FUTURE config-defined/plugin backends. It never gated
        // the built-in podman/docker/apple/bwrap sandbox, which a stable launch
        // still uses per `[sandbox]`; say so, or the row reads as "no sandbox".
        format!(
            "{state}; experimental, not yet implemented (new backend kinds only; the built-in podman, docker, apple and bwrap backends are unaffected)"
        )
    } else if thegn_core::channel::Feature::PROGRAMME.contains(&feature) {
        format!("{state}; experimental, not yet implemented")
    } else {
        state.to_string()
    }
}

/// The filesystem the sampler measures for the disk metric — the worktrees dir,
/// or an explicit `[stats] disk_path`. Mirrors the live sampler in `run.rs` so
/// the coverage report reflects what the compositor actually samples.
fn sampler_disk_path(cfg: &Config) -> std::path::PathBuf {
    if cfg.stats.disk_path.trim().is_empty() {
        std::path::PathBuf::from(&cfg.worktrees_dir)
    } else {
        std::path::PathBuf::from(thegn_core::util::expand_tilde(&cfg.stats.disk_path))
    }
}

/// Take two samples (CPU/net/reclaim are deltas, so the first only primes) and
/// classify per-family coverage. The ~300ms warmup is why this is CLI-only and
/// never rides the compositor's fast path.
fn sample_metric_coverage(cfg: &Config) -> Vec<thegn_metrics::FamilyReport> {
    let mut s = thegn_metrics::StatsSampler::new(sampler_disk_path(cfg));
    let _ = s.sample(); // best-effort: warm-up sample: CPU/net are deltas, so the first only primes
    std::thread::sleep(std::time::Duration::from_millis(300));
    let snap = s.sample();
    thegn_metrics::coverage_with_collectors(&snap, monitor_collectors_health())
}

/// Discover the CLI diagnostic collector set once; visible-only readers are
/// deliberately left untouched because their cost belongs to visible panels.
/// This process-wide cache assumes CLI callers (`thegn doctor` and `thegn
/// bundle`) exit after the command. A long-lived caller of `doctor_json*`
/// would retain this health snapshot for the process lifetime.
fn monitor_collectors_health()
-> &'static [thegn_metrics::collect::health::Health; thegn_metrics::collect::COLLECTORS] {
    static HEALTH: std::sync::OnceLock<
        [thegn_metrics::collect::health::Health; thegn_metrics::collect::COLLECTORS],
    > = std::sync::OnceLock::new();
    HEALTH.get_or_init(|| {
        discover_monitor_collectors(
            thegn_metrics::collect::default_collectors(),
            &thegn_metrics::collect::env::Env::default(),
        )
    })
}

fn discover_monitor_collectors(
    mut collectors: Vec<Box<dyn thegn_metrics::collect::Collector>>,
    env: &thegn_metrics::collect::env::Env,
) -> [thegn_metrics::collect::health::Health; thegn_metrics::collect::COLLECTORS] {
    use thegn_metrics::collect::health::{Absent, Health};

    let mut health = [Health::Absent(Absent::NotImplemented); thegn_metrics::collect::COLLECTORS];
    for collector in &mut collectors {
        let id = collector.id();
        if !id.visible_only() {
            health[id.index()] = collector.discover(env);
        }
    }
    for collector in &mut collectors {
        collector.close();
    }
    health
}

fn monitor_collector_health(
    id: thegn_metrics::collect::CollectorId,
    health: &[thegn_metrics::collect::health::Health; thegn_metrics::collect::COLLECTORS],
) -> String {
    use thegn_metrics::collect::health::{Absent, Health};

    if id.visible_only() {
        return "visible-only (not probed)".to_string();
    }
    match health[id.index()] {
        Health::Ok => "ok".to_string(),
        Health::Warming => "warming".to_string(),
        Health::Failing { .. } => "failing".to_string(),
        Health::Absent(Absent::NoPermission) => "denied".to_string(),
        Health::Absent(reason) => format!("absent ({})", reason.to_coverage().word()),
    }
}

fn denied_hint(id: thegn_metrics::collect::CollectorId) -> &'static str {
    use thegn_metrics::collect::CollectorId;

    match id {
        CollectorId::Powercap => {
            "RAPL energy_uj files are root-only (0400); see docs/help/debugging.md for an optional udev rule."
        }
        _ => "This reading needs privileges thegn does not request; it never escalates or prompts.",
    }
}

fn monitor_collectors_json() -> serde_json::Value {
    monitor_collectors_json_for(monitor_collectors_health())
}

fn monitor_collectors_json_for(
    health: &[thegn_metrics::collect::health::Health; thegn_metrics::collect::COLLECTORS],
) -> serde_json::Value {
    use thegn_metrics::collect::{
        CollectorId,
        health::{Absent, Health},
    };

    let mut map = serde_json::Map::new();
    for id in CollectorId::ALL {
        let status = monitor_collector_health(id, health);
        let value = if id.visible_only() {
            serde_json::json!({ "health": status })
        } else {
            match health[id.index()] {
                Health::Absent(Absent::NoPermission) => serde_json::json!({
                    "health": status,
                    "hint": denied_hint(id),
                }),
                Health::Absent(reason) => serde_json::json!({
                    "health": "absent",
                    "reason": reason.to_coverage().word(),
                }),
                _ => serde_json::json!({ "health": status }),
            }
        };
        map.insert(id.slug().to_string(), value);
    }
    serde_json::Value::Object(map)
}

fn monitor_collectors_lines(
    health: &[thegn_metrics::collect::health::Health; thegn_metrics::collect::COLLECTORS],
) -> Vec<String> {
    use thegn_metrics::collect::{
        CollectorId,
        health::{Absent, Health},
    };

    CollectorId::ALL
        .into_iter()
        .flat_map(|id| {
            let status = format!(
                "  {:<16} {}",
                id.slug(),
                monitor_collector_health(id, health)
            );
            if !id.visible_only()
                && matches!(health[id.index()], Health::Absent(Absent::NoPermission))
            {
                vec![status, format!("    {}", denied_hint(id))]
            } else {
                vec![status]
            }
        })
        .collect()
}

fn monitor_collectors_report() {
    outln!("Monitor collectors");
    for line in monitor_collectors_lines(monitor_collectors_health()) {
        outln!("{line}");
    }
}

#[cfg(test)]
#[test]
fn monitor_collector_formatters_cover_every_id_and_health_state() {
    use thegn_metrics::collect::{
        COLLECTORS, CollectorId,
        health::{Absent, Health},
    };

    let mut health = [Health::Warming; COLLECTORS];
    health[CollectorId::Loadavg.index()] = Health::Ok;
    health[CollectorId::Uptime.index()] = Health::Failing {
        since_tick: 1,
        backoff: 2,
        retry_at: 4,
    };
    health[CollectorId::Psi.index()] = Health::Absent(Absent::NoHardware);
    health[CollectorId::CpuStat.index()] = Health::Absent(Absent::NoPermission);
    health[CollectorId::Powercap.index()] = Health::Absent(Absent::NoPermission);

    let expected_status = |id| match id {
        CollectorId::Loadavg => "ok",
        CollectorId::Uptime => "failing",
        CollectorId::Psi => "absent (no such hardware)",
        CollectorId::CpuStat => "denied",
        CollectorId::Powercap => "denied",
        id if id.visible_only() => "visible-only (not probed)",
        _ => "warming",
    };
    for id in CollectorId::ALL {
        let expected_hint = if id == CollectorId::Powercap {
            "RAPL energy_uj files are root-only (0400); see docs/help/debugging.md for an optional udev rule."
        } else {
            "This reading needs privileges thegn does not request; it never escalates or prompts."
        };
        assert_eq!(denied_hint(id), expected_hint);
    }
    let expected_text = std::iter::once("Monitor collectors".to_string())
        .chain(CollectorId::ALL.into_iter().flat_map(|id| {
            let status = format!("  {:<16} {}", id.slug(), expected_status(id));
            if matches!(id, CollectorId::CpuStat | CollectorId::Powercap) {
                vec![status, format!("    {}", denied_hint(id))]
            } else {
                vec![status]
            }
        }))
        .collect::<Vec<_>>()
        .join("\n");
    let actual_text = std::iter::once("Monitor collectors".to_string())
        .chain(monitor_collectors_lines(&health))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(actual_text, expected_text);
    assert!(
        monitor_collectors_lines(&health)
            .iter()
            .any(|line| line.as_str() == "  loadavg          ok")
    );
    let lines = monitor_collectors_lines(&health);
    assert!(
        lines
            .iter()
            .any(|line| { line == &format!("    {}", denied_hint(CollectorId::Powercap)) })
    );
    assert!(
        lines
            .iter()
            .any(|line| { line == &format!("    {}", denied_hint(CollectorId::CpuStat)) })
    );

    let expected_json: serde_json::Map<String, serde_json::Value> = CollectorId::ALL
        .into_iter()
        .map(|id| {
            let value = match id {
                CollectorId::Psi => serde_json::json!({
                    "health": "absent",
                    "reason": "no such hardware",
                }),
                CollectorId::CpuStat | CollectorId::Powercap => serde_json::json!({
                    "health": "denied",
                    "hint": denied_hint(id),
                }),
                _ => serde_json::json!({ "health": expected_status(id) }),
            };
            (id.slug().to_string(), value)
        })
        .collect();
    let actual_json = monitor_collectors_json_for(&health)
        .as_object()
        .unwrap()
        .clone();
    assert_eq!(actual_json, expected_json);
}

#[cfg(test)]
#[test]
fn monitor_collector_discovery_skips_visible_only_and_closes_collectors() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use thegn_metrics::collect::{
        CollectError, Collector, CollectorId, TickCtx, env::Env, frame::MonitorFrame,
        health::Health, schedule::Cadence,
    };

    struct CountingCollector {
        id: CollectorId,
        discovered: Arc<AtomicUsize>,
        closed: Arc<AtomicUsize>,
    }

    impl Collector for CountingCollector {
        fn id(&self) -> CollectorId {
            self.id
        }
        fn cadence(&self) -> Cadence {
            Cadence::Every(1)
        }
        fn discover(&mut self, _env: &Env) -> Health {
            self.discovered.fetch_add(1, Ordering::SeqCst);
            Health::Ok
        }
        fn sample(
            &mut self,
            _ctx: &TickCtx,
            _frame: &mut MonitorFrame,
        ) -> Result<(), CollectError> {
            Ok(())
        }
        fn close(&mut self) {
            self.closed.fetch_add(1, Ordering::SeqCst);
        }
    }

    let normal_discovered = Arc::new(AtomicUsize::new(0));
    let visible_discovered = Arc::new(AtomicUsize::new(0));
    let closed = Arc::new(AtomicUsize::new(0));
    let collectors: Vec<Box<dyn Collector>> = vec![
        Box::new(CountingCollector {
            id: CollectorId::Loadavg,
            discovered: Arc::clone(&normal_discovered),
            closed: Arc::clone(&closed),
        }),
        Box::new(CountingCollector {
            id: CollectorId::GpuClients,
            discovered: Arc::clone(&visible_discovered),
            closed: Arc::clone(&closed),
        }),
    ];

    let health = discover_monitor_collectors(collectors, &Env::default());
    assert_eq!(normal_discovered.load(Ordering::SeqCst), 1);
    assert_eq!(visible_discovered.load(Ordering::SeqCst), 0);
    assert_eq!(closed.load(Ordering::SeqCst), 2);
    assert_eq!(health[CollectorId::Loadavg.index()], Health::Ok);
    assert_eq!(
        health[CollectorId::GpuClients.index()],
        Health::Absent(thegn_metrics::collect::health::Absent::NotImplemented)
    );
}

#[cfg(test)]
#[test]
fn doctor_json_exposes_monitor_collector_health_for_every_id() {
    use thegn_metrics::collect::CollectorId;

    let report = doctor_json(&Config::default());
    let collectors = report["monitor_collectors"].as_object().unwrap();
    assert_eq!(collectors.len(), CollectorId::ALL.len());
    for id in CollectorId::ALL {
        let entry = &collectors[id.slug()];
        assert!(entry["health"].is_string(), "{}: {entry}", id.slug());
        assert_eq!(entry.get("reason").is_some(), entry["health"] == "absent");
    }
    assert_eq!(
        collectors[CollectorId::GpuClients.slug()]["health"],
        "visible-only (not probed)"
    );
}

#[cfg(test)]
#[test]
fn doctor_json_reports_the_instance_identity() {
    let config_dir = std::env::temp_dir().join("thegn-doctor-instance-config");
    let config_dir_str = config_dir.to_str().expect("temp dir is UTF-8").to_string();
    let state = crate::testenv::IsolatedState::with_env(&[(
        thegn_core::util::THEGN_CONFIG_DIR_ENV,
        config_dir_str.as_str(),
    )]);
    let report = doctor_json(&Config::default());
    let instance = report["instance"].as_object().expect("instance object");
    assert!(instance["coherence"].is_string());
    for key in [
        "binary",
        "build",
        "config_dir",
        "state_dir",
        "thegn_dir",
        "channel",
        "daemon_socket",
        "runtime_dir",
    ] {
        assert!(instance[key].is_string(), "{key}: {}", instance[key]);
    }
    assert!(instance["controller_id"].is_null() || instance["controller_id"].is_string());
    assert!(instance["ports"].is_array());
    for port in instance["ports"].as_array().unwrap() {
        assert!(port["use"].is_string());
        assert!(port["addr"].is_string());
    }
    assert_eq!(instance["shared"].as_array().unwrap().len(), 2);
    assert!(
        instance["shared"]
            .as_array()
            .unwrap()
            .iter()
            .all(serde_json::Value::is_string)
    );
    assert!(
        instance["notes"]
            .as_array()
            .unwrap()
            .iter()
            .all(serde_json::Value::is_string)
    );
    assert_eq!(instance["config_dir"], config_dir_str.as_str());
    assert_eq!(
        instance["state_dir"],
        state
            .state_home()
            .join("thegn")
            .display()
            .to_string()
            .as_str()
    );
    assert_eq!(
        instance["thegn_dir"],
        state.thegn_dir().display().to_string().as_str()
    );
    assert_eq!(
        instance["channel"],
        crate::channel_state::current().as_str()
    );
    instance_report(&Config::default());
}

#[cfg(test)]
#[test]
fn stage_worker_reports_an_on_missing_refusal() {
    // An empty chain never probes, so this does not depend on host runtimes.
    let cfg = Config {
        sandbox: thegn_core::config::SandboxConfig {
            enabled: true,
            backend: thegn_core::config::SandboxBackend::Auto,
            backend_chain: vec![],
            on_missing: thegn_core::config::OnMissing::Fail,
            ..thegn_core::config::SandboxConfig::default()
        },
        ..Config::default()
    };
    let worktree = tempfile::tempdir().unwrap();
    let status = stage_worker_status_in(&cfg, worktree.path().to_path_buf());
    let StageWorkerStatus::Refused { reason } = &status else {
        panic!("expected a refusal, got {status:?}");
    };
    assert!(reason.contains("on_missing = \"fail\""), "{reason}");
    assert!(refused_line(reason).contains("sandbox-refused"));
    let json = stage_worker_json_from(&status, &[]);
    assert_eq!(json["state"], "sandbox-refused");
    assert_eq!(json["ready"], false);
    assert_eq!(json["reason"], reason.as_str());
}

#[cfg(test)]
#[test]
fn wayland_note_table() {
    let missing = wayland_note(Some("wayland-0"), Some("/run/user/1000"), &|_| false);
    assert!(missing.is_some());

    assert!(
        wayland_note(
            Some("/run/user/1000/wayland-0"),
            Some("/run/user/1000"),
            &|_| false,
        )
        .is_none()
    );
    assert!(wayland_note(Some("wayland-0"), Some("/run/user/1000"), &|_| true).is_none());
    assert!(wayland_note(Some("wayland-0"), None, &|_| false).is_none());
}

#[cfg(test)]
#[test]
fn pane_instance_note_table() {
    assert_eq!(pane_instance_note(None, "/run/thegn.sock"), None);
    assert_eq!(
        pane_instance_note(Some("/run/thegn.sock"), "/run/thegn.sock"),
        None
    );
    assert_eq!(
        pane_instance_note(Some("/run/other-thegn.sock"), "/run/thegn.sock").as_deref(),
        Some(
            "this shell is a pane of another thegn instance (control socket /run/other-thegn.sock); this binary uses /run/thegn.sock: in a dev pane run thegn-dev"
        )
    );
}

#[cfg(test)]
#[test]
fn path_thegn_note_uses_first_existing_path_entry() {
    let path_var = std::env::join_paths([
        std::path::Path::new("/first"),
        std::path::Path::new("/second"),
    ])
    .unwrap();
    let path_var = path_var.to_str().expect("test path is UTF-8");
    let exists = |path: &std::path::Path| path == std::path::Path::new("/first/thegn");

    assert_eq!(
        path_thegn_note(
            Some(path_var),
            "/first/thegn",
            &exists,
            &|path: &std::path::Path| path.to_path_buf(),
        ),
        None
    );
    assert_eq!(
        path_thegn_note(
            Some(path_var),
            "/current/thegn",
            &exists,
            &|path: &std::path::Path| path.to_path_buf(),
        )
        .as_deref(),
        Some("`thegn` on PATH is /first/thegn, not this binary (/current/thegn)")
    );
    assert_eq!(
        path_thegn_note(
            None,
            "/current/thegn",
            &exists,
            &|path: &std::path::Path| path.to_path_buf(),
        ),
        None
    );
    let resolve = |path: &std::path::Path| {
        if path == std::path::Path::new("/first/thegn") {
            std::path::PathBuf::from("/current/thegn")
        } else {
            path.to_path_buf()
        }
    };
    assert_eq!(
        path_thegn_note(Some(path_var), "/current/thegn", &exists, &resolve),
        None
    );
}

#[cfg(test)]
#[test]
fn controller_id_is_read_not_minted() {
    let state = crate::testenv::IsolatedState::new();
    let path =
        thegn_svc::state_promote::state_root().join(thegn_svc::vps::controller::CONTROLLER_ID_FILE);
    assert_eq!(read_controller_id(), None);
    assert!(!path.exists());

    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "0123456789abcdef0123456789abcdef\n").unwrap();
    assert_eq!(read_controller_id().as_deref(), Some("01234567"));
    drop(state);
}

#[cfg(test)]
#[test]
fn instance_ports_list_model_proxy_only_when_enabled() {
    let mut cfg = Config::default();
    assert_eq!(
        instance_ports(&cfg),
        vec![("thegn serve".into(), cfg.serve.bind.clone())]
    );

    cfg.model_proxy.enabled = true;
    assert_eq!(
        instance_ports(&cfg),
        vec![
            ("thegn serve".into(), cfg.serve.bind.clone()),
            ("model proxy".into(), cfg.model_proxy.listen.clone()),
        ]
    );
}

/// `--json` twin of `system_metrics_report`: one object keyed by family with
/// `available` and, when absent, a `reason`.
fn system_metrics_json(cfg: &Config) -> serde_json::Value {
    let map: serde_json::Map<String, serde_json::Value> = sample_metric_coverage(cfg)
        .into_iter()
        .map(|r| {
            let v = match r.coverage {
                thegn_metrics::Coverage::Available => serde_json::json!({ "available": true }),
                thegn_metrics::Coverage::Absent(reason) => {
                    serde_json::json!({ "available": false, "reason": reason.word() })
                }
            };
            (r.family.key().to_string(), v)
        })
        .collect();
    serde_json::Value::Object(map)
}

fn medium_word(medium: thegn_metrics::NetMedium) -> &'static str {
    match medium {
        thegn_metrics::NetMedium::Ethernet => "ethernet",
        thegn_metrics::NetMedium::Wifi => "wifi",
        thegn_metrics::NetMedium::Unknown => "generic",
    }
}

fn network_path_json(selection: &thegn_metrics::MediumSelection) -> serde_json::Value {
    serde_json::json!({
        "medium": medium_word(selection.medium),
        "interface": selection.iface.as_deref(),
        "reason": selection.reason.word(),
    })
}

fn network_path_report(selection: &thegn_metrics::MediumSelection) {
    let medium = medium_word(selection.medium);
    if let Some(iface) = &selection.iface {
        outln!(
            "  net path      {medium} via {iface} ({})",
            selection.reason.word()
        );
    } else {
        outln!("  net path      {medium} ({})", selection.reason.word());
    }
}

/// Human report: one line per metric family with `available`, or `absent
/// (<reason>)`. Matches exactly what the masthead widgets and monitor tabs show,
/// so a puzzling missing widget has an authoritative explanation here.
fn system_metrics_report(cfg: &Config) {
    outln!("System metrics coverage (this platform + machine)");
    for r in sample_metric_coverage(cfg) {
        let status = match r.coverage {
            thegn_metrics::Coverage::Available => "available".to_string(),
            thegn_metrics::Coverage::Absent(reason) => format!("absent ({})", reason.word()),
        };
        outln!("  {:<13} {}", r.family.key(), status);
    }
    network_path_report(&thegn_metrics::probe_net_path());
    disk_health_report(crate::platform::disk_health(
        std::time::Duration::from_secs(10),
    ));
}

fn disk_health_report(report: crate::platform::DiskHealthReport) {
    outln!("Disk health");
    for line in crate::platform::disk_health_report_lines(report) {
        outln!("{line}");
    }
}

/// One harness's probe: binary on PATH, credential home present, logged-in
/// (auth marker), and a session store on disk. Pure reads only — a probe never
/// launches the harness. Mirrors the provider-seams `Probe` shape.
struct HarnessProbe {
    id: &'static str,
    binary: Option<String>,
    home: Option<std::path::PathBuf>,
    logged_in: bool,
    store_found: bool,
    caps: Vec<&'static str>,
}

fn probe_harness(h: &'static dyn thegn_core::harness::Harness) -> HarnessProbe {
    let binary = thegn_core::util::which_path(h.interactive_command());
    // The effective on-host credential home (only when it already exists) — the
    // same resolution the sandbox carve and usage discovery use.
    let home = thegn_core::account::provider(h.id())
        .and_then(thegn_core::account::effective_config_dir)
        .map(std::path::PathBuf::from);
    let logged_in = match (&home, h.home()) {
        (Some(dir), Some(spec)) => dir.join(spec.auth_marker).exists(),
        _ => false,
    };
    let store_found = match (&home, h.session_layout()) {
        (Some(dir), Some(layout)) => dir.join(layout.store_subdir).is_dir(),
        _ => false,
    };
    HarnessProbe {
        id: h.id(),
        binary,
        home,
        logged_in,
        store_found,
        caps: h.caps().names(),
    }
}

/// Report every registered coding-agent harness: its capabilities and the
/// probe (binary, credential home, login state, session store). The seam's
/// `thegn doctor` surface — "why can't thegn resume/see-usage-for X?" in a
/// glance.
fn harness_report(cfg: &Config) {
    outln!("Coding-agent harnesses ([[agents]] / [usage] providers)");
    for h in thegn_core::harness::HARNESSES {
        let p = probe_harness(*h);
        let caps = if p.caps.is_empty() {
            "(none)".to_string()
        } else {
            p.caps.join(", ")
        };
        outln!("  {:<12} caps: {caps}", p.id);
        outln!(
            "               binary: {}",
            p.binary.as_deref().unwrap_or("MISSING (not on PATH)")
        );
        match &p.home {
            Some(dir) => {
                outln!("               home: {}", dir.display());
                outln!(
                    "               login: {} · session store: {}",
                    if p.logged_in { "yes" } else { "no" },
                    if h.session_layout().is_none() {
                        "n/a"
                    } else if p.store_found {
                        "found"
                    } else {
                        "none"
                    },
                );
            }
            None => outln!("               home: (none — no relocatable credential home)"),
        }
    }
    // What each configured entry actually launches as: harness, model, env
    // overlay keys, permissions — the effective view after resolution, which
    // is what a "why did my worker run the wrong tier" question needs.
    if !cfg.agents.is_empty() {
        outln!("  [[agents]] (effective):");
        for a in &cfg.agents {
            match thegn_core::agent_task::effective_agent(cfg, &a.name, None)
                // A list the harness cannot grant command-scoped refuses the
                // launch (THE-440) — show the entry as INVALID, not as a count.
                .and_then(|e| e.permission_args().map(|_| e))
            {
                Ok(e) => outln!(
                    "    {:<20} harness: {:<8} model: {:<24} env: {} · permissions: {}",
                    a.name,
                    e.harness,
                    e.model.as_deref().unwrap_or("(default)"),
                    if e.env.is_empty() {
                        "(none)".to_string()
                    } else {
                        e.env.keys().cloned().collect::<Vec<_>>().join(",")
                    },
                    e.permissions.len(),
                ),
                Err(why) => outln!("    {:<20} INVALID: {why}", a.name),
            }
        }
    }
    let capability = crate::agent_run::headless_capability();
    if !capability.supported {
        if let Some(reason) = capability.reason.as_deref() {
            outln!("  headless agent handoff: UNSUPPORTED — {reason}");
        } else {
            outln!("  headless agent handoff: UNSUPPORTED");
        }
    } else {
        outln!("  headless agent handoff: supported");
    }
    for row in capability.task_kinds {
        let support = if row.supported {
            "supported"
        } else {
            "unsupported"
        };
        let reason = row
            .reason
            .as_deref()
            .map(|reason| format!(" — {reason}"))
            .unwrap_or_default();
        outln!("    {}: {support}{reason}", row.kind.as_str());
    }
}

fn plugin_trust_rows(cfg: &Config, config_path: &std::path::Path) -> Vec<serde_json::Value> {
    plugin_trust_rows_with(
        cfg,
        config_path,
        &thegn_svc::plugin::sandbox::detect_backend(),
    )
}

/// One row per enabled plugin from the admission decision (THE-536C): a
/// plugin admitted without `trusted_native` is `sandboxed` (containment
/// `bwrap`); one the host cannot sandbox is `refused-untrusted` and its
/// `status` carries the refusal.
fn plugin_trust_rows_with(
    cfg: &Config,
    config_path: &std::path::Path,
    backend: &thegn_svc::plugin::sandbox::Backend,
) -> Vec<serde_json::Value> {
    use thegn_svc::plugin::loader::PluginDecision;
    let config_dir = config_path
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default();
    let admitted = thegn_svc::plugin::loader::admit_with_backend(cfg, &config_dir, backend);
    admitted
        .plugins
        .iter()
        .filter(|entry| entry.plugin.spec.enabled)
        .map(|entry| {
            let plugin = &entry.plugin;
            let status = match &entry.decision {
                PluginDecision::Admitted(_) => "ok".to_string(),
                PluginDecision::RefusedUntrusted(problem) => problem.problem.clone(),
                PluginDecision::Invalid(problems) => problems.first().map_or_else(
                    || "refused: invalid plugin specification".to_string(),
                    |problem| format!("refused: {}", problem.problem),
                ),
                PluginDecision::Disabled => "disabled".to_string(),
            };
            let trust = if plugin.spec.trusted_native {
                "trusted-native"
            } else if matches!(entry.decision, PluginDecision::Admitted(_)) {
                "sandboxed"
            } else {
                "refused-untrusted"
            };
            let source = if let Some(dir) = &plugin.dir {
                let mut source = dir.display().to_string();
                if plugin.trusted_native_ignored {
                    source.push_str(" (trusted_native in plugin.toml ignored)");
                }
                source
            } else {
                "[[plugins]]".to_string()
            };
            serde_json::json!({
                "id": plugin.spec.manifest.id.as_str(),
                "source": source,
                "trust": trust,
                "containment": thegn_svc::plugin::loader::containment(entry),
                "status": status,
                "gated_by": plugin.spec.gated_by(),
            })
        })
        .collect()
}

fn plugins_trust_json(cfg: &Config, config_path: &std::path::Path) -> serde_json::Value {
    serde_json::Value::Array(plugin_trust_rows(cfg, config_path))
}

fn plugins_trust_report(cfg: &Config, config_path: &std::path::Path) {
    outln!("Plugins (capabilities are not a sandbox; platform containment is)");
    let rows = plugin_trust_rows(cfg, config_path);
    if rows.is_empty() {
        let config_dir = config_path
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_default();
        let (all_plugins, _) = thegn_svc::plugin::discover(cfg, &config_dir);
        if all_plugins.is_empty() {
            outln!("  no plugins configured");
        } else {
            outln!("  no enabled plugins ({} configured)", all_plugins.len());
        }
        return;
    }
    for row in rows {
        let gated_by = match row["gated_by"].as_array() {
            Some(values) => values
                .iter()
                .filter_map(serde_json::Value::as_str)
                .collect::<Vec<_>>()
                .join(", "),
            None => String::new(),
        };
        let trust = if row["trust"] == "refused-untrusted" {
            "refused-untrusted (cannot be sandboxed here; see `thegn plugin check`)"
        } else {
            row["trust"].as_str().unwrap_or("")
        };
        outln!(
            "  {}  {}  gated by [{}]  {}",
            row["id"].as_str().unwrap_or(""),
            trust,
            gated_by,
            row["source"].as_str().unwrap_or(""),
        );
        if let Some(status) = row["status"].as_str().filter(|status| *status != "ok") {
            let safe = thegn_core::msg::terminal_safe(status);
            let single_line = safe.replace(['\n', '\r', '\t'], " ");
            let bounded: String = single_line.chars().take(200).collect();
            outln!("    finding: {bounded}");
        }
    }
}

#[cfg(test)]
#[test]
fn plugins_trust_json_reports_native_trust_and_surface_refusal() {
    let spec = |id: &str, capability: &str, trusted_native: bool| {
        toml::from_str::<thegn_core::plugin_api::PluginSpec>(&format!(
            "id = \"{id}\"\nname = \"{id}\"\nversion = \"1\"\napi = \"0.3.0\"\ncapabilities = [\"{capability}\"]\ncommand = [\"true\"]\ntrusted_native = {trusted_native}"
        ))
        .unwrap()
    };
    let cfg = Config {
        plugins: vec![
            spec("trusted", "network:example.com", true),
            spec("refused", "network:example.com", false),
            spec("surface-only", "surface:statusbar", false),
        ],
        ..Default::default()
    };
    let tmp = tempfile::tempdir().unwrap();
    let missing = thegn_svc::plugin::sandbox::Backend::Missing("test: no backend".into());
    let rows = serde_json::Value::Array(plugin_trust_rows_with(
        &cfg,
        &tmp.path().join("config.toml"),
        &missing,
    ));
    assert_eq!(rows[0]["trust"], "trusted-native");
    assert_eq!(rows[0]["containment"], "none");
    assert_eq!(rows[1]["trust"], "refused-untrusted");
    assert_eq!(rows[2]["trust"], "refused-untrusted");
    assert!(
        rows[2]["status"]
            .as_str()
            .unwrap()
            .contains("surface:statusbar")
    );
    assert_eq!(
        rows[1]["gated_by"],
        serde_json::json!(["network:example.com"])
    );

    // With a sandbox backend the surface-only plugin loads sandboxed, while
    // a per-destination network grant stays refused.
    let (backend, containment) = if cfg!(target_os = "macos") {
        (
            thegn_svc::plugin::sandbox::Backend::SandboxExec("/usr/bin/sandbox-exec".into()),
            "sandbox-exec",
        )
    } else {
        (
            thegn_svc::plugin::sandbox::Backend::Bwrap("/usr/bin/bwrap".into()),
            "bwrap",
        )
    };
    let rows = plugin_trust_rows_with(&cfg, &tmp.path().join("config.toml"), &backend);
    assert_eq!(rows[1]["trust"], "refused-untrusted");
    assert!(rows[1]["status"].as_str().unwrap().contains("network:any"));
    assert_eq!(rows[2]["trust"], "sandboxed");
    assert_eq!(rows[2]["containment"], containment);
}

#[cfg(test)]
#[test]
fn plugin_doctor_reports_a_missing_executable() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("missing-plugin");
    let command = serde_json::to_string(&missing.display().to_string()).unwrap();
    let spec = toml::from_str::<thegn_core::plugin_api::PluginSpec>(&format!(
        "id = \"missing\"\nname = \"missing\"\nversion = \"1\"\napi = \"0.3.0\"\ncommand = [{command}]"
    ))
    .unwrap();
    let cfg = Config {
        plugins: vec![spec],
        ..Default::default()
    };
    let rows = plugin_trust_rows_with(
        &cfg,
        &tmp.path().join("config.toml"),
        &thegn_svc::plugin::sandbox::Backend::Missing("test backend".into()),
    );
    assert!(rows.iter().any(|row| {
        row["status"]
            .as_str()
            .is_some_and(|status| status.contains("command not found"))
    }));
}

/// The effective launch view of every `[[agents]]` entry (harness, model, env
/// overlay keys, permissions) — `doctor --json`'s `agents`.
fn agents_json(cfg: &Config) -> serde_json::Value {
    let agents: Vec<serde_json::Value> = cfg
        .agents
        .iter()
        .map(|a| {
            match thegn_core::agent_task::effective_agent(cfg, &a.name, None)
                .and_then(|e| e.permission_args().map(|_| e))
            {
                Ok(e) => serde_json::json!({
                    "name": a.name,
                    "harness": e.harness,
                    "model": e.model,
                    "env_keys": e.env.keys().cloned().collect::<Vec<_>>(),
                    "permissions": e.permissions,
                }),
                Err(why) => serde_json::json!({ "name": a.name, "error": why }),
            }
        })
        .collect();
    serde_json::Value::Array(agents)
}

fn headless_handoff_json(
    capability: &thegn_core::agent_task::HeadlessCapability,
) -> serde_json::Value {
    serde_json::json!(capability)
}

fn harness_json() -> serde_json::Value {
    let rows: Vec<serde_json::Value> = thegn_core::harness::HARNESSES
        .iter()
        .map(|h| {
            let p = probe_harness(*h);
            serde_json::json!({
                "id": p.id,
                "caps": p.caps,
                "binary": p.binary,
                "home": p.home.as_ref().map(|d| d.display().to_string()),
                "logged_in": p.logged_in,
                "session_store": if h.session_layout().is_none() {
                    serde_json::Value::Null
                } else {
                    serde_json::Value::from(p.store_found)
                },
            })
        })
        .collect();
    serde_json::Value::Array(rows)
}

/// The config-resolved `thegn mcp serve` scope ceiling (without the
/// per-invocation `--scopes` flag): global `[mcp.serve]` narrowed by the active
/// profile overlay and the startup worktree's trusted workspace overlay,
/// defaulting to `read` only when every level is absent. Reported so an
/// operator can see what an MCP server would grant before `--scopes` narrows
/// it further.
fn resolved_serve_ceiling_with_worktree(
    cfg: &Config,
    worktree: &std::path::Path,
) -> (
    thegn_core::control::ScopeSet,
    thegn_core::control::ScopeClamp,
) {
    super::mcp::resolve_serve_scopes_for_profile_with_worktree(
        cfg,
        None,
        &thegn_core::profile::name(),
        worktree,
    )
}

fn mcp_serve_scopes_lines_with_worktree(cfg: &Config, worktree: &std::path::Path) -> Vec<String> {
    let (eff, clamp) = resolved_serve_ceiling_with_worktree(cfg, worktree);
    let csv = eff.to_csv();
    vec![
        "MCP serve scopes ([mcp.serve])".to_string(),
        format!(
            "  ceiling       [{}] (clamped by: {})",
            if csv.is_empty() { "none" } else { &csv },
            clamp.as_str()
        ),
        "  note          `--scopes` at invocation intersects this (clamp-only, never widens)"
            .to_string(),
    ]
}

fn mcp_serve_scopes_report(cfg: &Config) {
    let worktree = super::resolve_worktree(None);
    for line in mcp_serve_scopes_lines_with_worktree(cfg, &worktree) {
        outln!("{line}");
    }
}

fn mcp_serve_scopes_json_with_worktree(
    cfg: &Config,
    worktree: &std::path::Path,
) -> serde_json::Value {
    let (eff, clamp) = resolved_serve_ceiling_with_worktree(cfg, worktree);
    serde_json::json!({
        "ceiling": eff.to_csv(),
        "clamped_by": clamp.as_str(),
    })
}

fn mcp_serve_scopes_json(cfg: &Config) -> serde_json::Value {
    let worktree = super::resolve_worktree(None);
    mcp_serve_scopes_json_with_worktree(cfg, &worktree)
}

/// One log sink's identity for the identification block: display name, path,
/// current size (bytes; `None` if absent), and rotation cap in MiB.
pub(crate) struct SinkInfo {
    pub name: &'static str,
    pub path: std::path::PathBuf,
    pub size: Option<u64>,
    pub cap_mb: u64,
    pub stale: Option<bool>,
}

/// The four log sinks doctor + the bundle know about, with their live sizes.
pub(crate) fn log_sinks(cfg: &Config) -> Vec<SinkInfo> {
    let dir = cfg.log.dir_path();
    let size = |p: &std::path::Path| std::fs::metadata(p).ok().map(|m| m.len());
    [
        ("thegn.log", dir.join("thegn.log"), cfg.log.rotation_size_mb),
        (
            "thegn-daemon.log",
            dir.join("thegn-daemon.log"),
            cfg.log.rotation_size_mb,
        ),
        (
            "thegn-stderr.log",
            dir.join("thegn-stderr.log"),
            cfg.log.stderr_cap_mb,
        ),
        (
            "audit.log",
            thegn_core::util::thegn_dir().join("audit.log"),
            cfg.log.stderr_cap_mb,
        ),
    ]
    .into_iter()
    .map(|(name, path, cap_mb)| SinkInfo {
        name,
        size: size(&path),
        stale: log_stale(&path),
        path,
        cap_mb,
    })
    .collect()
}

fn log_stale(path: &std::path::Path) -> Option<bool> {
    let filename = path.file_name()?.to_string_lossy();
    let prefix = format!("{filename}.writer-start.");
    let mut started = None;
    for entry in std::fs::read_dir(path.parent()?).ok()? {
        let Ok(entry) = entry else { continue };
        let entry_name = entry.file_name();
        let Some(_pid) = entry_name
            .to_string_lossy()
            .strip_prefix(&prefix)
            .and_then(|suffix| suffix.split('.').next())
            .and_then(|pid| pid.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(metadata) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            continue;
        }
        let Ok(marker) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(entry.path())
        else {
            continue;
        };
        let live = match marker.try_lock() {
            Err(std::fs::TryLockError::WouldBlock) => true,
            Ok(()) => false,
            Err(std::fs::TryLockError::Error(_)) => false,
        };
        if live && let Ok(modified) = metadata.modified() {
            started =
                Some(started.map_or(modified, |old: std::time::SystemTime| old.min(modified)));
        }
    }
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let started = started?;
    Some(modified < started)
}

/// Daemon liveness for the identification block: reachable (a live heartbeat),
/// stale (a registry row past its TTL — a crashed/wedged daemon), or absent.
/// Version is the daemon's reported `CARGO_PKG_VERSION` when a row exists.
fn daemon_health(cfg: &Config) -> (&'static str, Option<String>) {
    use thegn_core::store::ControlStore;
    let db = match doctor_db() {
        DoctorDb::Ready(db) => db,
        DoctorDb::Absent => return ("no daemon registered", None),
        DoctorDb::OtherSchema { .. } => {
            return (
                daemon_schema_mismatch_state(daemon_endpoint_live(cfg)),
                None,
            );
        }
        DoctorDb::Unavailable(_) => {
            return ("unverified (state DB not read)", None);
        }
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| thegn_core::time_policy::saturating_i64(d.as_millis()))
        .unwrap_or(0);
    let ttl = thegn_svc::control::client::DAEMON_HEARTBEAT_TTL_MS;
    // A live row (fresh heartbeat) under any of this state dir's scope
    // spellings (the hashed `state_scope_identity` daemons register under, then
    // the pre-upgrade raw path) means reachable; else a stale row in any scope
    // means crashed/wedged; else none.
    let all = db.daemons().unwrap_or_default();
    let live = crate::daemon::scope_aliases()
        .into_iter()
        .find_map(|scope| {
            db.live_daemons(&scope, now, ttl)
                .unwrap_or_default()
                .into_iter()
                .next()
        });
    if let Some(row) = live {
        ("reachable", Some(row.version.clone()))
    } else if let Some(row) = all.iter().max_by_key(|r| r.heartbeat_at) {
        (
            "stale (heartbeat past TTL — crashed or wedged)",
            Some(row.version.clone()),
        )
    } else {
        ("no daemon registered", None)
    }
}

fn daemon_endpoint_live(cfg: &Config) -> bool {
    let socket = crate::daemon::socket_path(&cfg.daemon);
    if crate::platform::unix_socket_live(&socket) {
        return true;
    }
    crate::daemon::legacy_socket_state() == crate::daemon::LegacySocketState::Live
}

fn daemon_schema_mismatch_state(endpoint_live: bool) -> &'static str {
    if endpoint_live {
        "unverified (live daemon endpoint; state schema differs)"
    } else {
        "unverified (state DB schema differs; daemon identity unavailable)"
    }
}

#[derive(Debug)]
struct WorktreeCleanupReport {
    mode: &'static str,
    state_db: String,
    candidates: Vec<String>,
    dropped: Vec<String>,
}

impl WorktreeCleanupReport {
    fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "mode": self.mode,
            "state_db": self.state_db,
            "candidates": self.candidates,
            "dropped": self.dropped,
        })
    }

    fn report(&self) {
        outln!("Worktree registry cleanup ({})", self.mode);
        outln!("  state DB      {}", self.state_db);
        outln!("  stale rows    {}", self.candidates.len());
        for worktree in &self.candidates {
            outln!("    {}", escape_path_display(worktree));
        }
        if self.mode == "applied" {
            outln!("  dropped       {}", self.dropped.len());
            for worktree in &self.dropped {
                outln!("    {}", escape_path_display(worktree));
            }
        } else {
            outln!("  run `thegn doctor --fix` to remove proven-stale rows");
        }
    }
}

fn worktree_cleanup_report(cfg: &Config, apply: bool) -> Result<WorktreeCleanupReport> {
    use thegn_core::store::WorkspaceStore as _;

    if apply {
        let path = thegn_core::db::state_db_path();
        if !path.is_file() {
            return Ok(WorktreeCleanupReport {
                mode: "applied",
                state_db: "no database yet".into(),
                candidates: Vec::new(),
                dropped: Vec::new(),
            });
        }
        if thegn_core::db::on_disk_schema_version() != Some(thegn_core::db::SCHEMA_VERSION) {
            return Ok(WorktreeCleanupReport {
                mode: "unavailable",
                state_db: "schema is not current".into(),
                candidates: Vec::new(),
                dropped: Vec::new(),
            });
        }
        let _lock = crate::db_maintain::maintenance_lock_within(std::time::Duration::from_secs(5))?;
        let Some(db) = Db::open_existing_write_at(&path)? else {
            return Ok(WorktreeCleanupReport {
                mode: "applied",
                state_db: "database disappeared before cleanup".into(),
                candidates: Vec::new(),
                dropped: Vec::new(),
            });
        };
        let candidates = stale_worktree_rows(&db, cfg)?;
        let candidate_names: Vec<String> =
            candidates.iter().map(|row| row.worktree.clone()).collect();
        let mut dropped = Vec::new();
        for row in candidates {
            if db.forget_worktree_record_if_unchanged(&row)? {
                dropped.push(row.worktree);
            }
        }
        return Ok(WorktreeCleanupReport {
            mode: "applied",
            state_db: "ok".into(),
            candidates: candidate_names,
            dropped,
        });
    }

    match doctor_db() {
        DoctorDb::Ready(db) => match stale_worktree_rows(&db, cfg) {
            Ok(rows) => Ok(WorktreeCleanupReport {
                mode: "dry-run",
                state_db: "ok".into(),
                candidates: rows.into_iter().map(|row| row.worktree).collect(),
                dropped: Vec::new(),
            }),
            Err(error) => Ok(WorktreeCleanupReport {
                mode: "unavailable",
                state_db: format!("unavailable: {error:#}"),
                candidates: Vec::new(),
                dropped: Vec::new(),
            }),
        },
        other => Ok(WorktreeCleanupReport {
            mode: "dry-run",
            state_db: other.describe(),
            candidates: Vec::new(),
            dropped: Vec::new(),
        }),
    }
}

fn stale_worktree_rows(db: &Db, cfg: &Config) -> Result<Vec<thegn_core::models::WorktreeRow>> {
    stale_worktree_rows_with(db, cfg, &mut |path| cleanup_path_identity(path))
}

/// `stale_worktree_rows` with the path-identity resolver injected. A row is
/// never stale while its checkout directory exists: Git membership, not path
/// prefix, is the evidence. Remote classification uses the caller's effective
/// config, including each repo's ambient env. Every identity is a
/// `canonicalize` walk (several syscalls), so identities are resolved only
/// when needed, and negative registration or Git-listing evidence is
/// revalidated against current identities before a row is classified stale,
/// because a symlink retargeted mid-scan can change a path's identity between
/// rows. Git-listed paths themselves are kept verbatim, so an exact listing
/// match never depends on a cached identity.
fn stale_worktree_rows_with(
    db: &Db,
    cfg: &Config,
    identity: &mut dyn FnMut(&str) -> std::path::PathBuf,
) -> Result<Vec<thegn_core::models::WorktreeRow>> {
    use thegn_core::store::WorkspaceStore as _;

    let workspace_paths: Vec<String> = db
        .workspaces()?
        .into_iter()
        .map(|workspace| workspace.repo_path)
        .collect();
    let mut workspaces: Option<std::collections::HashSet<std::path::PathBuf>> = None;
    let rows = db.worktrees()?;
    let mut git_lists: std::collections::HashMap<String, Option<Vec<String>>> =
        std::collections::HashMap::new();
    let mut stale = Vec::new();

    let mut ambient_cache = std::collections::HashMap::new();
    for row in rows {
        // Remote worktree paths are meaningful only on their remote host.
        if crate::hydrate::row_is_remote_effective(
            db,
            cfg,
            &row.location,
            row.env_name.as_deref(),
            &row.repo_root,
            &mut ambient_cache,
        ) {
            continue;
        }
        let legacy_local = row.location == "local";
        let checkout_missing = match std::fs::metadata(&row.worktree) {
            Ok(metadata) => !metadata.is_dir(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(_) => false,
        };
        if !checkout_missing {
            continue;
        }
        if row.repo_root.is_empty() || legacy_local {
            stale.push(row);
            continue;
        }
        if !git_lists.contains_key(&row.repo_root) {
            let listed = local_git_worktrees(std::path::Path::new(&row.repo_root)).ok();
            git_lists.insert(row.repo_root.clone(), listed);
        }
        match git_lists.get(&row.repo_root) {
            Some(Some(listed)) => {
                // An exact Git-listed path is positive evidence even if the
                // path's identity changed since the listing was captured.
                let mut present = listed.iter().any(|worktree| worktree == &row.worktree);
                if !present {
                    // Revalidate negative membership against current identities
                    // before classifying the checkout as omitted by Git.
                    let path = identity(&row.worktree);
                    present = listed.iter().any(|worktree| identity(worktree) == path);
                }
                if !present {
                    stale.push(row);
                }
            }
            _ => {
                // Listing failed. Only an unregistered repo that is confirmed
                // gone is stale; a registered repo may sit on an unmounted disk.
                let gone = matches!(
                    std::fs::metadata(&row.repo_root),
                    Err(ref error) if error.kind() == std::io::ErrorKind::NotFound
                );
                if !gone {
                    continue;
                }
                let known = workspaces.get_or_insert_with(|| {
                    workspace_paths.iter().map(|path| identity(path)).collect()
                });
                let repo_identity = identity(&row.repo_root);
                let registered = known.contains(&repo_identity)
                    || workspace_paths
                        .iter()
                        .any(|workspace| identity(workspace) == repo_identity);
                if !registered {
                    stale.push(row);
                }
            }
        }
    }
    Ok(stale)
}

fn local_git_worktrees(root: &std::path::Path) -> Result<Vec<String>> {
    thegn_core::util::worktree_entries(root)
        .map(|entries| entries.into_iter().map(|entry| entry.path).collect())
        .ok_or_else(|| anyhow::anyhow!("git worktree list --porcelain -z failed or was malformed"))
}

fn lexical_cleanup_path(path: &str) -> std::path::PathBuf {
    let mut normalized = std::path::PathBuf::new();
    for component in std::path::Path::new(path).components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn cleanup_path_identity(path: &str) -> std::path::PathBuf {
    let path = lexical_cleanup_path(path);
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }
    let mut ancestor = path.as_path();
    while !ancestor.as_os_str().is_empty() {
        if let Ok(canonical) = ancestor.canonicalize() {
            let suffix = path
                .strip_prefix(ancestor)
                .unwrap_or(std::path::Path::new(""));
            return canonical.join(suffix);
        }
        let Some(parent) = ancestor.parent() else {
            break;
        };
        ancestor = parent;
    }
    path
}

#[cfg(test)]
mod worktree_cleanup_tests {
    use super::stale_worktree_rows;
    use thegn_core::config::{Config, EnvConfig, PlacementMode};
    use thegn_core::store::WorkspaceStore as _;

    #[test]
    fn cleanup_identifies_a_missing_legacy_row_without_a_repo_path() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing-checkout");
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree("legacy/tab", "", missing.to_str().unwrap(), "", None, None)
            .unwrap();

        let stale = stale_worktree_rows(&db, &Config::default()).unwrap();

        assert_eq!(
            stale
                .iter()
                .map(|row| row.worktree.as_str())
                .collect::<Vec<_>>(),
            vec![missing.to_str().unwrap()]
        );
    }

    #[test]
    fn cleanup_keeps_an_existing_checkout_of_a_foreign_repo() {
        let dir = tempfile::tempdir().unwrap();
        let checkout = dir.path().join("checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree(
            "foreign/tab",
            "/other/instance/repo",
            checkout.to_str().unwrap(),
            "branch",
            None,
            None,
        )
        .unwrap();

        let stale = stale_worktree_rows(&db, &Config::default()).unwrap();

        assert!(stale.is_empty(), "a live checkout is never stale");
    }

    #[test]
    fn cleanup_keeps_an_existing_checkout_under_a_custom_worktrees_dir() {
        let dir = tempfile::tempdir().unwrap();
        let custom = dir.path().join("custom-wt");
        let checkout = custom.join("tab");
        std::fs::create_dir_all(&checkout).unwrap();
        let cfg = Config {
            worktrees_dir: custom.to_string_lossy().into_owned(),
            ..Config::default()
        };
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree(
            "other/tab",
            "/other/instance/repo",
            checkout.to_str().unwrap(),
            "branch",
            None,
            None,
        )
        .unwrap();

        let stale = stale_worktree_rows(&db, &cfg).unwrap();

        assert!(stale.is_empty());
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture runs a bounded git init outside the event loop"
    )]
    #[test]
    fn cleanup_skips_a_row_whose_repo_ambient_env_is_remote() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let status = thegn_core::util::git_cmd(&repo)
            .args(["init", "-q"])
            .status()
            .unwrap();
        assert!(status.success(), "initialize repository fixture");
        let repo_path = repo.to_string_lossy().into_owned();
        let missing = dir.path().join("remote-only");

        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_workspace(&repo_path, "repo", "repo").unwrap();
        db.set_workspace_env(&repo_path, "ageless").unwrap();
        db.put_worktree(
            "repo/remote",
            &repo_path,
            missing.to_str().unwrap(),
            "remote",
            None,
            None,
        )
        .unwrap();

        let mut cfg = Config::default();
        cfg.env.insert(
            "ageless".into(),
            EnvConfig {
                placement: PlacementMode::Ssh,
                ..Default::default()
            },
        );

        assert!(stale_worktree_rows(&db, &cfg).unwrap().is_empty());
        // Control: the default config sees the row as local and missing.
        assert_eq!(
            stale_worktree_rows(&db, &Config::default()).unwrap().len(),
            1
        );
    }

    #[test]
    fn cleanup_drops_a_missing_checkout_of_an_unregistered_missing_repo() {
        let dir = tempfile::tempdir().unwrap();
        let gone_repo = dir.path().join("gone-repo");
        let missing = dir.path().join("gone-checkout");
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree(
            "gone/tab",
            gone_repo.to_str().unwrap(),
            missing.to_str().unwrap(),
            "branch",
            None,
            None,
        )
        .unwrap();

        let stale = stale_worktree_rows(&db, &Config::default()).unwrap();

        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].worktree, missing.to_string_lossy().into_owned());
    }

    #[test]
    fn cleanup_keeps_a_missing_checkout_of_a_registered_missing_repo() {
        let dir = tempfile::tempdir().unwrap();
        let gone_repo = dir.path().join("gone-repo");
        let gone_repo_path = gone_repo.to_string_lossy().into_owned();
        let missing = dir.path().join("gone-checkout");
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_workspace(&gone_repo_path, "gone", "gone").unwrap();
        db.put_worktree(
            "gone/tab",
            &gone_repo_path,
            missing.to_str().unwrap(),
            "branch",
            None,
            None,
        )
        .unwrap();

        let stale = stale_worktree_rows(&db, &Config::default()).unwrap();

        assert!(stale.is_empty(), "unmounted-disk fail-safe");
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture runs a bounded git init outside the event loop"
    )]
    #[test]
    fn cleanup_drops_a_missing_path_omitted_by_a_successful_git_listing() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let status = thegn_core::util::git_cmd(&repo)
            .args(["init", "-q"])
            .status()
            .unwrap();
        assert!(status.success(), "initialize repository fixture");

        let missing = dir.path().join("removed-worktree");
        let repo_path = repo.to_string_lossy().into_owned();
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_workspace(&repo_path, "repo", "repo").unwrap();
        db.put_worktree(
            "repo/removed",
            &repo_path,
            missing.to_str().unwrap(),
            "removed",
            None,
            None,
        )
        .unwrap();

        let stale = stale_worktree_rows(&db, &Config::default()).unwrap();

        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].worktree, missing.to_string_lossy().into_owned());
    }

    /// Perf regression: path identity is a `canonicalize` walk, and the scan
    /// used to redo it per row for the worktrees dir, the shared repo root and
    /// every entry of that repo's git listing (rows x listed worktrees).
    /// Positive identity results stay cached; negative evidence for a stale
    /// candidate is still revalidated against current identities.
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture runs a bounded git init outside the event loop"
    )]
    #[test]
    fn cleanup_resolves_each_path_identity_once_per_scan() {
        const ROWS: usize = 8;
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let status = thegn_core::util::git_cmd(&repo)
            .args(["init", "-q"])
            .status()
            .unwrap();
        assert!(status.success(), "initialize repository fixture");

        let repo_path = repo.to_string_lossy().into_owned();
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_workspace(&repo_path, "repo", "repo").unwrap();
        for index in 0..ROWS {
            let missing = dir.path().join(format!("removed-{index}"));
            db.put_worktree(
                &format!("repo/removed-{index}"),
                &repo_path,
                missing.to_str().unwrap(),
                &format!("removed-{index}"),
                None,
                None,
            )
            .unwrap();
        }

        let mut calls = 0usize;
        let stale = super::stale_worktree_rows_with(&db, &Config::default(), &mut |path| {
            calls += 1;
            super::cleanup_path_identity(path)
        })
        .unwrap();

        assert_eq!(stale.len(), ROWS, "every missing unlisted row is stale");
        // Per row: its own path, plus the single listed worktree revalidated
        // because the row is a stale candidate. The old scan made 5 per row.
        assert!(
            calls <= ROWS * 2 + 3,
            "path identity resolved {calls} times for {ROWS} rows"
        );
    }

    /// A Git-listed path whose symlink identity changes between the first
    /// missing row and its own row must survive: exact listed paths match
    /// verbatim and negative membership is revalidated against current
    /// identities.
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture runs bounded git commands outside the event loop"
    )]
    #[test]
    fn cleanup_revalidates_git_listing_identity_between_rows() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |args: &[&str]| {
            thegn_core::util::git_cmd(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(args)
                .status()
                .unwrap()
        };
        assert!(run(&["init", "-q", "-b", "main"]).success());
        assert!(run(&["config", "user.name", "Semantic Test"]).success());
        assert!(run(&["config", "user.email", "semantic@example.invalid"]).success());
        assert!(run(&["commit", "-q", "--allow-empty", "-m", "seed"]).success());

        let linked = dir.path().join("2-linked-worktree");
        let linked_arg = linked.to_string_lossy().into_owned();
        assert!(run(&["worktree", "add", "-q", "-b", "feature", &linked_arg]).success());
        std::fs::remove_dir_all(&linked).unwrap();

        let repo_path = repo.to_string_lossy().into_owned();
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_workspace(&repo_path, "repo", "repo").unwrap();
        // The newest row is read first, so the scan order is unlisted, listed,
        // alias.
        for index in (0..3).rev() {
            let path = match index {
                0 => dir.path().join("1-removed-first"),
                1 => linked.clone(),
                _ => dir.path().join("3-alias-feature"),
            };
            db.put_worktree(
                &format!("repo/row-{index}"),
                &repo_path,
                path.to_str().unwrap(),
                &format!("row-{index}"),
                None,
                None,
            )
            .unwrap();
        }
        let alias_arg = dir
            .path()
            .join("3-alias-feature")
            .to_string_lossy()
            .into_owned();

        let mut listed_lookups = 0usize;
        let stale = super::stale_worktree_rows_with(&db, &Config::default(), &mut |path| {
            if path == linked_arg.as_str() {
                listed_lookups += 1;
                std::path::PathBuf::from(if listed_lookups == 1 {
                    "/disk-old/feature"
                } else {
                    "/disk-new/feature"
                })
            } else if path == alias_arg.as_str() {
                std::path::PathBuf::from("/disk-new/feature")
            } else {
                super::cleanup_path_identity(path)
            }
        })
        .unwrap();

        let stale_paths: Vec<&str> = stale.iter().map(|row| row.worktree.as_str()).collect();
        let removed_first = dir
            .path()
            .join("1-removed-first")
            .to_string_lossy()
            .into_owned();
        assert_eq!(stale_paths.len(), 1, "only the unlisted row is stale");
        assert_eq!(stale_paths[0], removed_first.as_str());
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture runs bounded git commands outside the event loop"
    )]
    #[test]
    fn cleanup_keeps_a_registered_newline_path_from_the_nul_listing() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |args: &[&str]| {
            thegn_core::util::git_cmd(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(args)
                .status()
                .unwrap()
        };
        assert!(run(&["init", "-q", "-b", "main"]).success());
        assert!(run(&["config", "user.name", "Semantic Test"]).success());
        assert!(run(&["config", "user.email", "semantic@example.invalid"]).success());
        assert!(run(&["commit", "-q", "--allow-empty", "-m", "seed"]).success());

        let linked = dir.path().join("registered\nworktree");
        let linked_arg = linked.to_string_lossy().into_owned();
        assert!(run(&["worktree", "add", "-q", "-b", "feature", &linked_arg]).success());
        std::fs::remove_dir_all(&linked).unwrap();

        let repo_path = repo.to_string_lossy().into_owned();
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_workspace(&repo_path, "repo", "repo").unwrap();
        db.put_worktree(
            "repo/feature",
            &repo_path,
            &linked_arg,
            "feature",
            None,
            None,
        )
        .unwrap();

        let stale = stale_worktree_rows(&db, &Config::default()).unwrap();

        assert!(
            stale.is_empty(),
            "the exact newline-bearing path is registered"
        );
    }
}

/// The state DB as the read-only diagnostic path in `thegn doctor` may see it: opened read-only, and only when
/// its schema is this build's. Doctor never creates, migrates or prunes it.
pub(super) enum DoctorDb {
    Ready(Db),
    Absent,
    OtherSchema { on_disk: i64, build: i64 },
    Unavailable(String),
}

impl DoctorDb {
    pub(super) fn ready(self) -> Option<Db> {
        match self {
            Self::Ready(db) => Some(db),
            Self::Absent | Self::OtherSchema { .. } | Self::Unavailable(_) => None,
        }
    }

    fn describe(&self) -> String {
        match self {
            Self::Ready(_) => "ok".into(),
            Self::Absent => "no database yet".into(),
            Self::OtherSchema { on_disk, build } if on_disk < build => format!(
                "not read: db v{on_disk} < build v{build} (migrates on the next thegn start)"
            ),
            Self::OtherSchema { on_disk, build } => {
                format!("not read: db v{on_disk} > build v{build} (this build is too old)")
            }
            Self::Unavailable(error) => format!("unavailable: {error}"),
        }
    }
}

pub(super) fn doctor_db() -> DoctorDb {
    match Db::open_read_only_current() {
        Ok(None) => DoctorDb::Absent,
        Err(error) => DoctorDb::Unavailable(format!("{error:#}")),
        // Diagnostics never rely on the per-process integrity memo: this
        // read-only open does a full page scan so corruption is reported here.
        Ok(Some(db)) => match db
            .verify_integrity(&thegn_core::db::state_db_path())
            .map(|()| thegn_core::db::on_disk_schema_version())
        {
            Err(error) => DoctorDb::Unavailable(format!("{error:#}")),
            Ok(Some(on_disk)) if on_disk == thegn_core::db::SCHEMA_VERSION => DoctorDb::Ready(db),
            Ok(Some(on_disk)) => DoctorDb::OtherSchema {
                on_disk,
                build: thegn_core::db::SCHEMA_VERSION,
            },
            Ok(None) => DoctorDb::Unavailable("schema version unreadable".into()),
        },
    }
}

/// The binary a running process is executing, via `/proc/<pid>/exe`.
///
/// No `#[cfg]`: on a platform without procfs the read simply fails and the
/// caller prints "(unknown)", which is the honest answer there.
fn exe_of_pid(pid: i64) -> Option<std::path::PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

/// Print the two facts that distinguish "the rebuild took" from "the rebuild
/// took for the CLI only".
///
/// # Why `--version` is not enough
///
/// On 2026-08-29 a v57 daemon drove a v62 database for hours while both the CLI
/// and the daemon reported `0.1.0-alpha.2` — the crate version had not changed,
/// only the schema and the code had. The decisive facts are the **schema pair**
/// (what the database is at vs what this build expects) and the **binary paths**
/// (whether the daemon is executing the same file the CLI is), so `doctor`
/// prints both.
fn build_parity_lines() {
    let build = thegn_core::db::SCHEMA_VERSION;
    match thegn_core::db::on_disk_schema_version() {
        Some(on_disk) if on_disk == build => {
            outln!("  schema        db v{on_disk} == build v{build}");
        }
        Some(on_disk) if on_disk > build => {
            outln!(
                "  schema        db v{on_disk} > build v{build}  ** THIS BUILD IS TOO OLD — \
                 rebuild/reinstall; it cannot see what the newer build writes **"
            );
        }
        Some(on_disk) => {
            outln!("  schema        db v{on_disk} < build v{build} (migrates on next open)");
        }
        None => outln!("  schema        (no database yet) build v{build}"),
    }
    match Db::open_read_only_current() {
        Ok(Some(db)) => match db.space() {
            Ok(space) => {
                let room = db
                    .file_path()
                    .map(|path| crate::db_maintain::host_room(&path))
                    .unwrap_or_default();
                let step = thegn_core::plan_maintenance(&space, room, 1);
                outln!(
                    "  db space      {} MB ({} MB reclaimable, auto_vacuum {}){}",
                    space.file_bytes().div_ceil(1024 * 1024),
                    space.free_bytes().div_ceil(1024 * 1024),
                    match space.auto_vacuum {
                        thegn_core::AutoVacuum::None => "none",
                        thegn_core::AutoVacuum::Full => "full",
                        thegn_core::AutoVacuum::Incremental => "incremental",
                    },
                    db_space_suffix(step, space.auto_vacuum),
                );
            }
            Err(error) => outln!("  db space      unavailable ({error})"),
        },
        Ok(None) => outln!("  db space      (no database yet)"),
        Err(error) => outln!("  db space      unavailable ({error})"),
    }
    let cli = thegn_core::util::self_exe_path();
    outln!(
        "  cli binary    {}{}",
        cli.as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(unknown)".into()),
        // A binary rebuilt out from under a live process is the root cause of
        // several unrelated-looking failures at once — self-spawn ENOENT, a
        // refused schema migration, a THEGN_BIN no worker can run — so name the
        // condition here rather than leave each symptom to be diagnosed alone.
        if thegn_core::util::self_exe_is_stale() {
            "  (stale: rebuilt or removed since launch — restart thegn)"
        } else {
            ""
        }
    );
    // Every registered daemon's actual executable — a daemon still running an
    // older build is invisible in its reported version but obvious here.
    use thegn_core::store::ControlStore;
    let Some(db) = doctor_db().ready() else {
        return;
    };
    for d in db.daemons().unwrap_or_default() {
        let exe = exe_of_pid(d.pid);
        let same = match (&cli, &exe) {
            (Some(a), Some(b)) => {
                if a == b {
                    "  (same as CLI)"
                } else {
                    "  ** DIFFERENT FROM THE CLI — restart the daemon from this build **"
                }
            }
            _ => "",
        };
        outln!(
            "  daemon binary {}{same}",
            exe.map(|p| p.display().to_string())
                .unwrap_or_else(|| format!("(pid {} — unreadable)", d.pid))
        );
    }
}

/// The `db space` doctor line's suffix for the planner's step: what thegn
/// does next on its own, or the one case that needs the user.
fn db_space_suffix(
    step: thegn_core::MaintenanceStep,
    auto_vacuum: thegn_core::AutoVacuum,
) -> std::borrow::Cow<'static, str> {
    use thegn_core::MaintenanceStep;
    match step {
        MaintenanceStep::Convert => "; converts automatically at the next idle pass".into(),
        MaintenanceStep::TooLargeForAuto { .. } => "; run 'thegn db vacuum'".into(),
        MaintenanceStep::LowDisk { need_bytes, .. } => format!(
            "; needs {} MB free to compact",
            need_bytes.div_ceil(1024 * 1024)
        )
        .into(),
        MaintenanceStep::Incremental { .. } | MaintenanceStep::Nothing
            if auto_vacuum == thegn_core::AutoVacuum::Incremental =>
        {
            "; auto-maintained".into()
        }
        MaintenanceStep::Incremental { .. } | MaintenanceStep::Nothing => "".into(),
    }
}

/// Which thegn instance this is: the paths and resources that tell a stable
/// and a dev instance apart on one machine. Read-only path resolution: never
/// fails.
struct InstanceInfo {
    binary: String,
    build: String,
    config_dir: String,
    state_dir: String,
    thegn_dir: String,
    channel: String,
    daemon_socket: String,
    runtime_dir: String,
    controller_id: Option<String>,
    ports: Vec<(String, String)>,
    notes: Vec<String>,
}

const INSTANCE_SHARED: [&str; 2] = ["thegn.slice CPU/memory cap", "keyring service \"thegn\""];

fn clean_instance_value(text: &str) -> String {
    text.chars()
        .filter(|character| !character.is_control())
        .take(160)
        .collect()
}

/// A note when this shell is a pane of another instance: its
/// `THEGN_CONTROL_SOCKET` is set and is not this binary's daemon socket.
fn pane_instance_note(pane_socket: Option<&str>, own_socket: &str) -> Option<String> {
    let pane_socket = pane_socket.filter(|socket| !socket.is_empty())?;
    if pane_socket == own_socket {
        return None;
    }
    Some(format!(
        "this shell is a pane of another thegn instance (control socket {}); this binary uses {}: in a dev pane run thegn-dev",
        clean_instance_value(pane_socket),
        clean_instance_value(own_socket),
    ))
}

/// The first `thegn` on `path_var` that `exists` accepts, when it is not
/// `current_exe`.
fn path_thegn_note(
    path_var: Option<&str>,
    current_exe: &str,
    exists: &dyn Fn(&std::path::Path) -> bool,
    resolve: &dyn Fn(&std::path::Path) -> std::path::PathBuf,
) -> Option<String> {
    let path_var = path_var.filter(|path| !path.is_empty())?;
    let path = std::env::split_paths(path_var)
        .map(|directory| directory.join("thegn"))
        .find(|path| exists(path))?;
    if resolve(&path) == resolve(std::path::Path::new(current_exe)) {
        return None;
    }
    Some(format!(
        "`thegn` on PATH is {}, not this binary ({})",
        clean_instance_value(&path.display().to_string()),
        clean_instance_value(current_exe),
    ))
}

fn read_controller_id() -> Option<String> {
    let new =
        thegn_svc::state_promote::state_root().join(thegn_svc::vps::controller::CONTROLLER_ID_FILE);
    let legacy = thegn_core::util::thegn_dir().join(thegn_svc::vps::controller::CONTROLLER_ID_FILE);
    for path in [new, legacy] {
        let Ok(value) = std::fs::read_to_string(path) else {
            continue;
        };
        let value = value.trim();
        if value.len() == 32
            && value
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Some(value[..8].to_string());
        }
    }
    None
}

fn wayland_note(
    display: Option<&str>,
    runtime_dir: Option<&str>,
    exists: &dyn Fn(&std::path::Path) -> bool,
) -> Option<String> {
    let display = display.filter(|display| !display.is_empty())?;
    let runtime_dir = runtime_dir.filter(|runtime_dir| !runtime_dir.is_empty())?;
    if !std::path::Path::new(display).is_relative() {
        return None;
    }
    let socket = std::path::Path::new(runtime_dir).join(display);
    if exists(&socket) {
        return None;
    }
    let display = display
        .chars()
        .filter(|character| !character.is_control())
        .take(120)
        .collect::<String>();
    let runtime_dir = runtime_dir
        .chars()
        .filter(|character| !character.is_control())
        .take(120)
        .collect::<String>();
    Some(format!(
        "WAYLAND_DISPLAY={display} is not under XDG_RUNTIME_DIR={runtime_dir}: wl-copy and wl-paste fail in this instance; start it with 'just devel' (which exports an absolute WAYLAND_DISPLAY) or set an absolute WAYLAND_DISPLAY"
    ))
}

fn instance_ports(cfg: &Config) -> Vec<(String, String)> {
    let mut ports = vec![("thegn serve".to_string(), cfg.serve.bind.clone())];
    if cfg.model_proxy.enabled {
        ports.push(("model proxy".to_string(), cfg.model_proxy.listen.clone()));
    }
    ports
}

fn instance_info(cfg: &Config) -> InstanceInfo {
    let binary = std::env::current_exe()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|error| format!("(unknown: {error})"));
    let channel = crate::channel_state::current().as_str().to_string();
    let runtime = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|value| !value.is_empty());
    let daemon_socket = crate::daemon::socket_path(&cfg.daemon)
        .display()
        .to_string();
    let build = crate::diag::identity(&channel)
        .build
        .map(|build| format!("{} ({build})", env!("CARGO_PKG_VERSION")))
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    let notes = wayland_note(
        std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
        runtime.as_deref(),
        &|path| path.exists(),
    )
    .into_iter()
    .chain(pane_instance_note(
        std::env::var("THEGN_CONTROL_SOCKET").ok().as_deref(),
        &daemon_socket,
    ))
    .chain(path_thegn_note(
        std::env::var("PATH").ok().as_deref(),
        &binary,
        &|path| path.exists(),
        &|path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()),
    ))
    .chain(crate::channel_state::ignored_env_note())
    .collect();
    InstanceInfo {
        binary,
        build,
        config_dir: thegn_core::util::thegn_config_dir().display().to_string(),
        state_dir: thegn_core::util::xdg_state_home()
            .join("thegn")
            .display()
            .to_string(),
        thegn_dir: thegn_core::util::thegn_dir().display().to_string(),
        channel,
        daemon_socket,
        runtime_dir: runtime.unwrap_or_else(|| "(unset)".to_string()),
        controller_id: read_controller_id(),
        ports: instance_ports(cfg),
        notes,
    }
}

/// Human `doctor` block for `instance_info`.
fn instance_report(cfg: &Config) {
    let info = instance_info(cfg);
    let coherence = instance_coherence_status();
    outln!("Instance");
    outln!("  binary        {}", info.binary);
    outln!("  build         {}", info.build);
    outln!("  config dir    {}", info.config_dir);
    outln!("  state dir     {}", info.state_dir);
    outln!("  THEGN_DIR     {}", info.thegn_dir);
    outln!("  channel       {}", info.channel);
    outln!("  daemon socket {}", info.daemon_socket);
    outln!("  runtime dir   {}", info.runtime_dir);
    outln!("Instance coherence");
    outln!("  {}", coherence);
    match info.controller_id {
        Some(id) => outln!("  controller id  {id}… (sandboxes this instance created carry it)"),
        None => outln!("  controller id  (none yet)"),
    }
    for (label, addr) in &info.ports {
        outln!("  port {label} {addr}");
    }
    outln!(
        "  shared with other instances on this machine: {}, {}",
        INSTANCE_SHARED[0],
        INSTANCE_SHARED[1]
    );
    for note in &info.notes {
        outln!("  note {note}");
    }
    outln!("");
}

/// `doctor --json` `instance` object for `instance_info`.
fn instance_json(cfg: &Config) -> serde_json::Value {
    let info = instance_info(cfg);
    serde_json::json!({
        "binary": info.binary,
        "build": info.build,
        "config_dir": info.config_dir,
        "state_dir": info.state_dir,
        "thegn_dir": info.thegn_dir,
        "channel": info.channel,
        "daemon_socket": info.daemon_socket,
        "runtime_dir": info.runtime_dir,
        "controller_id": info.controller_id,
        "ports": info
            .ports
            .into_iter()
            .map(|(use_, addr)| serde_json::json!({ "use": use_, "addr": addr }))
            .collect::<Vec<_>>(),
        "shared": INSTANCE_SHARED,
        "notes": info.notes,
        "coherence": instance_coherence_status(),
    })
}

fn instance_coherence_status() -> String {
    crate::instance_coherence_status()
}

/// The newest daemon exit in the always-on lifecycle record (THE-4618).
fn last_daemon_exit() -> Option<crate::daemon::lifecycle_record::Record> {
    use crate::daemon::lifecycle_record as record;
    record::last_exit(&record::read())
}

fn last_daemon_exit_line() -> String {
    last_daemon_exit().map_or_else(
        || "(none recorded)".to_string(),
        |exit| crate::daemon::lifecycle_record::describe(&exit),
    )
}

/// Report thegn's own identity: version, channel, build, OS, the daemon's
/// version + reachability, the `[log]` sinks with sizes/caps, and recent crash
/// reports — the first questions any bug report needs answered.
fn identification_report_with_daemon(cfg: &Config, daemon: (&'static str, Option<String>)) {
    let id = crate::diag::identity(crate::channel_state::current().as_str());
    outln!("Installation");
    outln!("  version       {}", id.version);
    outln!("  channel       {}", id.channel);
    outln!(
        "  build         {}",
        id.build.as_deref().unwrap_or("(unknown)")
    );
    outln!("  os/arch       {}/{}", id.os, id.arch);
    let (dstate, dver) = daemon;
    outln!(
        "  daemon        {} (version {})",
        dstate,
        dver.as_deref().unwrap_or("unknown")
    );
    outln!("  last exit     {}", last_daemon_exit_line());
    outln!("  run id        {}", thegn_core::diagnostics::run_id());
    build_parity_lines();
    outln!("");
    outln!("Logs ([log])");
    outln!("  level         {}", cfg.log.level.as_str());
    outln!("  dir           {}", cfg.log.dir_path().display());
    for s in log_sinks(cfg) {
        let size = s
            .size
            .map(|b| format!("{:.1} KiB", b as f64 / 1024.0))
            .unwrap_or_else(|| "(absent)".into());
        let stale = match (s.name, s.stale) {
            ("thegn.log" | "thegn-daemon.log", Some(true)) => " (stale: predates the live writer)",
            ("thegn.log" | "thegn-daemon.log", Some(false)) => "",
            ("thegn.log" | "thegn-daemon.log", None) => " (writer start unavailable)",
            (_, _) => "",
        };
        outln!(
            "  {:<14} {size} (cap {} MiB){stale}  {}",
            s.name,
            s.cap_mb,
            s.path.display()
        );
    }
    let reports = thegn_core::diagnostics::list_reports();
    let unack = thegn_core::diagnostics::unacknowledged_reports().len();
    outln!("");
    outln!("Crash reports ([diagnostics])");
    outln!(
        "  dir           {}",
        thegn_core::diagnostics::crash_dir().display()
    );
    if reports.is_empty() {
        outln!("  reports       (none)");
    } else {
        outln!(
            "  reports       {} retained, {unack} unacknowledged",
            reports.len()
        );
        for p in reports.iter().rev().take(5) {
            outln!(
                "                {}",
                p.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            );
        }
    }
}

/// The identification block for `--json`.
fn identification_json_with_daemon(
    cfg: &Config,
    daemon: (&'static str, Option<String>),
) -> serde_json::Value {
    let id = crate::diag::identity(crate::channel_state::current().as_str());
    let (dstate, dver) = daemon;
    let sinks: Vec<serde_json::Value> = log_sinks(cfg)
        .into_iter()
        .map(|s| {
            serde_json::json!({
                "name": s.name,
                "path": s.path.display().to_string(),
                "size_bytes": s.size,
                "cap_mb": s.cap_mb,
                "stale": s.stale,
                "writer_start_available": s.stale.is_some(),
            })
        })
        .collect();
    let reports: Vec<String> = thegn_core::diagnostics::list_reports()
        .iter()
        .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .collect();
    serde_json::json!({
        "version": id.version,
        "channel": id.channel,
        "build": id.build,
        "os": id.os,
        "arch": id.arch,
        "run_id": thegn_core::diagnostics::run_id(),
        "daemon": { "state": dstate, "version": dver },
        "last_daemon_exit": last_daemon_exit(),
        "log": {
            "level": cfg.log.level.as_str(),
            "dir": cfg.log.dir_path().display().to_string(),
            "sinks": sinks,
        },
        "crash": {
            "dir": thegn_core::diagnostics::crash_dir().display().to_string(),
            "reports": reports,
            "unacknowledged": thegn_core::diagnostics::unacknowledged_reports().len(),
        },
    })
}

/// The full `doctor --json` report, reused by `thegn doctor bundle`. Recomputes
/// terminal detection so it is standalone. The bundle is a support archive
/// meant for pasting, so it always uses the redacted identity view
/// ([`IdentityDetail::Redacted`]); `thegn doctor --full` is the interactive
/// opt-in. This compatibility wrapper keeps the existing bundle/tests API for
/// callers that use the default (redacted) path.
#[cfg(test)]
pub(crate) fn doctor_json(cfg: &Config) -> serde_json::Value {
    let path = thegn_core::config::Config::path();
    let health = super::config_health::collect(&path, None);
    doctor_json_with_health_and_overrides_and_legacy(
        cfg,
        &health,
        &[],
        Some("absent"),
        IdentityDetail::Redacted,
    )
}

/// The redacted [`IdentityDetail::Redacted`] view, used by `thegn doctor
/// bundle`: the archive is written to be shared, so it never carries the
/// tailnet name or control URL verbatim.
pub(crate) fn doctor_json_with_health(cfg: &Config, health: &ConfigHealth) -> serde_json::Value {
    doctor_json_with_health_and_overrides(cfg, health, &[], IdentityDetail::Redacted)
}

fn doctor_json_with_health_and_overrides(
    cfg: &Config,
    health: &ConfigHealth,
    cli_overrides: &[String],
    detail: IdentityDetail,
) -> serde_json::Value {
    doctor_json_with_health_and_overrides_and_legacy(cfg, health, cli_overrides, None, detail)
}

fn doctor_json_with_health_and_overrides_and_legacy(
    cfg: &Config,
    health: &ConfigHealth,
    cli_overrides: &[String],
    legacy_state_override: Option<&str>,
    detail: IdentityDetail,
) -> serde_json::Value {
    doctor_json_with_health_and_overrides_and_legacy_and_persistence(
        cfg,
        DoctorJsonContext {
            health,
            cli_overrides,
            legacy_state_override,
            detail,
            ssh_persistence: ssh_persistence_unverified(cfg),
            daemon: daemon_health(cfg),
            bridge: crate::bridge_sup::LocalBridgeReport::probe(),
        },
    )
}

struct DoctorJsonContext<'a> {
    health: &'a ConfigHealth,
    cli_overrides: &'a [String],
    legacy_state_override: Option<&'a str>,
    detail: IdentityDetail,
    ssh_persistence: serde_json::Value,
    daemon: (&'static str, Option<String>),
    bridge: crate::bridge_sup::LocalBridgeReport,
}

fn doctor_json_with_health_and_overrides_and_legacy_and_persistence(
    cfg: &Config,
    context: DoctorJsonContext<'_>,
) -> serde_json::Value {
    let DoctorJsonContext {
        health,
        cli_overrides,
        legacy_state_override,
        detail,
        ssh_persistence,
        daemon,
        bridge,
    } = context;
    let env = TermEnv::from_env();
    let detected = thegn_core::termcaps::detect(&env);
    let resolved = crate::run::resolve_termcaps(cfg);
    let probe = crate::probe::probe_outer_terminal_cli();
    let probed = crate::run::resolve_termcaps_with_probe(cfg, probe.as_ref());
    let update_enabled = cfg
        .update
        .check_enabled(crate::channel_state::current() == thegn_core::channel::Channel::Dev);
    let update_notice = crate::update_notice::cached_notice(update_enabled);
    let update_check_result = crate::update_notice::cached_check_result(update_enabled);
    serde_json::json!({
        "instance": instance_json(cfg),
        "runtime_exposure": super::doctor_exposure::json(cfg),
        "identification": identification_json_with_daemon(cfg, daemon),
        "channel": channel_json(),
        "update": update_notice.as_ref().map(|notice| serde_json::json!({
            "available": format!("thegn {} is available", notice.version),
            "version": notice.version,
            "upgrade": notice.command,
        })),
        "update_check": {
            "enabled": update_enabled,
            "available": update_notice.is_some(),
            "result": if update_enabled {
                update_check_result.unwrap_or("not checked")
            } else {
                "disabled"
            },
        },
        "completions": completions_json(),
        "core_deps": core_deps_json(),
        "env": {
            "TERM": env.term,
            "COLORTERM": env.colorterm,
            "TERM_PROGRAM": env.term_program,
            "TERM_PROGRAM_VERSION": env.term_program_version,
            "LC_TERMINAL": env.lc_terminal,
            "VTE_VERSION": env.vte_version,
            "NO_COLOR": env.no_color,
            "WT_SESSION": env.wt_session,
            "LANG": env.lang,
            "LC_ALL": env.lc_all,
            "LC_CTYPE": env.lc_ctype,
        },
        "config": {
            "color": cfg.theme.color.as_str(),
            "glyphs": cfg.theme.glyphs.as_str(),
            "agent_glyphs": cfg.theme.agent_glyphs.as_str(),
            "undercurl": cfg.theme.undercurl.as_str(),
        },
        "config_health": health.json(),
        "path_setting_warnings": path_setting_warnings_json(cfg),
        "detected": caps_json(&detected),
        "resolved": caps_json(&resolved),
        "probe": probe.as_ref().map(|p| serde_json::json!({
            "responded": p.responded,
            "terminal": p.terminal_name,
            "modern": p.modern,
        })),
        "resolved_with_probe": caps_json(&probed),
        // Kept out of the `probe` object above so the three states survive a
        // skipped probe: `true` / `false` / `null` (unknown ⇒ assume it works).
        "keyboard": {
            "modify_other_keys": probe.as_ref().and_then(|p| p.modify_other_keys),
            "kitty_keyboard": probe.as_ref().and_then(|p| p.kitty_keyboard),
            "ctrl_digits_reportable": probe.as_ref().and_then(|p| p.ctrl_digit_reportable()),
        },
        "sandbox": sandbox_json(cfg),
        "execution_placement": super::doctor_placement::json(),
        "replay": {
            "enabled": cfg.replay.enabled,
            "max_bytes_per_pane": cfg.replay.max_bytes_per_pane,
            "max_duration_secs": cfg.replay.max_duration_secs,
            "persist": cfg.replay.persist,
        },
        "usage_gauge": usage_gauge_json(cfg),
        "ssh_persistence": ssh_persistence,
        "compiler_cache": crate::build_cache::sandbox_cache_doctor_json(
            cfg,
            Some(health.main_path.clone()),
            cli_overrides,
        ),
        "toolchain": toolchain_json(cfg),
        "devcontainer": devcontainer_json(cfg),
        "preview_renderers": preview_renderers_json(),
        "vercel": vercel_json(cfg),
        "share_teardowns": super::doctor_share::json(),
        "remote_sandbox": remote_sandbox_json(cfg),
        "provider_cache": provider_cache_json(cfg),
        "workers": worker_doctor_json(&worker_doctor(cfg)),
        "codex_cloud_exec": thegn_svc::codex_cloud_probe::probe_codex_cloud_exec().to_json(),
        "worker_readiness": worker_readiness_json(cfg),
        "remote_live": super::doctor_remote::json(cfg),
        "dumbpipe": thegn_core::util::which_path("dumbpipe"),
        "builders": builder_status_json(cfg, &ssh_persistence),
        "warm_pool": warm_pool_json(cfg),
        "merge_gate_quarantines": crate::integrate::gate_quarantines().iter().map(|(path, reason)| serde_json::json!({
            "path": path.display().to_string(),
            "reason": reason,
        })).collect::<Vec<_>>(),
        "host_execution": thegn_core::gate::host_execution_json(),
        "resident_bridge": bridge.json(),
        "managed_tools": managed_tools_json(cfg),
        "mcp_servers": mcp_servers_json(cfg),
        "network": network_json(cfg),
        "providers": providers_json(cfg, detail),
        "sound": crate::notification_sound::SoundRuntime::report(&cfg.notifications.sound),
        "merge_guard": merge_guard_json(cfg),
        "mobile_access": mobile_access_json(cfg),
        "lsp": lsp_json(cfg),
        "system_metrics": system_metrics_json(cfg),
        "monitor_collectors": monitor_collectors_json(),
        "network_path": network_path_json(&thegn_metrics::probe_net_path()),
        "source_control": source_control_json(cfg),
        "harnesses": harness_json(),
        "agents": agents_json(cfg),
        "headless_agent_handoff": headless_handoff_json(&crate::agent_run::headless_capability()),
        "skills": super::skills_doctor::inspect(cfg, &super::resolve_worktree(None)),
        "lead_readiness": super::doctor_lead::json(&super::doctor_lead::inspect(cfg)),
        "mcp_serve": mcp_serve_scopes_json(cfg),
        "model_proxy": model_proxy_json(cfg),
        "local_control": local_control_security_json_with_legacy_state(cfg, legacy_state_override),
        "remote_control": remote_control_transport_json(cfg),
        "headless_posture": super::doctor_posture::json(cfg),
        "lifecycle_hooks": lifecycle_hooks_json(cfg),
        "worktree_identity": worktree_identity_json(),
        "calendar_diagnostics": calendar_diagnostics_json(cfg),
        "control_surface_coverage": crate::cmd::api::coverage_json(
            &crate::cmd::api::coverage_report(),
        ),
    })
}

fn usage_gauge_json(cfg: &Config) -> serde_json::Value {
    serde_json::json!({
        "enabled": cfg.usage.enabled,
        "opted_in": cfg.usage.allow_network,
        "allow_network": cfg.usage.allow_network,
        "readiness": if !cfg.usage.enabled { "disabled" } else if cfg.usage.allow_network { "network_opted_in" } else { "local_only" },
    })
}

/// Report lifecycle-hook sources without exposing command text. Repo hooks are
/// read only for the diagnostic surface; execution still goes through the
/// normal trust-gated resolver.
fn lifecycle_hooks_json(cfg: &Config) -> serde_json::Value {
    let repo_root = current_repo_root();
    let repo_hooks = repo_root
        .as_deref()
        .and_then(thegn_core::config::load_repo_hooks)
        .map(|(hooks, _)| hooks)
        .unwrap_or_default();
    let db = doctor_db().ready();
    let resolved = repo_root
        .as_deref()
        .map(|root| crate::worktree_lifecycle::resolve(cfg, root, db.as_ref()));

    let events = HookEvent::ALL
        .into_iter()
        .map(|event| {
            let global = cfg.hooks.entries(event).len();
            let workspace = cfg
                .workspace
                .values()
                .map(|w| w.hooks.entries(event).len())
                .sum::<usize>();
            let repo = repo_hooks.entries(event).len();
            let trust = if repo == 0 {
                "none"
            } else if db.is_none() {
                "unknown (state DB unavailable)"
            } else if resolved.as_ref().is_some_and(|r| {
                r.pending
                    .iter()
                    .any(|request| request.key == format!("hooks.{}", event.as_str()))
            }) {
                "pending"
            } else {
                "approved"
            };
            (
                event.as_str().to_string(),
                serde_json::json!({
                    "global": global,
                    "workspace": workspace,
                    "repo": repo,
                    "repo_trust": trust,
                }),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    serde_json::json!({
        "repo": repo_root.map(|root| root.display().to_string()),
        "events": events,
    })
}

/// Registry rows quarantined because several worktrees claim one legacy tab
/// name (THE-516). Such a worktree is left exactly where it is, but it is not
/// routed by that tab, so it must be REPORTED — `thegn doctor` is the durable
/// surface for it (the TUI shows a one-line notice at launch).
fn worktree_identity_json() -> serde_json::Value {
    match doctor_db() {
        DoctorDb::Ready(db) => match db.quarantined_worktree_rows() {
            Ok(rows) => serde_json::json!({
                "state_db": "ok",
                "quarantined": rows
                    .into_iter()
                    .map(|(worktree, reason)| serde_json::json!({
                        "worktree": worktree,
                        "reason": reason,
                    }))
                    .collect::<Vec<_>>(),
            }),
            Err(error) => serde_json::json!({
                "state_db": format!("unavailable: {error}"),
                "quarantined": Vec::<serde_json::Value>::new(),
            }),
        },
        other => serde_json::json!({
            "state_db": other.describe(),
            "quarantined": Vec::<serde_json::Value>::new(),
        }),
    }
}

/// One quarantined worktree row. The path is a directory name taken from disk
/// and the reason quotes a tab name, so both stay on one terminal line with
/// control characters escaped, as the registry cleanup rows are.
fn quarantined_worktree_line(worktree: &str, reason: &str) -> String {
    format!(
        "    {}  ({})",
        escape_path_display(worktree),
        escape_path_display(reason)
    )
}

#[cfg(test)]
#[test]
fn quarantined_worktree_line_escapes_terminal_controls() {
    let line = quarantined_worktree_line(
        "/work/repo\u{1b}[2J\rspoof",
        "tab `x\n  quarantined   none` is claimed twice",
    );
    assert!(!line.chars().any(char::is_control), "{line:?}");
    assert!(line.contains("/work/repo") && line.contains("is claimed twice"));
    assert_eq!(
        quarantined_worktree_line("/work/repo.feature", "legacy tab name collision"),
        "    /work/repo.feature  (legacy tab name collision)"
    );
}

fn worktree_identity_report() {
    let report = worktree_identity_json();
    outln!("Worktree identity");
    let rows = report["quarantined"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if let Some(state) = report["state_db"].as_str()
        && state != "ok"
    {
        outln!("  state DB      {state}");
        return;
    }
    if rows.is_empty() {
        outln!("  quarantined   none");
        return;
    }
    outln!("  quarantined   {} worktree(s)", rows.len());
    for row in rows {
        outln!(
            "{}",
            quarantined_worktree_line(
                row["worktree"].as_str().unwrap_or_default(),
                row["reason"].as_str().unwrap_or_default(),
            )
        );
    }
    outln!(
        "  resolve       rename one branch from the sidebar (or `git -C <repo> branch -m`) \
         or remove one checkout with `thegn wt rm`; the tab is re-keyed on the next launch"
    );
}

/// Last persisted calendar parser diagnostics per configured account (THE-468). Read-only: never creates or migrates the state DB.
fn calendar_diagnostics_json(cfg: &Config) -> serde_json::Value {
    use thegn_core::store::CalendarStore as _;

    match doctor_db() {
        DoctorDb::Ready(db) => match db.calendar_diagnostics() {
            Ok(rows) => serde_json::json!({
                "state_db": "ok",
                "accounts": rows
                    .into_iter()
                    .filter(|row| cfg.calendar.accounts.iter().any(|account| account.name == row.account))
                    .map(|row| serde_json::json!({
                        "account": row.account,
                        "quarantined_events": row.counts.quarantined_events,
                        "unresolved_zones": row.counts.unresolved_zones,
                        "other": row.counts.other,
                        "overflow": row.counts.overflow,
                        "recorded_at": row.recorded_at,
                    }))
                    .collect::<Vec<_>>(),
            }),
            Err(error) => serde_json::json!({
                "state_db": format!("unavailable: {error}"),
                "accounts": Vec::<serde_json::Value>::new(),
            }),
        },
        other => serde_json::json!({
            "state_db": other.describe(),
            "accounts": Vec::<serde_json::Value>::new(),
        }),
    }
}

fn calendar_diagnostics_report(cfg: &Config) {
    let report = calendar_diagnostics_json(cfg);
    outln!("Calendar diagnostics");
    let Some(state) = report["state_db"].as_str() else {
        outln!("  state DB      unavailable");
        return;
    };
    if state != "ok" {
        outln!("  state DB      {state}");
        return;
    }
    let Some(rows) = report["accounts"].as_array() else {
        outln!("  last pages    no diagnostics recorded");
        return;
    };
    if rows.is_empty() {
        outln!("  last pages    no diagnostics recorded");
        return;
    }
    for row in rows {
        let account = row["account"].as_str().unwrap_or("");
        let name = thegn_core::calendar::display::DisplayText::new(
            account,
            thegn_core::calendar::display::Field::Calendar,
        );
        let quarantined = row["quarantined_events"].as_i64().unwrap_or(0);
        let zones = row["unresolved_zones"].as_i64().unwrap_or(0);
        let other = row["other"].as_i64().unwrap_or(0);
        let overflow = row["overflow"].as_i64().unwrap_or(0);
        let total = quarantined
            .saturating_add(zones)
            .saturating_add(other)
            .saturating_add(overflow);
        outln!(
            "  {}  {} problem(s) on the last page (quarantined {}, unknown time zone {}, other {}, overflow {})",
            name.as_str(),
            total,
            quarantined,
            zones,
            other,
            overflow
        );
    }
}

fn lifecycle_hooks_report(cfg: &Config) {
    let report = lifecycle_hooks_json(cfg);
    outln!("Lifecycle hooks ([hooks])");
    if let Some(repo) = report["repo"].as_str() {
        outln!("  repo          {repo}");
    } else {
        outln!("  repo          (not inside a repository)");
    }
    for event in HookEvent::ALL {
        let row = &report["events"][event.as_str()];
        outln!(
            "  {:<13} global={} workspace={} repo={} trust={}",
            event.as_str(),
            row["global"],
            row["workspace"],
            row["repo"],
            row["repo_trust"].as_str().unwrap_or("unknown"),
        );
    }
}

/// Reports the model proxy: a single quiet line when disabled, else enabled
/// state, listen (warning when non-loopback), reachability, and per-provider
/// kind + SecretRef resolvability (never values).
fn model_proxy_report(cfg: &Config) {
    use thegn_core::seam::Kind;
    let mp = &cfg.model_proxy;
    if !mp.enabled {
        outln!("Model proxy ([model_proxy])  disabled");
        outln!(
            "  tgproxy       {}",
            crate::model_proxy_daemon::tgproxy_report()
        );
        return;
    }
    outln!("Model proxy ([model_proxy])");
    outln!(
        "  tgproxy       {}",
        crate::model_proxy_daemon::tgproxy_report()
    );
    for line in model_proxy_listen_lines(mp) {
        outln!("{line}");
    }
    match crate::model_proxy_daemon::probe_up(mp) {
        Ok(reachable) => outln!("  reachable     {}", yn(reachable)),
        Err(error) => outln!("  reachability error: {error:#}"),
    }
    outln!("  routing       {}", mp.routing.as_str());
    outln!("  usage_aware   {}", yn(mp.usage_aware));
    outln!("  providers     {}", mp.providers.len());
    for p in &mp.providers {
        let kind_note = if p.kind.is_reserved() {
            " (reserved — not routed)"
        } else {
            ""
        };
        // Report resolvability of the first key ref, never its value.
        let key_state = key_ref_state(&p.api_key);
        outln!(
            "    - {:<14} [{}]{}  key: {}",
            p.name,
            p.kind.as_str(),
            kind_note,
            key_state
        );
    }
    outln!(
        "  routes        {}",
        mp.routes
            .iter()
            .map(|r| r.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    for r in &mp.routes {
        outln!(
            "    {} → {}",
            r.name,
            r.backends
                .iter()
                .map(|b| format!("{}:{}", b.provider, b.model))
                .collect::<Vec<_>>()
                .join(" → ")
        );
    }
    for w in mp.warnings() {
        outln!("  ! {w}");
    }
}

/// The `listen` line, plus either the validation error that keeps the proxy from
/// starting or the advisory for a deliberately exposed listener.
fn model_proxy_listen_lines(mp: &thegn_core::config_model_proxy::ModelProxyConfig) -> Vec<String> {
    if let Some(error) = mp.listen_error() {
        return vec![
            format!("  listen        {}", mp.listen),
            format!("  ERROR: {error}"),
        ];
    }
    let warning = if mp.listen_is_loopback() {
        ""
    } else {
        "  WARNING: non-loopback exposes metered spend"
    };
    vec![format!("  listen        {}{warning}", mp.listen)]
}

/// Describes a provider `api_key` SecretRef's resolvability without ever
/// exposing its value.
fn key_ref_state(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return "none (keyless/subscription)".to_string();
    }
    if let Some(var) = raw.strip_prefix("env:") {
        let var = var.trim();
        return if thegn_core::secret_env::var_os(var).is_some() {
            format!("env:{var} (set)")
        } else {
            format!("env:{var} (NOT SET)")
        };
    }
    if let Some(path) = raw.strip_prefix("file:") {
        let path = path.trim();
        let expanded = thegn_core::util::expand_tilde(path);
        return match thegn_core::fsperm::read_owner_only_secret_file(
            std::path::Path::new(&expanded),
            64 * 1024,
        ) {
            Ok(_) => format!("file:{path} (present; policy accepted)"),
            Err(thegn_core::fsperm::SecretFileError::NotFound) => {
                format!("file:{path} (MISSING)")
            }
            Err(thegn_core::fsperm::SecretFileError::Refused(reason)) => {
                format!("file:{path} (REFUSED — {reason})")
            }
        };
    }
    "INVALID — must be env:VAR or file:PATH".to_string()
}

fn model_proxy_json(cfg: &Config) -> serde_json::Value {
    use thegn_core::seam::Kind;
    let mp = &cfg.model_proxy;
    let tgproxy = crate::model_proxy_daemon::find_tgproxy().map(|path| path.display().to_string());
    let tgproxy_skipped =
        crate::model_proxy_daemon::skipped_tgproxy().map(|path| path.display().to_string());
    if !mp.enabled {
        return serde_json::json!({
            "enabled": false,
            "tgproxy": tgproxy,
            "tgproxy_skipped": tgproxy_skipped,
        });
    }
    let probe = crate::model_proxy_daemon::probe_up(mp);
    serde_json::json!({
        "enabled": true,
        "tgproxy": tgproxy,
        "tgproxy_skipped": tgproxy_skipped,
        "listen": mp.listen,
        "loopback": mp.listen_is_loopback(),
        "listen_error": mp.listen_error(),
        "reachable": probe.as_ref().ok().copied(),
        "reachability_error": probe.err().map(|error| format!("{error:#}")),
        "routing": mp.routing.as_str(),
        "usage_aware": mp.usage_aware,
        "providers": mp.providers.iter().map(|p| serde_json::json!({
            "name": p.name,
            "kind": p.kind.as_str(),
            "reserved": p.kind.is_reserved(),
            "key": key_ref_state(&p.api_key),
        })).collect::<Vec<_>>(),
        "routes": mp.routes.iter().map(|r| r.name.clone()).collect::<Vec<_>>(),
        "warnings": mp.warnings(),
    })
}

/// How far back the "provider reaper holds" section looks.
const REAPER_HOLD_WINDOW_SECS: i64 = 7 * 24 * 60 * 60;
/// Most rows the section prints.
const REAPER_HOLD_MAX_ROWS: usize = 10;
/// How many of the newest inbox rows are scanned for reaper notices.
const REAPER_HOLD_SCAN: usize = 500;

/// `(kind, age_secs, message)` for one recorded reaper hold.
type ReaperHold = (String, i64, String);

/// Pure selection: `resource_alert` rows whose `source_ref` is
/// `reaper-kept:<kind>:<hash>`, newest first, at most 7 days old and 10 rows.
fn reaper_holds_from(rows: &[thegn_core::notification::Notification], now: i64) -> Vec<ReaperHold> {
    rows.iter()
        .filter(|n| n.kind == thegn_core::notification::NotificationKind::ResourceAlert)
        .filter_map(|n| {
            let kind = n.source_ref.strip_prefix("reaper-kept:")?;
            let kind = kind.split(':').next().unwrap_or(kind);
            let age = now.saturating_sub(n.created_at_ms).max(0);
            (age <= REAPER_HOLD_WINDOW_SECS).then(|| (kind.to_string(), age, n.message.clone()))
        })
        .take(REAPER_HOLD_MAX_ROWS)
        .collect()
}

/// Human lines for the "Provider reaper holds" section.
fn reaper_hold_lines(holds: &[ReaperHold]) -> Vec<String> {
    let mut out = vec!["Provider reaper holds (last 7 days)".to_string()];
    if holds.is_empty() {
        out.push("  none recorded".to_string());
    }
    for (kind, age, message) in holds {
        out.push(format!(
            "  {:<10} {:>4} ago  {}",
            thegn_core::terminal_text::display_text(kind),
            thegn_core::util::age_secs(*age),
            thegn_core::terminal_text::display_text(message),
        ));
    }
    out
}

/// Read recent reaper holds from the local inbox. No provider or network calls.
fn reaper_holds() -> Vec<ReaperHold> {
    use thegn_core::store::NotificationStore as _;
    let Some(db) = doctor_db().ready() else {
        return Vec::new();
    };
    let rows = db
        .get_all_notifications(REAPER_HOLD_SCAN)
        .unwrap_or_default();
    reaper_holds_from(&rows, thegn_core::util::now())
}

fn reaper_holds_json(holds: &[ReaperHold]) -> serde_json::Value {
    serde_json::Value::Array(
        holds
            .iter()
            .map(|(kind, age, message)| {
                serde_json::json!({ "kind": kind, "age_secs": age, "message": message })
            })
            .collect(),
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "the doctor CLI entry mirrors its flags; one caller"
)]
pub fn run_cli(
    cfg: &Config,
    json: bool,
    strict: bool,
    fix: bool,
    fix_terminal: bool,
    full: bool,
    action: Option<Action>,
    config_path: PathBuf,
    repo_context: Option<PathBuf>,
    cli_overrides: &[String],
) -> Result<()> {
    validate_cli_options(fix, fix_terminal, json, action.is_some())?;
    match action {
        Some(Action::Bundle { args }) => {
            crate::cmd::bundle::run(cfg, args, config_path, repo_context)
        }
        None => run(
            cfg,
            json,
            strict,
            fix,
            fix_terminal,
            full,
            config_path,
            repo_context,
            cli_overrides,
        ),
    }
}

fn validate_cli_options(fix: bool, fix_terminal: bool, json: bool, has_action: bool) -> Result<()> {
    if (fix || fix_terminal) && has_action {
        anyhow::bail!("doctor fix options cannot be combined with a subcommand");
    }
    if fix && fix_terminal {
        anyhow::bail!("--fix and --fix-terminal cannot be combined");
    }
    if fix_terminal && json {
        anyhow::bail!("--fix-terminal cannot be combined with --json");
    }
    Ok(())
}

#[cfg(test)]
mod run_cli_tests {
    use super::validate_cli_options;

    #[test]
    fn fix_options_with_a_subcommand_are_refused() {
        let error = validate_cli_options(true, false, false, true).unwrap_err();
        assert_eq!(
            error.to_string(),
            "doctor fix options cannot be combined with a subcommand"
        );
    }

    #[test]
    fn fix_and_fix_terminal_are_refused_together() {
        let error = validate_cli_options(true, true, false, false).unwrap_err();
        assert_eq!(
            error.to_string(),
            "--fix and --fix-terminal cannot be combined"
        );
    }

    #[test]
    fn fix_terminal_with_json_is_refused() {
        let error = validate_cli_options(false, true, true, false).unwrap_err();
        assert_eq!(
            error.to_string(),
            "--fix-terminal cannot be combined with --json"
        );
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "the doctor report entry mirrors its flags; one caller"
)]
pub fn run(
    cfg: &Config,
    json: bool,
    strict: bool,
    fix: bool,
    fix_terminal: bool,
    full: bool,
    config_path: std::path::PathBuf,
    repo_context: Option<std::path::PathBuf>,
    cli_overrides: &[String],
) -> Result<()> {
    let worktree_cleanup = worktree_cleanup_report(cfg, fix)?;
    // `thegn doctor` may refresh the same daily cache; the request is bounded
    // and failures are intentionally silent. Pass the resolved switch into the
    // request function too, so no caller can accidentally bypass the opt-out.
    let update_enabled = cfg
        .update
        .check_enabled(crate::channel_state::current() == thegn_core::channel::Channel::Dev);
    let _ = crate::update_notice::check_now(update_enabled);
    let ssh_persistence = ssh_persistence_json(cfg);
    let daemon = daemon_health(cfg);
    let bridge = crate::bridge_sup::LocalBridgeReport::probe();
    // THE-2682: doctor output gets pasted into issues, so identifying tailnet
    // detail (tailnet name, control URL) is opt-in via `--full`/`--unredacted`.
    let detail = if full {
        IdentityDetail::Full
    } else {
        IdentityDetail::Redacted
    };
    let text_strict_report =
        (strict && !json).then(|| strict_report(cfg, &ssh_persistence, &daemon, &bridge));
    let mut strict_failed = text_strict_report
        .as_ref()
        .is_some_and(|report| strict_exit_code(report) != 0);
    if let Some(report) = text_strict_report.as_ref() {
        for violation in report["violations"].as_array().into_iter().flatten() {
            outln!(
                "STRICT FAIL  {}: {} — next: {}",
                violation["check"].as_str().unwrap_or("unknown"),
                violation["detail"].as_str().unwrap_or("check failed"),
                violation["next_step"]
                    .as_str()
                    .unwrap_or("review doctor output"),
            );
        }
    }
    let health = super::config_health::collect(&config_path, repo_context.as_deref());
    if json {
        let mut report = doctor_json_with_health_and_overrides_and_legacy_and_persistence(
            cfg,
            DoctorJsonContext {
                health: &health,
                cli_overrides,
                legacy_state_override: None,
                detail,
                ssh_persistence: ssh_persistence.clone(),
                daemon: daemon.clone(),
                bridge: bridge.clone(),
            },
        );
        if strict {
            report["strict"] = strict_report(cfg, &ssh_persistence, &daemon, &bridge);
            strict_failed = strict_exit_code(&report["strict"]) != 0;
        }
        report["plugins"] = plugins_trust_json(cfg, &config_path);
        report["voice"] = super::voice::status(&cfg.voice);
        report["batteries"] =
            super::batteries_doctor::json(&super::batteries_doctor::inspect_env());
        report["worktree_sandbox_pins"] = pins::json(&pins::collect(cfg).0);
        report["stage_worker"] = stage_worker_json(cfg);
        report["reaper_holds"] = reaper_holds_json(&reaper_holds());
        report["worktree_registry_cleanup"] = worktree_cleanup.json();
        let json = serde_json::to_string_pretty(&report)?;
        outln!("{}", thegn_core::pipeline_report::json_terminal_safe(&json));
        if strict_failed {
            strict_result(&report["strict"])?;
        }
        return Ok(());
    }

    let env = TermEnv::from_env();
    let resolved = crate::run::resolve_termcaps(cfg);
    // Ask the terminal itself, exactly as the compositor does at startup. `None`
    // when stdout isn't a tty (so `doctor --json | jq` and CI are unaffected) or
    // `THEGN_PROBE_MS=0`. Reporting only the env answer is how `doctor` came to
    // contradict the compositor over ssh/tmux — the one case the probe exists for.
    let probe = crate::probe::probe_outer_terminal_cli();
    let probed = crate::run::resolve_termcaps_with_probe(cfg, probe.as_ref());
    if fix_terminal {
        fix_terminal_copy_binding(probe.as_ref())?;
    }

    let show = |k: &str, v: Option<&String>| {
        outln!("  {k:<13} {}", v.map(String::as_str).unwrap_or("(unset)"));
    };
    ssh_persistence_report(&ssh_persistence);
    worktree_cleanup.report();
    instance_report(cfg);
    let update_enabled = cfg
        .update
        .check_enabled(crate::channel_state::current() == thegn_core::channel::Channel::Dev);
    let update_notice = crate::update_notice::cached_notice(update_enabled);
    let update_check_result = crate::update_notice::cached_check_result(update_enabled);
    outln!("Update check");
    outln!("  enabled       {}", yn(update_enabled));
    outln!(
        "  last result   {}",
        if update_enabled {
            update_check_result.unwrap_or("not checked")
        } else {
            "disabled"
        },
    );
    if let Some(notice) = update_notice {
        outln!("thegn {} is available", notice.version);
        outln!("  upgrade: {}", notice.command);
    }
    super::doctor_exposure::report(cfg);
    identification_report_with_daemon(cfg, daemon);
    let voice = super::voice::status(&cfg.voice);
    outln!("Voice");
    outln!(
        "  state         {} ({})",
        if cfg.voice.enabled {
            "enabled"
        } else {
            "disabled"
        },
        cfg.voice.kind.as_str()
    );
    outln!("  language      {}", cfg.voice.language);
    outln!("  model         {}", cfg.voice.model);
    outln!("  native build  {}", voice["native_compiled"]);
    outln!("  Hex CLI       {}", voice["hex_found"]);
    outln!("  live preview  {}", voice["live_preview"]);
    outln!("  credential    {}", voice["credential_configured"]);
    outln!(
        "  ready         {}",
        match voice["next_step"].as_str() {
            None => "yes (Alt v); microphone access is checked on first use".to_string(),
            Some(step) => format!("no - {step}"),
        }
    );
    outln!("Session replay");
    outln!("  enabled       {}", yn(cfg.replay.enabled));
    outln!(
        "  caps          {} bytes per pane, {} seconds",
        cfg.replay.max_bytes_per_pane,
        cfg.replay.max_duration_secs
    );
    outln!("  persisted     {}", yn(cfg.replay.persist));
    outln!("Usage gauge");
    outln!("  enabled       {}", yn(cfg.usage.enabled));
    outln!("  network opt-in {}", yn(cfg.usage.allow_network));
    outln!(
        "  network       {}",
        if cfg.usage.enabled {
            yn(cfg.usage.allow_network)
        } else {
            "not checked while disabled"
        }
    );
    let gate_quarantines = crate::integrate::gate_quarantines();
    if gate_quarantines.is_empty() {
        outln!("Merge gate workspaces: none quarantined");
    } else {
        outln!(
            "Merge gate workspaces: {} quarantined; inspect before manual cleanup:",
            gate_quarantines.len()
        );
        for (path, reason) in gate_quarantines {
            outln!("  {} — {}", path.display(), reason);
        }
    }
    outln!(
        "Config health: {} problem(s), {} warning(s); main {}; profile {}; repo {}; detail: `thegn config validate`",
        health.problems(),
        health.warnings,
        health.main_path.display(),
        health
            .profile_path
            .as_deref()
            .map_or("(none)".to_string(), |path| path.display().to_string()),
        health
            .repo_path
            .as_deref()
            .map_or("(none)".to_string(), |path| path.display().to_string()),
    );
    path_setting_warnings_report(cfg);
    for line in reserved_backend_lines(health.findings().map(|finding| finding.message.as_str())) {
        outln!("  {line}");
    }
    outln!("");
    channel_report(cfg);
    outln!("");
    core_deps_report();
    outln!("");
    outln!("Terminal environment");
    show("TERM", env.term.as_ref());
    show("COLORTERM", env.colorterm.as_ref());
    show("TERM_PROGRAM", env.term_program.as_ref());
    show("TERM_PROG_VER", env.term_program_version.as_ref());
    // The one that survives ssh, so it explains an otherwise-baffling
    // "why is my iTerm2 detected as a plain 256-color terminal" one hop away.
    show("LC_TERMINAL", env.lc_terminal.as_ref());
    show("VTE_VERSION", env.vte_version.as_ref());
    outln!("  {:<13} {}", "NO_COLOR", yn(env.no_color));
    show("WT_SESSION", env.wt_session.as_ref());
    show("LANG", env.lang.as_ref());
    show("LC_ALL", env.lc_all.as_ref());
    show("LC_CTYPE", env.lc_ctype.as_ref());

    outln!("");
    outln!("Config modes ([theme])");
    outln!("  color         {}", cfg.theme.color.as_str());
    outln!("  glyphs        {}", cfg.theme.glyphs.as_str());
    outln!("  agent glyphs  {}", cfg.theme.agent_glyphs.as_str());
    outln!("  undercurl     {}", cfg.theme.undercurl.as_str());

    outln!("");
    outln!("Resolved capabilities (env + config)");
    outln!("  color         {}", color_str(resolved.color));
    outln!("  glyphs        {}", unicode_str(resolved.unicode));
    outln!("  undercurl     {}", yn(resolved.undercurl));
    outln!("  mouse         {}", yn(resolved.mouse));
    outln!("  osc52 copy    {}", yn(resolved.osc52));
    outln!("  sync output   {}", yn(resolved.sync_output));
    // Keyboard reporting comes from the probe, not env+config — but it belongs
    // with the other "what will actually work" answers, which is where people
    // look when a chord does nothing. `just term-check` greps only the `color`
    // and `glyphs` rows, so appending here is safe.
    let ctrl_digits = probe.as_ref().and_then(|p| p.ctrl_digit_reportable());
    outln!("  keyboard      {}", keyboard_str(ctrl_digits));
    if ctrl_digits == Some(false) {
        for line in keyboard_remedy(std::env::var_os("TMUX").is_some()) {
            outln!("                {line}");
        }
    }

    outln!("");
    providers_report(cfg, detail);

    outln!("");
    toolchain_report(cfg);

    mcp_proxy_report(cfg);

    outln!("");
    secrets_report(cfg);

    outln!("");
    super::doctor_posture::report(cfg);

    outln!("");
    hostkey_report();

    outln!("");
    iroh_reach_report();

    outln!("");
    exposure_report(cfg);

    outln!("");
    control_surface_report(cfg);

    outln!("");
    completions_report();

    outln!("");
    harness_report(cfg);

    outln!("");
    plugins_trust_report(cfg, &config_path);

    outln!("");
    super::skills_doctor::print(&super::skills_doctor::inspect(
        cfg,
        &super::resolve_worktree(None),
    ));

    outln!("");

    outln!("Outer-terminal probe (DA + XTVERSION) — what the compositor installs");
    match &probe {
        None => outln!("  probe         skipped (not a tty, or THEGN_PROBE_MS=0)"),
        Some(p) => {
            outln!("  answered      {}", yn(p.responded));
            outln!(
                "  terminal      {}",
                p.terminal_name.as_deref().unwrap_or("(unnamed)")
            );
            if let Some(terminal) = p.terminal_name.as_deref().and_then(copy_terminal) {
                outln!("  Ctrl+Shift+C  {}", copy_binding_status(terminal));
                for line in terminal_mouse_guidance(terminal) {
                    outln!("                {line}");
                }
                if !fix_terminal {
                    outln!("                repair: thegn doctor --fix-terminal");
                }
            }
            outln!("  known-modern  {}", yn(p.modern));
        }
    }
    if probed == resolved {
        outln!("  effect        none — same as above");
    } else {
        // The disagreement made visible. Only `auto` knobs can be upgraded, so
        // an explicit `[theme]` value still wins and this stays quiet.
        outln!("  color         {}", color_str(probed.color));
        outln!("  glyphs        {}", unicode_str(probed.unicode));
        outln!("  undercurl     {}", yn(probed.undercurl));
        outln!("  sync output   {}", yn(probed.sync_output));
    }

    outln!("");
    macos_report(&env);
    outln!("");
    super::batteries_doctor::print(&super::batteries_doctor::inspect_env());
    super::doctor_lead::print(&super::doctor_lead::inspect(cfg));
    outln!("");
    let (pin_rows, pin_unread) = pins::collect(cfg);
    pins::print(&pin_rows, pin_unread.as_deref());

    outln!("");
    pane_daemon_report(cfg);

    outln!("");
    mobile_access_report(cfg);

    outln!("");
    model_proxy_report(cfg);

    outln!("");
    worktree_identity_report();

    outln!("");
    calendar_diagnostics_report(cfg);

    outln!("");
    lifecycle_hooks_report(cfg);

    outln!("");
    sandbox_report(cfg);
    outln!("");
    compiler_cache_report(cfg, &config_path, cli_overrides);
    outln!("");
    for line in thegn_core::gate::host_execution_lines() {
        outln!("{line}");
    }

    outln!("");
    devcontainer_report(cfg);

    outln!("");
    for line in reaper_hold_lines(&reaper_holds()) {
        outln!("{line}");
    }

    outln!("");
    preview_renderers_report();

    vercel_report(cfg);
    super::doctor_share::report();

    outln!("");
    hosts_report(cfg, &ssh_persistence);

    outln!("");
    remote_sandbox_report_with_persistence(cfg, &ssh_persistence);

    outln!("");
    provider_cache_report(cfg);
    worker_readiness_report(cfg);
    super::doctor_remote::report(cfg);
    worker_doctor_report(&worker_doctor(cfg));
    codex_cloud_exec_report();

    outln!("");
    warm_pool_report(cfg);

    outln!("");
    for line in bridge.lines() {
        outln!("{line}");
    }

    outln!("");
    home_layer_report(cfg);

    outln!("");
    managed_tools_report(cfg);

    outln!("");
    mcp_servers_report(cfg);

    outln!("");
    mcp_serve_scopes_report(cfg);

    outln!("");
    network_report(cfg);

    outln!("");
    merge_guard_report(cfg);

    outln!("");
    lsp_report(cfg);

    outln!("");
    system_metrics_report(cfg);

    outln!("");
    monitor_collectors_report();

    outln!("");
    source_control_report(cfg);

    outln!("");
    paths_report(cfg);

    outln!("");
    outln!("Summary");
    outln!("  {}", summary(&resolved));
    if let Some(report) = text_strict_report.as_ref() {
        strict_result(report)?;
    }
    Ok(())
}

fn codex_cloud_exec_report() {
    let probe = thegn_svc::codex_cloud_probe::probe_codex_cloud_exec();
    outln!("Codex Cloud exec resume");
    outln!("  support       {}", probe.summary());
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StrictViolation {
    check: &'static str,
    detail: String,
    next_step: &'static str,
}

/// Whether panes on this placement use mosh once a jump host is accounted for.
fn pane_uses_mosh(placement: &Placement) -> bool {
    matches!(
        placement,
        Placement::Ssh(ssh)
            if ssh.pane_transport() == thegn_core::placement::TransportKind::Mosh
    )
}

/// Record on a persistence row why its panes do not use the configured mosh.
fn with_transport_note(mut row: serde_json::Value, placement: &Placement) -> serde_json::Value {
    if let Placement::Ssh(ssh) = placement
        && let Some(note) = ssh.pane_transport_note()
    {
        row["transport_note"] = note.into();
    }
    row
}

fn ssh_persistence_json(cfg: &Config) -> serde_json::Value {
    // A `[host.*]` and the env bound to it share a jump host: ask it once.
    let mut asked = std::collections::HashMap::new();
    let mut jump_answers = |jump: &thegn_core::placement::SshPlacement| {
        *asked
            .entry(crate::ssh_probe::placement_key(jump))
            .or_insert_with(|| crate::ssh_probe::jump_host_answers(jump))
    };
    let mut rows = Vec::new();
    for (name, placement) in remote_ssh_placements(cfg) {
        let mosh_transport = pane_uses_mosh(&placement);
        rows.push(with_jump_host_answer(
            ssh_persistence_row("host", &name, &placement, mosh_transport),
            &placement,
            &mut jump_answers,
        ));
    }
    for (name, ssh, mosh_transport) in ssh_env_placements(cfg) {
        let placement = Placement::Ssh(ssh);
        rows.push(with_jump_host_answer(
            ssh_persistence_row("env", &name, &placement, mosh_transport),
            &placement,
            &mut jump_answers,
        ));
    }
    if let Some(placement) = sandbox_remote_placement(cfg) {
        let mosh_transport = pane_uses_mosh(&placement);
        rows.push(with_jump_host_answer(
            ssh_persistence_row("sandbox.remote", "default", &placement, mosh_transport),
            &placement,
            &mut jump_answers,
        ));
    }
    serde_json::Value::Array(rows)
}

/// For an unreachable target behind a jump host, record whether the jump host
/// itself answers, so the report can name the hop that failed.
fn with_jump_host_answer(
    mut row: serde_json::Value,
    placement: &Placement,
    jump_answers: &mut impl FnMut(&thegn_core::placement::SshPlacement) -> Option<bool>,
) -> serde_json::Value {
    if row["reachable"].as_bool() == Some(false)
        && let Placement::Ssh(ssh) = placement
        && let Some(jump) = crate::ssh_probe::jump_host_placement(ssh)
        && let Some(answers) = jump_answers(&jump)
    {
        row["jump_host_reachable"] = answers.into();
    }
    row
}

/// Which hop failed for an unreachable target behind a jump host. `None` when
/// the target answered, has no jump host, or the jump host was not asked.
fn failed_hop_line(row: &serde_json::Value) -> Option<&'static str> {
    row["jump_host_reachable"].as_bool().map(|reachable| {
        if reachable {
            concat!(
                "jump host reachable, target not reachable behind it: check that the target ",
                "(for example a VM) is running, that its sshd listens on the configured port ",
                "and that it accepts your key"
            )
        } else {
            concat!(
                "jump host not reachable, so the target behind it could not be checked: check ",
                "that the jump host is awake, on the network and accepts your key"
            )
        }
    })
}

fn ssh_persistence_unverified(cfg: &Config) -> serde_json::Value {
    let mut rows = Vec::new();
    for (name, placement) in remote_ssh_placements(cfg) {
        let mosh = pane_uses_mosh(&placement);
        rows.push(with_transport_note(
            ssh_persistence_unverified_row("host", &name, mosh),
            &placement,
        ));
    }
    for (name, ssh, mosh) in ssh_env_placements(cfg) {
        rows.push(with_transport_note(
            ssh_persistence_unverified_row("env", &name, mosh),
            &Placement::Ssh(ssh),
        ));
    }
    if let Some(placement) = sandbox_remote_placement(cfg) {
        let mosh = pane_uses_mosh(&placement);
        rows.push(ssh_persistence_unverified_row(
            "sandbox.remote",
            "default",
            mosh,
        ));
    }
    serde_json::Value::Array(rows)
}

fn ssh_persistence_unverified_row(source: &str, name: &str, mosh: bool) -> serde_json::Value {
    serde_json::json!({
        "source": source,
        "name": name,
        "transport": if mosh { "mosh" } else { "ssh" },
        "dtach": "unverified",
        "mosh_server": "unverified",
        "mosh_client": "unverified",
        "reachable": null,
        "verified": false,
        "status": "unverified",
    })
}

fn sandbox_remote_placement(cfg: &Config) -> Option<Placement> {
    if !cfg.sandbox.remote.is_remote()
        || thegn_core::config_validate::validate_ssh_host_setting(
            "sandbox.remote.host",
            &cfg.sandbox.remote.host,
        )
        .is_err()
    {
        return None;
    }
    Some(thegn_core::sandbox::placement_from_loc(
        &cfg.sandbox,
        &thegn_core::remote::GitLoc::Local(std::path::PathBuf::new()),
    ))
}

fn ssh_persistence_report(report: &serde_json::Value) {
    outln!("SSH pane persistence (live probes)");
    let rows = report.as_array().map(Vec::as_slice).unwrap_or(&[]);
    if rows.is_empty() {
        outln!("  (no configured SSH targets)");
        return;
    }
    for row in rows {
        outln!(
            "  {} `{}`: {} (transport {}, dtach {}, mosh client {}, server {})",
            row["source"].as_str().unwrap_or("SSH"),
            row["name"].as_str().unwrap_or("unknown"),
            row["status"].as_str().unwrap_or("unverified"),
            row["transport"].as_str().unwrap_or("unknown"),
            row["dtach"].as_str().unwrap_or("unknown"),
            row["mosh_client"].as_str().unwrap_or("unknown"),
            row["mosh_server"].as_str().unwrap_or("unknown"),
        );
        if let Some(note) = row["transport_note"].as_str() {
            outln!("    note: {note}");
        }
        if let Some(line) = failed_hop_line(row) {
            outln!("    {line}");
        }
        if row["status"] == "not_persistent" {
            let remedy = ssh_persistence_remedy(row["transport"] == "mosh");
            outln!("    next step: {remedy}");
        }
    }
}

fn ssh_persistence_remedy(mosh_transport: bool) -> &'static str {
    if mosh_transport {
        concat!(
            "install dtach on the remote host and ensure it is on the non-interactive SSH PATH, ",
            "or install the local mosh client and remote mosh-server"
        )
    } else {
        "install dtach on the remote host and ensure it is on the non-interactive SSH PATH"
    }
}

fn ssh_persistence_row(
    source: &str,
    name: &str,
    placement: &Placement,
    mosh_transport: bool,
) -> serde_json::Value {
    let dtach = placement.probe_runtime("dtach");
    let mosh = if dtach == RuntimeProbe::Unreachable {
        RuntimeProbe::Unreachable
    } else {
        placement.probe_runtime("mosh-server")
    };
    let mosh_client = thegn_core::util::which_path("mosh").is_some();
    let reachable = dtach != RuntimeProbe::Unreachable;
    let status = ssh_persistence_status(mosh_transport, dtach, mosh_client, mosh);
    let row = serde_json::json!({
        "source": source,
        "name": name,
        "transport": if mosh_transport { "mosh" } else { "ssh" },
        "dtach": probe_word(dtach),
        "mosh_server": probe_word(mosh),
        "mosh_client": if mosh_client { "present" } else { "absent" },
        "reachable": reachable,
        "verified": status != "unverified",
        "status": status,
    });
    with_transport_note(row, placement)
}

fn ssh_persistence_status(
    mosh_transport: bool,
    dtach: RuntimeProbe,
    mosh_client: bool,
    mosh_server: RuntimeProbe,
) -> &'static str {
    if dtach == RuntimeProbe::Present {
        "persistent"
    } else if dtach == RuntimeProbe::Unreachable {
        "unverified"
    } else if !mosh_transport || !mosh_client {
        "not_persistent"
    } else if mosh_server == RuntimeProbe::Present {
        "persistent"
    } else if mosh_server == RuntimeProbe::Unreachable {
        "unverified"
    } else {
        "not_persistent"
    }
}

fn strict_report(
    cfg: &Config,
    ssh_persistence: &serde_json::Value,
    daemon: &(&'static str, Option<String>),
    bridge: &crate::bridge_sup::LocalBridgeReport,
) -> serde_json::Value {
    let backend_report = local_backend_report(cfg);
    let (selected_backend, actual) = effective_first_ready(cfg, &backend_report);
    let has_usable_backend = selected_backend != Backend::None;
    let (daemon_state, daemon_version) = daemon;
    let bridge_json = bridge.json();
    let mut violations = strict_violations(
        cfg,
        has_usable_backend,
        actual,
        daemon_state,
        daemon_version.as_deref(),
        ssh_persistence,
    );
    let bridge_state = bridge_json["state"].as_str().unwrap_or("unverified");
    let bridge_required = bridge_required_for_launch(cfg);
    if let Some(violation) = bridge_violation(bridge_required, bridge_state) {
        violations.push(violation);
    }
    let mut report = strict_json_from_violations(violations);
    report["daemon"] = serde_json::json!({ "state": daemon_state, "version": daemon_version });
    report["claims"] = serde_json::json!({
        "resident_bridge": {
            "required": bridge_required,
            "state": bridge_json["state"],
            "strict": bridge_required,
        }
    });
    report
}

fn bridge_violation(required: bool, state: &str) -> Option<StrictViolation> {
    (required && state != "present").then(|| StrictViolation {
        check: "resident_bridge",
        detail: format!("bridge is required by a configured remote launch but is {state}"),
        next_step: "install a full thegn release that includes the resident bridge",
    })
}

fn bridge_required_for_launch(cfg: &Config) -> bool {
    cfg.sandbox.remote.is_remote()
        || cfg
            .host
            .values()
            .any(|host| host.reach == thegn_core::host_config::HostReach::Ssh)
        || cfg.env.values().any(|env| {
            env.placement != thegn_core::config::PlacementMode::Local
                || !env.provider.provider.trim().is_empty()
        })
}

fn strict_violations(
    cfg: &Config,
    has_usable_backend: bool,
    actual: IsolationClass,
    daemon_state: &str,
    daemon_version: Option<&str>,
    ssh_persistence: &serde_json::Value,
) -> Vec<StrictViolation> {
    let floor = thegn_core::sandbox_floor::floor_in_force(&cfg.sandbox, false);
    let mut violations = Vec::new();

    let explicit_host = Backend::from_config(cfg.sandbox.backend) == Some(Backend::None);
    if cfg.sandbox.enabled && !explicit_host && !has_usable_backend {
        violations.push(StrictViolation {
            check: "sandbox_backend",
            detail: "no configured sandbox backend is usable on this host".into(),
            next_step: "install or start a backend listed by `thegn doctor`, or choose an intentional \
                        host launch",
        });
    }
    if let Some(required) = floor.required_rank()
        && actual.rank().unwrap_or(0) < required
    {
        violations.push(StrictViolation {
            check: "sandbox_floor",
            detail: format!(
                "effective isolation `{actual}` is below the configured `{}` floor",
                floor.as_str()
            ),
            next_step: "start a backend that meets the floor or adjust `[sandbox] isolation_floor`",
        });
    }

    let client_version = env!("CARGO_PKG_VERSION");
    if daemon_state == "reachable"
        && daemon_version.is_some_and(|version| version != client_version)
    {
        violations.push(StrictViolation {
            check: "daemon_version",
            detail: format!(
                "running daemon is {}, client is {client_version}",
                daemon_version.unwrap_or("unknown")
            ),
            next_step: "restart the daemon with `thegn daemon stop`, then launch the current client",
        });
    }
    if daemon_state.starts_with("unverified (live daemon endpoint") {
        violations.push(StrictViolation {
            check: "daemon_version",
            detail: "a live daemon endpoint was found, but its version cannot be verified because the state schema differs".into(),
            next_step: "stop the old daemon and restart it with the current client",
        });
    }

    for row in ssh_persistence.as_array().into_iter().flatten() {
        if row["verified"] == false {
            continue;
        }
        if row["status"] == "not_persistent" {
            let name = row["name"].as_str().unwrap_or("unknown");
            let source = row["source"].as_str().unwrap_or("SSH target");
            let next_step = ssh_persistence_remedy(row["transport"] == "mosh");
            violations.push(StrictViolation {
                check: "ssh_persistence",
                detail: format!("SSH {source} `{name}` has no usable persistence path for its configured transport"),
                next_step,
            });
        }
    }

    violations
}

fn strict_json_from_violations(violations: Vec<StrictViolation>) -> serde_json::Value {
    let violation_values = violations
        .into_iter()
        .map(|violation| {
            serde_json::json!({
                "check": violation.check,
                "detail": violation.detail,
                "next_step": violation.next_step,
            })
        })
        .collect::<Vec<_>>();
    serde_json::json!({
        "ok": violation_values.is_empty(),
        "violations": violation_values,
    })
}

fn strict_exit_code(report: &serde_json::Value) -> i32 {
    if report["ok"].as_bool() == Some(true) {
        0
    } else {
        1
    }
}

fn strict_result(report: &serde_json::Value) -> Result<()> {
    if strict_exit_code(report) == 0 {
        Ok(())
    } else {
        anyhow::bail!("doctor strict checks failed")
    }
}

/// Hosts-as-resources: every [host.*] (config + DB-added), its reach, recorded
/// provisioning state, probe age, and the local-side delivery abilities the
/// registry-less transfer depends on. Detection only.
fn hosts_report(cfg: &Config, ssh_persistence: &serde_json::Value) {
    outln!("Builder hosts ([host.*] + `thegn host add`)");
    if cfg.host.is_empty() {
        outln!("  (none — add one with `thegn host add user@box` or [host.<name>])");
        return;
    }
    let db = match doctor_db() {
        DoctorDb::Ready(db) => Some(db),
        DoctorDb::Absent => None,
        other => {
            outln!(
                "  (db {} — host sections below may be incomplete)",
                other.describe()
            );
            None
        }
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| thegn_core::time_policy::saturating_i64(u128::from(d.as_secs())))
        .unwrap_or(0);
    for row in builder_status_rows(cfg, db.as_ref(), ssh_persistence, now) {
        let reachable = match row["reachable"].as_bool() {
            Some(true) => "yes",
            Some(false) => "no",
            None => "unknown",
        };
        outln!(
            "  {} · reachable {} · heartbeat {} · headroom {} · {} · effective image {} · saved checkpoint {} · {}",
            row["name"].as_str().unwrap_or("unknown"),
            reachable,
            row["heartbeat"].as_str().unwrap_or("unknown"),
            row["headroom"].as_str().unwrap_or("unavailable"),
            row["headroom_age_secs"]
                .as_i64()
                .map(|age| format!("sampled {age}s ago"))
                .unwrap_or_else(|| "never sampled".into()),
            row["effective_image"]
                .as_str()
                .map(escape_terminal_controls)
                .unwrap_or_else(|| "unknown".into()),
            row["saved_checkpoint"].as_str().unwrap_or("unknown"),
            row["probe_age_secs"]
                .as_i64()
                .map(|age| format!("probed {age}s ago"))
                .unwrap_or_else(|| "never probed".into()),
        );
    }
    // Local delivery abilities: what the default registry-less transfer can use.
    // `util::have` retains the existing core probe semantics: unlike shell
    // `command -v`, `which_path` does not check executable bits and returns no
    // result when PATH is unset. These are fixed bare-name diagnostics, so
    // removing the shell process is safe within that established contract.
    let has = |bin: &str| thegn_core::util::have(bin);
    outln!(
        "  local tools:  podman {} · skopeo {} · rsync {} (registry-less transfer wants podman or skopeo)",
        yn(has("podman")),
        yn(has("skopeo")),
        yn(has("rsync")),
    );
}

fn builder_status_json(cfg: &Config, ssh_persistence: &serde_json::Value) -> serde_json::Value {
    let db = match doctor_db() {
        DoctorDb::Ready(db) => Some(db),
        _ => None,
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| thegn_core::time_policy::saturating_i64(u128::from(d.as_secs())))
        .unwrap_or(0);
    serde_json::Value::Array(builder_status_rows(cfg, db.as_ref(), ssh_persistence, now))
}

fn builder_status_rows(
    cfg: &Config,
    db: Option<&Db>,
    ssh_persistence: &serde_json::Value,
    now: i64,
) -> Vec<serde_json::Value> {
    cfg.host
        .keys()
        .map(|name| {
            let binding = cfg.host_binding(name);
            let id = binding
                .as_ref()
                .map(|binding| binding.id.clone())
                .unwrap_or_else(|| thegn_core::host::HostId::named(name));
            let saved = db.and_then(|db| db.host_get(&id).ok().flatten());
            let reachability = ssh_persistence
                .as_array()
                .into_iter()
                .flatten()
                .find(|entry| entry["source"] == "host" && entry["name"] == name.as_str())
                .and_then(|entry| entry["reachable"].as_bool());
            builder_status_row(
                name,
                id.as_str(),
                binding.map(|binding| binding.image.to_string()),
                reachability,
                saved.as_ref(),
                now,
            )
        })
        .collect()
}

fn builder_status_row(
    name: &str,
    host_id: &str,
    effective_image: Option<String>,
    reachable: Option<bool>,
    saved: Option<&thegn_core::host_db::HostRow>,
    now: i64,
) -> serde_json::Value {
    let age = |at: Option<i64>| at.map(|at| now.saturating_sub(at).max(0));
    let heartbeat_age = saved.and_then(|row| age(row.heartbeat));
    let headroom = saved.and_then(|row| row.headroom.as_ref());
    serde_json::json!({
        "name": name,
        "reachable": reachable,
        "heartbeat_age_secs": heartbeat_age,
        "heartbeat": heartbeat_age.map(|secs| format!("{secs}s ago")),
        "state": saved.and_then(|row| row.state.durable_tag()),
        "probe_age_secs": saved.and_then(|row| age(row.last_probe)),
        "headroom": headroom.map(crate::host_ui::headroom_line),
        "headroom_age_secs": saved.and_then(|row| age(row.last_headroom)),
        "host_id": host_id,
        "effective_image": effective_image,
        "saved_checkpoint": saved.and_then(|row| row.state.durable_tag()),
    })
}

fn escape_terminal_controls(value: &str) -> String {
    value.chars().flat_map(char::escape_default).collect()
}

fn probe_word(p: RuntimeProbe) -> &'static str {
    match p {
        RuntimeProbe::Present => "present",
        RuntimeProbe::Absent => "absent",
        RuntimeProbe::Unreachable => "unreachable (ssh transport failed)",
    }
}

/// Every ssh `[host.*]` as `(name, Placement::Ssh)`. Iroh/cloud/local hosts have
/// no directly-probeable ssh control transport here, so they're skipped.
fn remote_ssh_placements(cfg: &Config) -> Vec<(String, Placement)> {
    let mut names: Vec<&String> = cfg.host.keys().collect();
    names.sort();
    names
        .into_iter()
        .filter_map(|name| {
            let configured = cfg.host.get(name)?;
            if configured.reach == thegn_core::host_config::HostReach::Ssh
                && thegn_core::config_validate::validate_ssh_host_setting(
                    &format!("host.{name}.ssh.host"),
                    &configured.ssh.host,
                )
                .is_err()
            {
                return None;
            }
            let binding = cfg.host_binding(name)?;
            match binding.reach {
                thegn_core::host::Reach::Ssh(p) => Some((name.clone(), Placement::Ssh(p))),
                _ => None,
            }
        })
        .collect()
}

/// Runtime probe for each ssh `[host.*]`: is podman/docker/bwrap actually
/// present on the remote? Distinguishes a genuinely-absent runtime from an
/// *unreachable* host (ssh failed) — the false-negative that used to strand a
/// reachable remote on `Backend::None` and ship a `cd <local-path>` to it. Each
/// host always gets a fresh probe even if the earlier persistence pass failed;
/// after a fresh `Unreachable`, later backends are reported as not probed. Each
/// probe is `ConnectTimeout=10`-bounded. No-op when no ssh hosts are configured.
#[cfg(test)]
fn remote_sandbox_report(cfg: &Config) {
    let persistence = ssh_persistence_json(cfg);
    remote_sandbox_report_with_persistence(cfg, &persistence);
}

fn remote_sandbox_report_with_persistence(cfg: &Config, persistence: &serde_json::Value) {
    // The effective `[remote]` transport tuning every probe below rides.
    let t = cfg.remote.ssh_tune();
    let p = cfg.remote.control_plane_policy();
    outln!("Remote transport tuning ([remote])");
    outln!(
        "  keepalive          ServerAliveInterval={} CountMax={} TCPKeepAlive={}",
        t.keepalive_interval_secs,
        t.keepalive_count_max,
        if t.tcp_keepalive { "yes" } else { "no" }
    );
    outln!(
        "  connect/persist    ConnectTimeout={}s ControlPersist={}s",
        t.connect_timeout_secs,
        t.control_persist_secs
    );
    outln!(
        "  retry              {} attempts, {}ms..{}ms backoff; heal {:?}s",
        p.max_attempts,
        p.base_delay_ms,
        p.max_delay_ms,
        cfg.remote.heal_schedule().steps_secs
    );
    outln!("Remote sandbox runtime (live ssh probe)");
    let hosts = remote_ssh_placements(cfg);
    if hosts.is_empty() {
        outln!("  (no ssh [host.*] configured)");
    }
    let chain = shell_chain(cfg);
    for (name, placement) in hosts {
        outln!("  {name}{}", master_status(&placement));
        for (bname, probe) in host_runtime_probes(&chain, |bin| placement.probe_runtime(bin)) {
            outln!("    {:<10} {}", bname, host_runtime_probe_word(probe));
        }
    }
    ssh_env_report(cfg, persistence);
}

/// Result of reporting one backend on an ssh host: either this backend was
/// probed, or it was skipped because an earlier fresh backend probe on the
/// same host returned `Unreachable` and that evidence is reported explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostRuntimeProbe {
    Observed(RuntimeProbe),
    SkippedAfterUnreachable,
}

fn host_runtime_probe_word(probe: HostRuntimeProbe) -> &'static str {
    match probe {
        HostRuntimeProbe::Observed(probe) => probe_word(probe),
        HostRuntimeProbe::SkippedAfterUnreachable => {
            "unreachable (not probed: earlier backend probe was unreachable)"
        }
    }
}

fn host_runtime_json_word(probe: HostRuntimeProbe) -> &'static str {
    match probe {
        HostRuntimeProbe::Observed(RuntimeProbe::Present) => "present",
        HostRuntimeProbe::Observed(RuntimeProbe::Absent) => "absent",
        HostRuntimeProbe::Observed(RuntimeProbe::Unreachable) => "unreachable",
        HostRuntimeProbe::SkippedAfterUnreachable => "unreachable (not probed)",
    }
}

/// Runtime probe answer for each probeable backend of the chain on one ssh
/// host ("host"/"none" have no runtime to probe). The first backend is always
/// freshly probed, even when the earlier persistence pass failed, because a
/// transient persistence failure does not prove the later live probe fails.
/// If that fresh probe returns `Unreachable`, later backends are not probed and
/// are reported as `SkippedAfterUnreachable` rather than as fresh results.
fn host_runtime_probes(
    chain: &[String],
    mut probe: impl FnMut(&str) -> RuntimeProbe,
) -> Vec<(String, HostRuntimeProbe)> {
    let mut unreachable = false;
    chain
        .iter()
        .filter_map(|bname| {
            let backend = Backend::parse(bname)?;
            if backend == Backend::None {
                return None;
            }
            if unreachable {
                return Some((bname.clone(), HostRuntimeProbe::SkippedAfterUnreachable));
            }
            let answer = probe(backend.binary());
            unreachable = answer == RuntimeProbe::Unreachable;
            Some((bname.clone(), HostRuntimeProbe::Observed(answer)))
        })
        .collect()
}

/// Container runtimes probed on each ssh env's host.
const SSH_ENV_RUNTIMES: [&str; 2] = ["podman", "docker"];

/// The checkout doctor runs from, as a launch there would see it. An env with a
/// blank SSH destination inherits this worktree's recorded target, including
/// its jump host.
struct LaunchTarget {
    repo_root: std::path::PathBuf,
    worktree: std::path::PathBuf,
    loc: thegn_core::remote::GitLoc,
}

impl LaunchTarget {
    fn current() -> Self {
        use thegn_core::store::WorkspaceStore as _;
        let cwd = std::env::current_dir().unwrap_or_default();
        let worktree = current_worktree_root().unwrap_or_else(|| cwd.clone());
        let repo_root = thegn_core::repo::main_worktree(&cwd).unwrap_or_else(|| worktree.clone());
        let path = worktree.to_string_lossy().into_owned();
        // Read-only: doctor never creates or migrates the state DB.
        let location = doctor_db()
            .ready()
            .and_then(|db| db.location_for(&path).ok().flatten());
        let loc = thegn_core::remote::GitLoc::from_db(&path, location.as_deref());
        Self {
            repo_root,
            worktree,
            loc,
        }
    }
}

/// Every `[env.X] placement = "ssh"` as `(name, placement, panes use mosh)`.
pub(crate) fn ssh_env_placements(
    cfg: &Config,
) -> Vec<(String, thegn_core::placement::SshPlacement, bool)> {
    ssh_env_placements_at(cfg, &LaunchTarget::current())
}

/// [`ssh_env_placements`] for a given launch target. Each env is resolved as
/// launch resolves it; one with no usable destination there is left out.
fn ssh_env_placements_at(
    cfg: &Config,
    target: &LaunchTarget,
) -> Vec<(String, thegn_core::placement::SshPlacement, bool)> {
    let mut names: Vec<&String> = cfg.env.keys().collect();
    names.sort();
    names
        .into_iter()
        .filter_map(|name| {
            if cfg.env[name].placement != thegn_core::config::PlacementMode::Ssh {
                return None;
            }
            let selected = thegn_core::sandbox_pin::EnvSelection {
                name: Some(name.clone()),
                profile: None,
            };
            let environment = cfg.resolve_env_loop_safe(
                &target.repo_root,
                &target.loc,
                &target.worktree,
                &selected,
            );
            let Placement::Ssh(mut ssh) = environment.placement else {
                return None;
            };
            ssh.host = ssh.host.trim().to_string();
            if ssh.port == 0 {
                ssh.port = 22;
            }
            // The destination becomes an ssh argv word ahead of `--`.
            if ssh.host.is_empty()
                || thegn_core::config_validate::validate_ssh_host_setting(
                    &format!("env.{name}.ssh.host"),
                    &ssh.host,
                )
                .is_err()
            {
                return None;
            }
            let mosh = ssh.pane_transport() == thegn_core::placement::TransportKind::Mosh;
            Some((name.clone(), ssh, mosh))
        })
        .collect()
}

/// Doctor lines for one ssh env from already-gathered probe answers (pure, so
/// the wording is unit-tested without ssh). `dtach` doubles as the reachability
/// probe: when it is `Unreachable` the other probes are skipped (they would only
/// repeat the same bounded timeout) and the single line says so.
fn ssh_env_lines(
    name: &str,
    mosh_transport: bool,
    mosh_client: bool,
    none_backend: bool,
    dtach: RuntimeProbe,
    mosh: RuntimeProbe,
    runtimes: &[(&str, RuntimeProbe)],
) -> Vec<String> {
    let mut out = vec![format!("  env {name}")];
    if dtach == RuntimeProbe::Unreachable {
        out.push(
            "    reachable   NO (ssh probe failed or timed out) — check the host, key and network"
                .into(),
        );
        return out;
    }
    out.push("    reachable   yes".into());
    out.push(format!("    mosh-server {}", probe_word(mosh)));
    out.push(format!("    dtach       {}", probe_word(dtach)));
    let persistence = ssh_persistence_status(mosh_transport, dtach, mosh_client, mosh);
    if persistence == "not_persistent" {
        out.push("    refusing to start this ssh pane; no usable persistence path".into());
        out.push(format!(
            "    next step: {}",
            ssh_persistence_remedy(mosh_transport)
        ));
    }
    for (bin, probe) in runtimes {
        out.push(format!("    {bin:<11} {}", probe_word(*probe)));
    }
    let any_runtime = runtimes.iter().any(|(_, p)| *p == RuntimeProbe::Present);
    if !any_runtime && !none_backend {
        out.push(
            "    no container runtime found: install podman or docker there, or set \
             [env.NAME.sandbox] backend = \"none\" (runs bare on that host, no sandbox)"
                .replace("NAME", name),
        );
    }
    out
}

/// Preflight each ssh env with a short bounded ssh probe per binary
/// (`REMOTE_PROBE_TIMEOUT`); an unreachable host stops after the first probe.
fn ssh_env_report(cfg: &Config, persistence: &serde_json::Value) {
    let envs = ssh_env_placements(cfg);
    if envs.is_empty() {
        return;
    }
    outln!("Remote sandbox runtime — ssh envs ([env.*] placement = \"ssh\")");
    for (name, ssh, mosh_transport) in envs {
        let placement = Placement::Ssh(ssh);
        let none_backend =
            cfg.env[&name].sandbox.backend == Some(thegn_core::config::SandboxBackend::None);
        let row = persistence
            .as_array()
            .into_iter()
            .flatten()
            .find(|row| row["source"] == "env" && row["name"] == name);
        let dtach = row
            .and_then(|row| row["dtach"].as_str())
            .map(runtime_probe_from_word)
            .unwrap_or(RuntimeProbe::Unreachable);
        let mosh = row
            .and_then(|row| row["mosh_server"].as_str())
            .map(runtime_probe_from_word)
            .unwrap_or(RuntimeProbe::Unreachable);
        let mosh_client = row
            .and_then(|row| row["mosh_client"].as_str())
            .is_some_and(|client| client == "present");
        let runtimes = if dtach == RuntimeProbe::Unreachable {
            Vec::new()
        } else {
            // Only an OCI runtime holds a remote worktree; a host-toolchain
            // backend (bwrap, nspawn) from the local `[sandbox]` chain is dropped
            // on an ssh placement, so it is not probed here.
            SSH_ENV_RUNTIMES
                .iter()
                .map(|bin| (*bin, placement.probe_runtime(bin)))
                .collect()
        };
        for line in ssh_env_lines(
            &name,
            mosh_transport,
            mosh_client,
            none_backend,
            dtach,
            mosh,
            &runtimes,
        ) {
            outln!("{line}");
        }
        if let Some(line) = row.and_then(failed_hop_line) {
            outln!("    {line}");
        }
    }
    outln!("");
    ssh_job_runner_report(cfg);
}

/// Probe each SSH environment with the bounded check used by the job runner.
fn ssh_job_runner_report(cfg: &Config) {
    let lines =
        ssh_job_runner_lines_with(
            cfg,
            |spec| match thegn_svc::ssh_job::SshSelectedRunner::new(spec.clone()) {
                Ok(runner) => runner
                    .with_builder_config(
                        cfg.env
                            .get(&spec.env)
                            .map(|env| env.builder.clone().unwrap_or_default())
                            .unwrap_or_default(),
                    )
                    .check()
                    .line(&spec.env, &spec.target.host, spec.max_heavy),
                Err(error) => format!("ssh runner {}: invalid: {error}", spec.env),
            },
        );
    if lines.is_empty() {
        return;
    }
    outln!("SSH job runners");
    for line in lines {
        outln!("  {line}");
    }
}

fn ssh_job_runner_lines_with(
    cfg: &Config,
    mut check: impl FnMut(&thegn_svc::ssh_job::SshRunnerSpec) -> String,
) -> Vec<String> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let root = thegn_core::repo::main_worktree(&cwd).unwrap_or(cwd);
    let project = crate::selected_runner::project_key(&root)
        .unwrap_or_else(|| thegn_core::repo::repo_name_from_path(&root));
    let mut envs = ssh_env_placements(cfg);
    envs.sort_by(|left, right| left.0.cmp(&right.0));
    envs.into_iter()
        .map(|(name, _ssh, _)| {
            let target =
                crate::selected_runner::effective_ssh_target(cfg, &name, &cfg.env[&name], &project);
            let target = match target {
                Ok(target) => target,
                Err(error) => return format!("ssh runner {name}: invalid: {error}"),
            };
            let spec = thegn_svc::ssh_job::SshRunnerSpec {
                env: name,
                project: project.clone(),
                target,
                max_heavy: 1,
                root: root.clone(),
            };
            check(&spec)
        })
        .collect()
}

fn runtime_probe_from_word(word: &str) -> RuntimeProbe {
    match word {
        "present" => RuntimeProbe::Present,
        "absent" => RuntimeProbe::Absent,
        _ => RuntimeProbe::Unreachable,
    }
}

/// Status for `ssh -O check` (or a stand-in in tests), preserving timeouts as
/// unknown rather than claiming that the socket is stale and will be cleared.
fn control_master_check_status(command: std::process::Command) -> &'static str {
    let run = doctor_probe(command);
    if run.success() {
        "  (ControlMaster alive)"
    } else if matches!(&run.end, thegn_proc::End::TimedOut) {
        "  (ControlMaster check timed out — status unknown)"
    } else {
        "  (ControlMaster socket STALE — cleared on next connect)"
    }
}

/// One-word ControlMaster status for an ssh host: is a multiplex socket on
/// disk, and does the master behind it answer `ssh -O check`?
// off-loop: doctor is a synchronous CLI; `-O check` pings a local unix socket.
fn master_status(placement: &thegn_core::placement::Placement) -> String {
    let thegn_core::placement::Placement::Ssh(p) = placement else {
        return String::new();
    };
    let sock = match thegn_core::remote::control_mux(&p.mux_key()) {
        thegn_core::remote::ControlMux::Auto { path } => path,
        thegn_core::remote::ControlMux::Off(reason) => {
            return format!("  (multiplexing off: {})", reason.as_str());
        }
    };
    if !sock.exists() {
        return "  (no ControlMaster socket)".into();
    }
    let mut command = std::process::Command::new("ssh");
    command
        .arg("-o")
        .arg(format!("ControlPath={}", sock.display()))
        .args(["-O", "check", &p.host]);
    control_master_check_status(command).into()
}

fn remote_sandbox_json(cfg: &Config) -> serde_json::Value {
    let chain = shell_chain(cfg);
    let mut map = serde_json::Map::new();
    for (name, placement) in remote_ssh_placements(cfg) {
        let backends = host_runtime_probes(&chain, |bin| placement.probe_runtime(bin))
            .into_iter()
            .map(|(bname, probe)| {
                (
                    bname,
                    serde_json::Value::from(host_runtime_json_word(probe)),
                )
            })
            .collect::<serde_json::Map<_, _>>();
        map.insert(name, serde_json::Value::Object(backends));
    }
    serde_json::Value::Object(map)
}

/// Sorted names of managed-sandbox `[env.*]` entries that declare a provider.
/// Agent-only workers are reported separately and are not sandbox cache
/// participants.
fn provider_env_names(cfg: &Config) -> Vec<&String> {
    let mut names: Vec<&String> = cfg
        .env
        .iter()
        .filter(|(_, e)| {
            e.placement != thegn_core::config::PlacementMode::AgentOnly
                && !e.provider.provider.trim().is_empty()
        })
        .map(|(n, _)| n)
        .collect();
    names.sort();
    names
}

/// Readiness facts for agent-only Claude Cloud environments. The worker
/// adapter is not integrated yet, so these environments cannot run workers.
fn worker_readiness_json(cfg: &Config) -> serde_json::Value {
    serde_json::Value::Array(
        cfg.env
            .iter()
            .filter(|(_, env)| {
                env.placement == thegn_core::config::PlacementMode::AgentOnly
                    && env.provider.provider.trim() == "claude-cloud"
            })
            .map(|(name, _)| {
                serde_json::json!({
                    "env": name,
                    "provider": "claude-cloud",
                    "ready": false,
                    "reason": "Claude Cloud worker adapter is not integrated",
                })
            })
            .collect(),
    )
}

fn worker_readiness_report(cfg: &Config) {
    let readiness = worker_readiness_json(cfg);
    let Some(rows) = readiness.as_array() else {
        return;
    };
    if rows.is_empty() {
        return;
    }
    outln!("Cloud worker readiness");
    for row in rows {
        outln!(
            "  {} unavailable — Claude Cloud worker adapter is not integrated",
            row["env"].as_str().unwrap_or("agent-only env")
        );
    }
}

/// The flake devShell attr a sandbox for this env enters: the per-env
/// `[env.*.sandbox] devshell` override, else the global `[sandbox] devshell`,
/// else `default`.
fn env_devshell(cfg: &Config, e: &thegn_core::config::EnvConfig) -> String {
    e.sandbox
        .devshell
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| Some(cfg.sandbox.devshell.trim()).filter(|s| !s.is_empty()))
        .unwrap_or("default")
        .to_string()
}

fn signer_line(
    status: &crate::nix_signing::InstallKeyStatus,
    plan: crate::nix_signing::HostCachePlanFacts,
) -> String {
    use crate::nix_signing::InstallKeyStatus;

    let report = crate::nix_signing::cache_signing_report(status, plan);
    let require_sigs = if report.require_sigs_explicit {
        "yes (explicit)"
    } else {
        "yes (nix default)"
    };
    match status {
        InstallKeyStatus::Present { name } => {
            format!(
                "signer: {name} · admission: {} · store: {} · closure: {} · sharing: {} · verification: {} · require_sigs: {require_sigs}",
                report.admission_state,
                report.selected_store,
                report.closure_scope,
                report.sharing_scope,
                report.verification
            )
        }
        InstallKeyStatus::Missing => {
            format!(
                "signer: none · admission: {} · store: {} · closure: {} · sharing: {} · verification: {} · require_sigs: {require_sigs}",
                report.admission_state,
                report.selected_store,
                report.closure_scope,
                report.sharing_scope,
                report.verification
            )
        }
        InstallKeyStatus::Invalid(reason) => {
            let reason = reason.chars().take(16).collect::<String>();
            format!(
                "signer: INVALID ({reason}); admission: {}\n               store: {} · closure: {} · sharing: {} · verification: {} · require_sigs: {require_sigs}",
                report.admission_state,
                report.selected_store,
                report.closure_scope,
                report.sharing_scope,
                report.verification
            )
        }
    }
}

/// A substituter URL for JSON output: `user:password@` userinfo and
/// secret-named query parameters become the placeholder while the host, path
/// and unrelated parameters stay readable. Terminal escaping stays at the text
/// renderer so valid URL characters such as apostrophes survive here.
fn binary_cache_url_redacted(url: &str) -> String {
    thegn_core::log_redact::redact_text_line(url.trim())
}

/// A substituter URL on the text report's single terminal line: redacted like
/// the JSON field and with control characters escaped.
fn binary_cache_url_display(url: &str) -> String {
    escape_path_display(&binary_cache_url_redacted(url))
}

/// Provider dev-env caching health: for each `[env.*]` with a provider, the
/// devShell attr its sandbox enters, whether a persistent binary cache is
/// configured, and — when `host_cache = true` — whether the resident musl bridge
/// that carries the :8484 reverse-tunnel cache is actually resolvable. A
/// host_cache with NO bridge silently no-ops: the sprite's nix.conf gets no
/// working substituter and the devShell builds from source. Detection only.
fn provider_cache_report(cfg: &Config) {
    outln!("Provider dev-env cache ([env.*.provider])");
    let names = provider_env_names(cfg);
    if names.is_empty() {
        outln!("  (no provider envs configured)");
        return;
    }
    let signer = names
        .iter()
        .any(|name| cfg.env[*name].provider.host_cache)
        .then(crate::nix_signing::install_key_status);
    let bridge = crate::bridge_sup::bridge_binary_path();
    // The local VPS ledger is the same for every env: read it and the
    // provider-wide counts at most once.
    let mut ledger: Option<Vec<thegn_svc::vps::registry::VpsRecord>> = None;
    let mut sprites_counts: Option<(usize, usize)> = None;
    let mut vercel_counts: Option<(usize, usize)> = None;
    for name in names {
        let e = &cfg.env[name];
        let p = &e.provider;
        let cache = if p.binary_cache_url.trim().is_empty() {
            "cache=(none — set binary_cache_url)".to_string()
        } else {
            format!("cache={}", binary_cache_url_display(&p.binary_cache_url))
        };
        outln!(
            "  {name:<12} {} · devshell={} · {cache}",
            p.provider.trim(),
            env_devshell(cfg, e),
        );
        if let Some(note) = provider_cache_lifecycle_note(p.provider.trim()) {
            outln!("{note}");
        }
        if let Some(note) = provider_maintenance_note(p.provider.trim()) {
            outln!("{note}");
        }
        if sprite_cli_required(p) && thegn_core::util::which_path("sprite").is_none() {
            outln!(
                "               exec = \"cli\" but the `sprite` CLI is MISSING from PATH — install it, or use exec = \"auto\" (native exec, no CLI)"
            );
        }
        if let Some(warning) = ignored_cli_bridge(p) {
            outln!("               {warning}");
        }
        if is_sprites(p) {
            outln!(
                "               API: Sprites {} · reachability: {}",
                p.api_version.unwrap_or(1),
                sprites_api_reachability(p)
            );
            let counts = *sprites_counts.get_or_insert_with(|| {
                sprites_ledger_counts(ledger.get_or_insert_with(thegn_svc::vps::registry::list))
            });
            for line in sprites_report_lines(p, bridge.is_some(), counts) {
                outln!("               {line}");
            }
        }
        if is_vercel(p) {
            let (expired, orphans) = *vercel_counts.get_or_insert_with(|| {
                vercel_ledger_counts(ledger.get_or_insert_with(thegn_svc::vps::registry::list))
            });
            for line in vercel_report_lines(p, vercel_token_resolves(p), expired, orphans) {
                outln!("               {line}");
            }
        }
        if p.host_cache && !is_vercel(p) {
            match &bridge {
                Some(pth) => outln!("               host_cache: on (bridge {})", pth.display()),
                None => {
                    outln!("               host_cache: ON but BRIDGE MISSING — sprites build the");
                    outln!("               devShell FROM SOURCE. Fix: `just bridge` (or install");
                    outln!(
                        "               `.#default`, which bundles `thegn-musl`), then restart."
                    );
                }
            }
            if let Some(status) = signer.as_ref() {
                outln!(
                    "               {}",
                    signer_line(
                        status,
                        crate::nix_signing::host_cache_plan_facts(
                            p.host_cache,
                            bridge.is_some(),
                            !is_vercel(p),
                        )
                    )
                );
            }
        }
    }
}

/// Whether a provider env still needs the vendor `sprite` CLI on PATH: only a
/// sprites env pinned to `exec = "cli"`. `auto`/`api` attach over the native
/// exec API and the control plane rides `thegn sprite-exec`, so a missing
/// `sprite` binary is not a fault there and doctor says nothing.
fn sprite_cli_required(pc: &thegn_core::config::EnvProviderConfig) -> bool {
    matches!(
        EnvProviderKind::of(pc.provider.trim()),
        EnvProviderKind::Sprites
    ) && matches!(pc.exec, thegn_core::config::ProviderExecMode::Cli)
}

fn is_sprites(pc: &thegn_core::config::EnvProviderConfig) -> bool {
    matches!(
        EnvProviderKind::of(pc.provider.trim()),
        EnvProviderKind::Sprites
    )
}

fn sprites_api_reachability(pc: &thegn_core::config::EnvProviderConfig) -> &'static str {
    let provider = match crate::provider_factory::provider_for_inventory(pc) {
        Ok(provider) => provider,
        Err(error) if error.contains("could not be resolved") => return "token unresolved",
        Err(_) => return "configuration unavailable",
    };
    match crate::agent::block_on_provider(|| async move {
        tokio::time::timeout(std::time::Duration::from_secs(8), provider.list())
            .await
            .map_err(|_| anyhow::anyhow!("Sprites reachability probe timed out"))
    }) {
        Ok(Ok(_)) => "reachable",
        Ok(Err(error)) => {
            if error
                .downcast_ref::<thegn_svc::provider::SpritesRateLimitError>()
                .is_some()
            {
                return "reachable (rate limited)";
            }
            let error = format!("{error:#}").to_ascii_lowercase();
            if error.contains("401")
                || error.contains("403")
                || error.contains("authentication expired")
            {
                "token rejected"
            } else if error.contains("409") || error.contains("400") {
                "API version rejected"
            } else {
                "network failure"
            }
        }
        Err(_) => "network failure",
    }
}

/// `(recorded, creating)` over the local ledger (no network): sprites records.
fn sprites_ledger_counts(records: &[thegn_svc::vps::registry::VpsRecord]) -> (usize, usize) {
    let mine = || records.iter().filter(|r| r.provider == "sprites");
    (
        mine().count(),
        mine().filter(|r| r.state == "creating").count(),
    )
}

/// The configured sprites memory limit in MiB (`min_ram_gb × 1024`), or `None`
/// for the platform default.
fn sprites_memory_limit_mb(pc: &thegn_core::config::EnvProviderConfig) -> Option<u64> {
    (pc.min_ram_gb > 0).then(|| u64::from(pc.min_ram_gb) * 1024)
}

/// Hold ceiling (seconds) a headless session keeps the sprite awake for.
fn sprites_hold_ceiling_secs(pc: &thegn_core::config::EnvProviderConfig) -> u64 {
    thegn_core::sprite_hold::ceiling_secs(None, pc.max_lifetime_secs)
}

/// The per-sprites-env doctor lines: bridge binary, ledger, memory limit,
/// keep-awake. Offline: no sprites API call.
fn sprites_report_lines(
    pc: &thegn_core::config::EnvProviderConfig,
    bridge_present: bool,
    ledger: (usize, usize),
) -> Vec<String> {
    let bridge = if bridge_present {
        "bridge binary: present".to_string()
    } else {
        "bridge binary: MISSING — run `just bridge`".to_string()
    };
    let memory = match sprites_memory_limit_mb(pc) {
        Some(mb) => format!("memory limit: {mb} MiB"),
        None => "memory limit: platform default".to_string(),
    };
    let hold_secs = sprites_hold_ceiling_secs(pc);
    let hours = hold_secs.div_ceil(3600);
    vec![
        bridge,
        format!(
            "ownership ledger: {} recorded, {} creating",
            ledger.0, ledger.1
        ),
        memory,
        format!("keep-awake: headless sessions hold the sprite up to {hours}h"),
    ]
}

fn is_vercel(pc: &thegn_core::config::EnvProviderConfig) -> bool {
    matches!(
        EnvProviderKind::of(pc.provider.trim()),
        EnvProviderKind::Vercel
    )
}

/// Presence only, offline: does the env's token ref resolve? Never prints or
/// returns the value.
fn vercel_token_resolves(pc: &thegn_core::config::EnvProviderConfig) -> bool {
    crate::secret::resolve_present_cached(&crate::env_ui::effective_token_env(pc))
}

/// `(expired, orphans)` over the local ledger (no network): `expired` are
/// vercel records the lifetime reaper stopped; orphans are vercel records whose
/// create intent never reached `ready`.
fn vercel_ledger_counts(records: &[thegn_svc::vps::registry::VpsRecord]) -> (usize, usize) {
    let mine = || records.iter().filter(|r| r.provider == "vercel");
    (
        mine().filter(|r| r.state == "expired").count(),
        mine().filter(|r| r.state == "creating").count(),
    )
}

/// Keys set on a vercel env that the kind ignores (no ssh, no resident bridge).
fn vercel_ignored_keys(pc: &thegn_core::config::EnvProviderConfig) -> Vec<&'static str> {
    let mut v = Vec::new();
    if pc.host_cache {
        v.push("host_cache");
    }
    if matches!(pc.connect, thegn_core::config::ProviderConnect::Ssh) {
        v.push("connect = \"ssh\"");
    }
    // `transport` defaults to mosh, so only an explicit ssh is detectable.
    if matches!(pc.transport, thegn_core::config::RemoteTransport::Ssh) {
        v.push("transport");
    }
    v
}

fn vercel_report_lines(
    pc: &thegn_core::config::EnvProviderConfig,
    token_resolves: bool,
    expired: usize,
    orphans: usize,
) -> Vec<String> {
    let yn = |b: bool| if b { "yes" } else { "no" };
    let mut out = vec![
        format!(
            "team_id set: {} · project_id set: {}",
            yn(!pc.team_id.trim().is_empty()),
            yn(!pc.project_id.trim().is_empty())
        ),
        format!("token ref resolves: {}", yn(token_resolves)),
    ];
    for key in vercel_ignored_keys(pc) {
        out.push(format!("warning: {key} is set but ignored for vercel"));
    }
    out.push(format!(
        "ledger: {expired} expired (pull with `thegn env pull`), {orphans} orphan"
    ));
    out
}

/// THE-2054: a sprites env on `exec = "auto"`/`"api"` that still carries a
/// vendor-CLI `exec_command` / `interactive_command`. Those keys are bridges for
/// `exec = "cli"` only and are ignored otherwise; say so rather than let a stale
/// key look load-bearing.
fn ignored_cli_bridge(pc: &thegn_core::config::EnvProviderConfig) -> Option<&'static str> {
    let sprites = matches!(
        EnvProviderKind::of(pc.provider.trim()),
        EnvProviderKind::Sprites
    );
    let bridge_set = !pc.exec_command.is_empty() || !pc.interactive_command.is_empty();
    (sprites && !matches!(pc.exec, thegn_core::config::ProviderExecMode::Cli) && bridge_set)
        .then_some(
            "exec_command / interactive_command are set but ignored (exec = \"auto\"/\"api\" uses the native API and `thegn sprite-exec`); remove them or set exec = \"cli\"",
        )
}

/// One agent-only env's doctor result: `Err` when its rows could not be
/// produced (provider unavailable on this channel, ledger unopenable).
type WorkerDoctorEnv = (
    crate::worker_reaper::WorkerEnv,
    Result<Vec<DoctorRow>, String>,
);

/// The worker doctor framework's rows for every agent-only env (THE-2881).
/// Empty when none is configured: the stable channel clamps agent-only envs
/// away, so the section is hidden there rather than printed as unverified.
fn worker_doctor(cfg: &Config) -> Vec<WorkerDoctorEnv> {
    let envs = crate::worker_reaper::agent_only_envs(cfg);
    if envs.is_empty() {
        return Vec::new();
    }
    let ledger = match thegn_core::db::Db::open_read_only_current() {
        Ok(Some(db)) => thegn_svc::worker::WorkerLedger::new(db),
        Ok(None) => match thegn_core::db::Db::open_memory() {
            Ok(db) => thegn_svc::worker::WorkerLedger::new(db),
            Err(_) => {
                return envs
                    .into_iter()
                    .map(|env| (env, Err("state database unreadable".to_string())))
                    .collect();
            }
        },
        Err(_) => {
            return envs
                .into_iter()
                .map(|env| (env, Err("state database unreadable".to_string())))
                .collect();
        }
    };
    let all_rows = crate::agent::block_on_provider(|| ledger.list(None)).unwrap_or_default();
    envs.into_iter()
        .map(|env| {
            let rows = match crate::worker_reaper::runtime_for(&env, ledger.clone()) {
                None => {
                    let scoped: Vec<_> = all_rows
                        .iter()
                        .filter(|row| {
                            row.provider == env.provider
                                && row.env == env.name
                                && row.provider_account == env.account
                        })
                        .cloned()
                        .collect();
                    let mut rows = thegn_svc::worker::doctor::shared_rows(
                        &thegn_svc::worker::doctor::SharedInputs {
                            rows: &scoped,
                            all_rows: &all_rows,
                            unrecorded: None,
                            inventory_complete: None,
                            workers: &cfg.workers,
                            billing: thegn_core::worker::BillingClass::Included,
                        },
                    );
                    rows.extend(thegn_svc::worker::doctor::provider_rows(Err(
                        "provider adapter unavailable".into(),
                    )));
                    Ok(rows)
                }
                Some(runtime) => crate::agent::block_on_provider(|| async {
                    Ok(runtime
                        .doctor_rows(&cfg.workers, thegn_svc::worker::doctor::DEFAULT_TIMEOUT)
                        .await)
                })
                .map_err(|error| format!("{error:#}")),
            };
            (env, rows)
        })
        .collect()
}

fn worker_doctor_json(envs: &[WorkerDoctorEnv]) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for (env, rows) in envs {
        let entry = match rows {
            Ok(rows) => serde_json::json!({
                "provider": env.provider,
                "rows": rows,
            }),
            Err(error) => serde_json::json!({
                "provider": env.provider,
                "error": error,
                "rows": [],
            }),
        };
        map.insert(env.name.clone(), entry);
    }
    serde_json::Value::Object(map)
}

fn worker_doctor_lines(envs: &[WorkerDoctorEnv]) -> Vec<String> {
    if envs.is_empty() {
        return Vec::new();
    }
    let mut out = vec!["Agent-only workers ([env.*] placement = \"agent-only\")".to_string()];
    for (env, rows) in envs {
        out.push(format!("  {:<12} {}", env.name, env.provider));
        match rows {
            Err(error) => out.push(format!("    WARNING: {error}")),
            Ok(rows) => {
                for row in rows {
                    out.push(format!(
                        "    {:<5} {:<22} {}",
                        row.level.as_str(),
                        row.check,
                        row.detail
                    ));
                }
            }
        }
    }
    out
}

fn worker_doctor_report(envs: &[WorkerDoctorEnv]) {
    for line in worker_doctor_lines(envs) {
        outln!("{line}");
    }
}

fn provider_cache_lifecycle_note(provider: &str) -> Option<&'static str> {
    let kind = EnvProviderKind::of(provider);
    if kind == EnvProviderKind::Vercel {
        Some("               lifecycle not verified on a live account")
    } else {
        kind.live_unverified()
            .then_some("               experimental: lifecycle not verified on a live account")
    }
}

/// Path settings are eventually passed to filesystem and subprocess APIs. Keep
/// control characters visible as escaped text and name the key that needs repair.
fn path_setting_warnings(cfg: &Config) -> Vec<String> {
    let mut warnings = Vec::new();
    let mut check = |key: &str, value: &str| {
        if value.chars().any(char::is_control) {
            warnings.push(format!(
                "{key} = {value:?} contains control characters; remove them from the path"
            ));
        }
    };
    check("worktrees_dir", &cfg.worktrees_dir);
    check("projects_dir", &cfg.workspaces_dir);
    check("stats.disk_path", &cfg.stats.disk_path);
    for (index, path) in cfg.repo_roots.iter().enumerate() {
        check(&format!("repo_roots[{index}]"), path);
    }
    warnings
}

/// Keep configured path values on one terminal line while preserving ordinary
/// path characters verbatim.
fn escape_path_display(value: &str) -> String {
    value.chars().flat_map(char::escape_debug).collect()
}

fn path_setting_warnings_json(cfg: &Config) -> serde_json::Value {
    serde_json::Value::Array(
        path_setting_warnings(cfg)
            .into_iter()
            .map(serde_json::Value::String)
            .collect(),
    )
}

fn path_setting_warnings_report(cfg: &Config) {
    let warnings = path_setting_warnings(cfg);
    if warnings.is_empty() {
        return;
    }
    outln!("Path settings");
    for warning in warnings {
        outln!("  WARNING: {warning}");
    }
}

/// The upstream-maintenance line for a provider kind, printed after the
/// experimental line. Daytona only (vendor documentation; not executed by
/// thegn).
fn provider_maintenance_note(provider: &str) -> Option<&'static str> {
    (EnvProviderKind::of(provider) == EnvProviderKind::Daytona).then_some(
        "               maintenance: upstream is closed-core and archived; the CLI split into \
         `daytona-v0` (legacy) and `daytona` (v2 alpha); thegn's exec handle moves to the ssh \
         gateway (WS08)",
    )
}

fn provider_cache_json(cfg: &Config) -> serde_json::Value {
    let names = provider_env_names(cfg);
    let signer = names
        .iter()
        .any(|name| cfg.env[*name].provider.host_cache)
        .then(crate::nix_signing::install_key_status);
    provider_cache_json_with(cfg, signer.as_ref())
}

fn provider_cache_json_with(
    cfg: &Config,
    signer: Option<&crate::nix_signing::InstallKeyStatus>,
) -> serde_json::Value {
    provider_cache_json_from(cfg, signer, &mut thegn_svc::vps::registry::list)
}

/// `provider_cache_json_with` with the local VPS ledger read injected. The
/// ledger is the same for every env, so it is read at most once per report
/// (and not at all without a sprites or vercel env) instead of once per env.
fn provider_cache_json_from(
    cfg: &Config,
    signer: Option<&crate::nix_signing::InstallKeyStatus>,
    read_ledger: &mut dyn FnMut() -> Vec<thegn_svc::vps::registry::VpsRecord>,
) -> serde_json::Value {
    let mut ledger: Option<Vec<thegn_svc::vps::registry::VpsRecord>> = None;
    let mut sprites_counts: Option<(usize, usize)> = None;
    let mut vercel_counts: Option<(usize, usize)> = None;
    let bridge_present = crate::bridge_sup::bridge_binary_path().is_some();
    let missing = crate::nix_signing::InstallKeyStatus::Missing;
    let mut map = serde_json::Map::new();
    for name in provider_env_names(cfg) {
        let e = &cfg.env[name];
        let p = &e.provider;
        let kind = EnvProviderKind::of(p.provider.trim());
        let report = crate::nix_signing::cache_signing_report(
            signer.unwrap_or(&missing),
            crate::nix_signing::host_cache_plan_facts(p.host_cache, bridge_present, !is_vercel(p)),
        );
        let mut vercel = serde_json::Value::Null;
        if is_vercel(p) {
            let (expired, orphans) = *vercel_counts.get_or_insert_with(|| {
                vercel_ledger_counts(ledger.get_or_insert_with(&mut *read_ledger))
            });
            vercel = serde_json::json!({
                "team_id_set": !p.team_id.trim().is_empty(),
                "project_id_set": !p.project_id.trim().is_empty(),
                "token_resolves": vercel_token_resolves(p),
                "ignored_keys": vercel_ignored_keys(p),
                "expired": expired,
                "orphans": orphans,
            });
        }
        let mut entry = serde_json::json!({
            "provider": p.provider.trim(),
            "live_verified": !kind.live_unverified(),
            "devshell": env_devshell(cfg, e),
            "binary_cache_url": binary_cache_url_redacted(&p.binary_cache_url),
            "host_cache": p.host_cache,
            "bridge_present": bridge_present,
            "host_cache_effective": report.admission_state == "configured and admitted",
            "host_cache_admission_state": report.admission_state,
            "selected_store": report.selected_store,
            "signer": report.signer,
            "signer_state": report.signer_state,
            "scope": report.scope,
            "closure_scope": report.closure_scope,
            "sharing_scope": report.sharing_scope,
            "verification": report.verification,
            "require_sigs": report.require_sigs,
            "require_sigs_explicit": report.require_sigs_explicit,
        });
        if !vercel.is_null() {
            entry["vercel"] = vercel;
        }
        if is_sprites(p) {
            let (recorded, creating) = *sprites_counts.get_or_insert_with(|| {
                sprites_ledger_counts(ledger.get_or_insert_with(&mut *read_ledger))
            });
            entry["sprites_ledger"] = serde_json::json!({
                "recorded": recorded,
                "creating": creating,
            });
            entry["sprites_memory_limit_mb"] = serde_json::json!(sprites_memory_limit_mb(p));
            entry["sprites_hold_ceiling_secs"] = serde_json::json!(sprites_hold_ceiling_secs(p));
            entry["sprites_api_version"] = serde_json::json!(p.api_version.unwrap_or(1));
            entry["sprites_api_reachability"] = serde_json::json!(sprites_api_reachability(p));
        }
        map.insert(name.clone(), entry);
    }
    serde_json::Value::Object(map)
}

fn warm_pool_rows_json(
    rows: &[thegn_core::db::PoolSpare],
    now: i64,
    cfg: &Config,
) -> Vec<serde_json::Value> {
    rows.iter()
        .map(|row| {
            let reason = match row.state.as_str() {
                "claimed" => {
                    "claimed, but no worktree is bound to it (its worktree was deleted or closed)"
                        .into()
                }
                "quarantined" => row.quarantine_reason.clone().unwrap_or_else(|| {
                    "quarantined (left for the operator; cause not recorded)".into()
                }),
                state => format!("state {state}"),
            };
            serde_json::json!({
                "sandbox": row.sandbox_name,
                "repo": row.repo_path,
                "env": row.env_name,
                "state": row.state,
                "reason": reason,
                "age_secs": thegn_core::time_policy::age_seconds(now, row.updated_at),
                "provider_configured": crate::provision_gate::poolable_env(cfg, &row.env_name),
            })
        })
        .collect()
}

fn warm_pool_json(cfg: &Config) -> serde_json::Value {
    match doctor_db() {
        DoctorDb::Ready(db) => match thegn_core::store::PoolStore::unattended_pool_spares(&db) {
            Ok(rows) => serde_json::json!({
                "state_db": "ok",
                "spares": warm_pool_rows_json(&rows, thegn_core::util::now(), cfg),
            }),
            Err(error) => serde_json::json!({
                "state_db": format!("unavailable: {error:#}"),
                "spares": [],
            }),
        },
        other => serde_json::json!({
            "state_db": other.describe(),
            "spares": [],
        }),
    }
}

fn warm_pool_report(cfg: &Config) {
    outln!("Warm pool (provider spares needing review)");
    let report = warm_pool_json(cfg);
    let state_db = report["state_db"]
        .as_str()
        .unwrap_or("unavailable: invalid report");
    if state_db != "ok" {
        outln!("  state DB      {state_db}");
        return;
    }
    let Some(spares) = report["spares"].as_array() else {
        outln!("  state DB      unavailable: invalid spare report");
        return;
    };
    if spares.is_empty() {
        outln!("  needing review  none");
        return;
    }
    outln!("  needing review  {} spare(s)", spares.len());
    for spare in spares {
        let sandbox = spare["sandbox"].as_str().unwrap_or("?");
        let state = spare["state"].as_str().unwrap_or("?");
        let repo = spare["repo"].as_str().unwrap_or("?");
        let env = spare["env"].as_str().unwrap_or("?");
        let age = spare["age_secs"]
            .as_u64()
            .map_or_else(|| "?".to_string(), |seconds| seconds.to_string());
        let reason = spare["reason"]
            .as_str()
            .map(sanitize_warm_pool_reason)
            .unwrap_or_else(|| "unknown reason".to_string());
        outln!("    {sandbox}  {state}  repo={repo} env={env} age={age}s  — {reason}");
    }
    outln!(
        "  resolve       thegn will not destroy these on its own; check each sandbox in its provider's console or CLI and destroy it there if nothing uses it"
    );
}

fn sanitize_warm_pool_reason(reason: &str) -> String {
    let sanitized = crate::provision_recover::sanitize_detail(reason);
    let mut redacted = String::with_capacity(sanitized.len());
    let mut rest = sanitized.as_str();
    while let Some(index) = rest.find("http://").or_else(|| rest.find("https://")) {
        redacted.push_str(&rest[..index]);
        let url_end = rest[index..]
            .find(char::is_whitespace)
            .map_or(rest.len(), |offset| index + offset);
        redacted.push_str("[URL redacted]");
        rest = &rest[url_end..];
    }
    redacted.push_str(rest);
    redacted.chars().take(200).collect()
}

const DOCTOR_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
const DOCTOR_PROBE_OUTPUT_CAP: usize = 4096;

/// Run a short doctor probe with bounded output and process-group supervision.
// off-loop: doctor is a synchronous CLI verb
fn doctor_probe(mut command: std::process::Command) -> thegn_proc::Run {
    let limits = thegn_proc::Limits {
        stdout: thegn_proc::Stream::Head {
            cap: DOCTOR_PROBE_OUTPUT_CAP,
        },
        stderr: thegn_proc::Stream::Head {
            cap: DOCTOR_PROBE_OUTPUT_CAP,
        },
        ..thegn_proc::Limits::silent(DOCTOR_PROBE_TIMEOUT)
    };
    thegn_proc::run(
        &mut command,
        &limits,
        &std::sync::atomic::AtomicBool::new(false),
    )
}

/// The output of `<bin> <args…>` trimmed to one line, or `None` if the binary is
/// absent or the invocation failed — used to fetch `git --version` etc. without
/// panicking when the tool is missing (the whole point of the core-deps section).
fn cmd_first_line(bin: &str, args: &[&str]) -> Option<String> {
    let mut command = std::process::Command::new(bin);
    command.args(args);
    let run = doctor_probe(command);
    (run.success() && run.group == thegn_proc::GroupState::Drained && run.stdout.eof).then(
        || {
            String::from_utf8_lossy(&run.stdout.bytes)
                .lines()
                .next()
                .map(|line| line.trim().to_string())
        },
    )?
}

/// Whether the default forge reports an authenticated account
/// (`Forge::whoami` — the one identity probe). Robust to a missing `gh`
/// (returns `false`) — the section only reports, never fails.
fn gh_authenticated() -> bool {
    // off-loop: doctor is a synchronous CLI verb
    let loc = thegn_core::remote::GitLoc::Local(
        std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir()),
    );
    crate::forge_handle::get()
        .default_forge()
        .whoami(&loc)
        .is_ok()
}

/// The `(config key, value)` rows for the two root-directory settings in the
/// Paths section, labelled with their canonical config keys (`projects_dir`,
/// not its deprecated `workspaces_dir` alias), so a label copied into
/// config.toml is accepted without a deprecation warning.
fn root_path_settings(cfg: &Config) -> [(&'static str, &str); 2] {
    [
        ("worktrees_dir", cfg.worktrees_dir.as_str()),
        ("projects_dir", cfg.workspaces_dir.as_str()),
    ]
}

/// Where thegn resolves its paths, and whether they exist.
///
/// Two different notions of "home" are in play and they normally coincide, so
/// the difference stays invisible until something moves `$HOME` (a sandbox, a CI
/// runner, a tool that reparents it) or sets `XDG_STATE_HOME`: `~` in config
/// values expands via `$HOME`, while the state/DB/gate directories follow
/// `$XDG_STATE_HOME`. A named `--profile` deliberately reroots the latter and
/// not the former. Printing both, plus each `repo_roots` entry with an
/// exists/missing marker, turns "thegn says I have no repos" into one glance.
fn paths_report(cfg: &Config) {
    outln!("Paths");
    let mark = |p: &std::path::Path| if p.exists() { "" } else { "  (MISSING)" };
    let home = thegn_core::util::home();
    outln!(
        "  {:<15} {}{}",
        "$HOME",
        escape_path_display(&home.display().to_string()),
        mark(&home)
    );
    for (label, var) in [
        ("XDG_STATE_HOME", "XDG_STATE_HOME"),
        ("XDG_CONFIG_HOME", "XDG_CONFIG_HOME"),
        ("THEGN_CONFIG_DIR", "THEGN_CONFIG_DIR"),
        ("THEGN_DIR", "THEGN_DIR"),
        ("THEGN_PROFILE", "THEGN_PROFILE"),
    ] {
        if let Ok(v) = std::env::var(var)
            && !v.is_empty()
        {
            outln!("  ${label:<14} {}", escape_path_display(&v));
        }
    }
    for (label, path) in [
        ("state", thegn_core::util::xdg_state_home().join("thegn")),
        ("config", thegn_core::config::Config::path()),
        ("thegn dir", thegn_core::util::thegn_dir()),
        (
            "gate",
            thegn_core::util::xdg_state_home().join("thegn/gate"),
        ),
    ] {
        outln!(
            "  {label:<15} {}{}",
            escape_path_display(&path.display().to_string()),
            mark(&path)
        );
    }
    for (key, value) in root_path_settings(cfg) {
        if thegn_core::config_validate::validate_path_setting(key, value).is_err() {
            outln!("  {key:<15} <invalid: control characters>");
            continue;
        }
        let path = std::path::PathBuf::from(value);
        outln!("  {key:<15} {}{}", path.display(), mark(&path));
    }
    if cfg.repo_roots.is_empty() {
        outln!("  {:<15} (none configured)", "repo_roots");
    }
    for (i, r) in cfg.repo_roots.iter().enumerate() {
        if thegn_core::config_validate::validate_path_setting("repo_roots", r).is_err() {
            outln!("  repo_roots[{i}] <invalid: control characters>");
            continue;
        }
        let p = std::path::PathBuf::from(r);
        let label = if i == 0 { "repo_roots" } else { "" };
        outln!(
            "  {label:<15} {}{}",
            escape_path_display(&p.display().to_string()),
            mark(&p)
        );
    }
}

/// Report the core CLI dependencies every startup git read leans on: `git`
/// (presence + version) and `gh` (presence + auth). These are best-effort at
/// runtime, so a missing binary otherwise produces no message — doctor is where
/// it surfaces. Detection only; never panics if git/gh are absent.
fn core_deps_report() {
    outln!("Core dependencies");
    match thegn_core::util::which_path("git") {
        Some(path) => {
            let ver =
                cmd_first_line("git", &["--version"]).unwrap_or_else(|| "unknown version".into());
            outln!("  git           {ver}");
            outln!("                {path}");
        }
        None => outln!("  git           MISSING — git reads will silently fail; install git"),
    }
    match thegn_core::util::which_path("gh") {
        Some(path) => {
            let auth = if gh_authenticated() {
                "authenticated"
            } else {
                "not authenticated (run: gh auth login)"
            };
            outln!("  gh            present, {auth}");
            outln!("                {path}");
        }
        None => outln!("  gh            absent (optional — GitHub PR/issue features degrade)"),
    }
    for line in local_tool_lines_with(thegn_core::util::which_path) {
        outln!("{line}");
    }
}

/// Presence-only inventory of external tools whose absence can otherwise
/// surface later as a failed sandbox, remote connection, or Nix operation.
fn local_tool_lines_with(mut find: impl FnMut(&str) -> Option<String>) -> Vec<String> {
    [
        "podman",
        "docker",
        "bwrap",
        "systemd-run",
        "ssh",
        "nix",
        "git",
    ]
    .into_iter()
    .map(|name| match find(name) {
        Some(path) => format!("  {name:<13} present — {}", escape_path_display(&path)),
        None => format!("  {name:<13} MISSING — install `{name}` to use this feature"),
    })
    .collect()
}

/// The core-dependency surface for `--json`: Git and gh details plus local
/// sandbox/transport tool presence. Never panics when a binary is absent.
fn core_deps_json() -> serde_json::Value {
    let git_path = thegn_core::util::which_path("git");
    let gh_path = thegn_core::util::which_path("gh");
    // Resolve version/auth up front so the json! move of the paths is unambiguous.
    let git_version = git_path
        .as_ref()
        .and_then(|_| cmd_first_line("git", &["--version"]));
    let gh_auth = gh_path.as_ref().map(|_| gh_authenticated());
    let local_tools = [
        "podman",
        "docker",
        "bwrap",
        "systemd-run",
        "ssh",
        "nix",
        "git",
    ]
    .into_iter()
    .map(|name| {
        let path = thegn_core::util::which_path(name);
        (
            name.to_string(),
            serde_json::json!({
                "present": path.is_some(),
                "path": path,
            }),
        )
    })
    .collect::<serde_json::Map<_, _>>();
    serde_json::json!({
        "git": {
            "present": git_path.is_some(),
            "path": git_path,
            "version": git_version,
        },
        "gh": {
            "present": gh_path.is_some(),
            "path": gh_path,
            "authenticated": gh_auth,
        },
        "local_tools": local_tools,
    })
}

/// "Will my shell work here?" — the personal-shell layer: the resolved strategy,
/// per-env overrides, and a scan of the host dotfiles for transplant pitfalls
/// (absent `/nix/store` paths, undeclared tools). Detection only.
fn home_layer_report(cfg: &Config) {
    use thegn_core::config::ShellStrategy;
    use thegn_core::envplan::{PitfallKind, scan_dotfile};

    let g = &cfg.sandbox.home;
    outln!("Personal shell layer ([sandbox.home])");
    outln!("  strategy      {}", g.strategy);
    outln!("  portable-only {}", yn(g.portable_dotfiles_only));

    let mut envs: Vec<(&String, ShellStrategy)> = cfg
        .env
        .iter()
        .filter_map(|(n, e)| {
            e.sandbox
                .home
                .as_ref()
                .and_then(|h| h.strategy)
                .map(|s| (n, s))
        })
        .collect();
    envs.sort_by(|a, b| a.0.cmp(b.0));
    for (n, s) in envs {
        outln!("  env override  [{n}] strategy = {s}");
    }

    let candidates: Vec<String> = if !g.dotfiles.is_empty() {
        g.dotfiles.clone()
    } else {
        [
            ".gitconfig",
            ".zshrc",
            ".bashrc",
            ".profile",
            ".tmux.conf",
            ".vimrc",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()
    };
    let Ok(home_dir) = std::env::var("HOME") else {
        outln!("  dotfiles      (HOME unset — cannot scan)");
        return;
    };
    let skips = matches!(
        g.strategy,
        ShellStrategy::Portable | ShellStrategy::ToolParity
    ) && g.portable_dotfiles_only;
    outln!("  dotfiles (scanned in $HOME):");
    let mut scanned_any = false;
    for name in candidates {
        let Ok(contents) = std::fs::read_to_string(std::path::Path::new(&home_dir).join(&name))
        else {
            continue; // missing or a directory — nothing to scan
        };
        scanned_any = true;
        let pitfalls = scan_dotfile(&name, &contents, &g.tools);
        let absent = pitfalls
            .iter()
            .filter(|p| p.kind == PitfallKind::AbsentStorePath)
            .count();
        let missing: Vec<&str> = pitfalls
            .iter()
            .filter(|p| p.kind == PitfallKind::MissingTool)
            .map(|p| p.detail.as_str())
            .collect();
        if absent == 0 && missing.is_empty() {
            outln!("    {name:<14} portable");
        } else {
            let mut notes = Vec::new();
            if absent > 0 {
                notes.push(format!(
                    "{absent} absent /nix/store path(s){}",
                    if skips {
                        " → SKIPPED (clean shell)"
                    } else {
                        ""
                    }
                ));
            }
            if !missing.is_empty() {
                notes.push(format!("undeclared tools: {}", missing.join(", ")));
            }
            outln!("    {name:<14} {}", notes.join("; "));
        }
    }
    if !scanned_any {
        outln!("    (none present on host)");
    }
}

/// Print the pane-daemon route and the control-socket path it resolves to.
///
/// The socket length is here because it is otherwise undiagnosable: an
/// over-long path silently drops panes to in-process (see
/// `handlers::startup::daemon_active`), and nothing else in the UI says so.
/// Same contract as the CPU cap — degrade quietly, surface it in `doctor`.
/// The Option-as-Meta setting for `term_program`, or `None` when we don't know
/// the terminal well enough to name one.
///
/// Not detectable at runtime — the terminal never tells us — but it is the
/// single most common way a macOS install looks broken rather than unconfigured:
/// thegn's whole primary layer is Alt-based, macOS composes characters with
/// Option by default, so `Alt-w` types `∑` and every chord reads as a dead key.
/// Naming the setting for the terminal the user is *actually in* turns a
/// mystery into one line of config. The table mirrors
/// `docs/help/terminal-compatibility.md`.
pub(crate) fn option_as_alt_hint(term_program: Option<&str>) -> Option<&'static str> {
    let p = term_program?.to_ascii_lowercase();
    Some(match () {
        _ if p.contains("ghostty") => "macos-option-as-alt = true",
        _ if p.contains("wezterm") => "send_composed_key_when_left_alt_is_pressed = false",
        _ if p.contains("kitty") => "macos_option_as_alt yes",
        _ if p.contains("alacritty") => "[window] option_as_alt = \"Both\"",
        _ if p.contains("iterm") => "Profiles → Keys → Left/Right Option: Esc+",
        // The default terminal on every Mac, the `.app` bundle's guaranteed
        // fallback, and the one the help table used to omit entirely.
        _ if p.contains("apple_terminal") => {
            "Settings → Profiles → Keyboard → Use Option as Meta key"
        }
        _ => return None,
    })
}

/// macOS-only checks. Everything here is either un-detectable (Option-as-Meta),
/// or a silent `have()`-gated degradation — which is exactly what `doctor`
/// exists to make visible. A no-op on every other platform.
fn macos_report(env: &thegn_core::termcaps::TermEnv) {
    if !cfg!(target_os = "macos") {
        return;
    }
    outln!("macOS");

    match option_as_alt_hint(env.program_name()) {
        Some(fix) => outln!("  Option as Alt {fix}"),
        None => outln!(
            "  Option as Alt set your terminal to send Alt for Option \
             (see `thegn help terminal-compatibility`)"
        ),
    }
    outln!(
        "                thegn's chords are Alt-based; macOS composes \
         characters with Option by default"
    );

    // A GUI/`.app` launch inherits launchd's environment, not a shell's, so the
    // fd ceiling there is not the one an interactive `ulimit -n` shows — and a
    // multiplexer holding a pty per pane plus git/sqlite/socket fds is exactly
    // the workload that notices. `run.rs` already raises it; report the result.
    let (soft, hard) = crate::fd_limit::current();
    // `RLIM_INFINITY` is `i64::MAX` on darwin, not `u64::MAX` — compare against
    // the platform constant or an "unlimited" hard limit prints as a 19-digit
    // number that reads like a bug.
    let show_lim = |v: u64| {
        if v >= crate::platform::rlim_infinity() {
            "unlimited".to_string()
        } else {
            v.to_string()
        }
    };
    outln!(
        "  open files    soft {} / hard {}",
        show_lim(soft),
        show_lim(hard)
    );
    // …and "unlimited" is nominal: the kernel still caps a single process at
    // `kern.maxfilesperproc`, which is the number that actually bounds how many
    // panes can be live at once.
    if let Some(n) = crate::platform::max_files_per_proc() {
        outln!("                kernel ceiling {n} (kern.maxfilesperproc)");
    }

    // `$TMPDIR` is what `daemon::short_runtime_dir` relocates the pane-daemon
    // socket into: macOS has no `$XDG_RUNTIME_DIR`, so without a usable TMPDIR
    // the socket stays in the deep state dir and can exceed `sun_path` (104 on
    // darwin vs Linux's 108) — which silently drops the session to in-process
    // panes. Unset TMPDIR happens for real under launchd and scrubbed ssh envs.
    match std::env::var_os("TMPDIR").filter(|v| !v.is_empty()) {
        Some(t) => outln!("  TMPDIR        {}", std::path::Path::new(&t).display()),
        None => outln!(
            "  TMPDIR        (unset) — the pane-daemon socket cannot be \
             shortened; keep XDG_STATE_HOME short"
        ),
    }

    // The macOS integrations, each of which degrades silently to nothing.
    outln!("  integrations");
    for (bin, what) in [
        ("osascript", "desktop notifications"),
        ("pbcopy", "clipboard copy"),
        ("pbpaste", "clipboard paste"),
        (
            "fc-list",
            "font picker (optional; falls back to font directories)",
        ),
        ("mediaremote-adapter", "media badge beyond Spotify/Music"),
    ] {
        let present = thegn_core::util::have(bin);
        outln!(
            "    {:<20} {:<9} {what}",
            bin,
            if present { "present" } else { "MISSING" }
        );
    }
}

/// Mobile access: the push-to-phone channel, the guarded command inbox, and
/// whether `mosh-server` is present for the phone-terminal path (mosh app →
/// this host → `thegn` attach, sessions kept warm by the daemon). Detection
/// only; the push provider itself is also in the Providers section above.
fn mobile_access_report(cfg: &Config) {
    let push = &cfg.notifications.push;
    let inbox = &push.inbox;
    outln!("Mobile access ([notifications.push])");
    // Outbound push channel.
    if push.is_configured() {
        outln!(
            "  push out      {} → {}/{}  (floor: {})",
            push.kind.as_str(),
            push.server.trim_end_matches('/'),
            push.topic,
            push.min_priority().as_str(),
        );
    } else if push.kind.is_reserved() {
        outln!(
            "  push out      {} (reserved — not implemented in this build)",
            push.kind.as_str()
        );
    } else {
        outln!("  push out      off (set [notifications.push] topic to enable)");
    }
    // Inbound command inbox.
    if !inbox.enabled {
        outln!("  command inbox off ([notifications.push.inbox] enabled = false)");
    } else if let Some(reason) = inbox.startup_block_reason() {
        outln!("  command inbox CONFIG ERROR — will not start: {reason}");
    } else if !cfg.daemon.enabled {
        outln!("  command inbox enabled but [daemon] enabled = false — the inbox needs a daemon");
    } else {
        outln!(
            "  command inbox on: topic {:?}, {} allowed cap(s), ceiling {}{}",
            inbox.topic,
            inbox.allow_set().len(),
            inbox.scopes.join(","),
            if inbox.reply_topic.is_empty() {
                String::new()
            } else {
                format!(", replies → {:?}", inbox.reply_topic)
            },
        );
    }
    // Phone-terminal path: mosh app → host → `thegn` attach.
    let mosh = thegn_core::util::which_path("mosh-server").is_some();
    outln!(
        "  mosh-server   {} — phone terminal (Blink/Termius → mosh → `thegn`) {}",
        if mosh { "present" } else { "absent" },
        if mosh {
            "works; the daemon keeps sessions warm across drops"
        } else {
            "needs mosh-server on this host"
        }
    );
    outln!("                see `thegn help mobile-access`");
}

fn mobile_access_json(cfg: &Config) -> serde_json::Value {
    let push = &cfg.notifications.push;
    let inbox = &push.inbox;
    serde_json::json!({
        "push": {
            "configured": push.is_configured(),
            "kind": push.kind.as_str(),
            "reserved": push.kind.is_reserved(),
            "server": push.server,
            "topic": push.topic,
            "min_priority": push.min_priority().as_str(),
        },
        "inbox": {
            "enabled": inbox.enabled,
            "config_error": inbox.startup_block_reason(),
            "needs_daemon": inbox.enabled && !cfg.daemon.enabled,
            "allowed": inbox.allow_set().len(),
            "scopes": inbox.scopes,
            "reply_topic": inbox.reply_topic,
        },
        "mosh_server": thegn_core::util::which_path("mosh-server").is_some(),
    })
}

fn pane_daemon_report(cfg: &Config) {
    use thegn_core::config_daemon::{check_socket_path_len, max_socket_path_len};

    outln!("Pane daemon ([daemon])");
    let sock = crate::daemon::socket_path(&cfg.daemon);
    let max = max_socket_path_len(cfg!(target_os = "linux"));
    let fit = check_socket_path_len(&sock, max, cfg!(windows));
    let len = sock.as_os_str().as_encoded_bytes().len();

    outln!("  enabled       {}", yn(cfg.daemon.enabled));
    outln!("  socket        {}", sock.display());
    let legacy = thegn_core::config_daemon::legacy_socket_path(
        &thegn_core::util::xdg_state_home().join("thegn"),
    );
    let legacy_state = crate::daemon::legacy_socket_state();
    let legacy_label = match legacy_state {
        crate::daemon::LegacySocketState::Live => "live",
        crate::daemon::LegacySocketState::Stale => "stale",
        crate::daemon::LegacySocketState::Absent => "absent",
    };
    outln!("  legacy socket {} {legacy_label}", legacy.display());
    if cfg!(windows) {
        // The endpoint is a fixed-length hash of the path, so length is moot.
        outln!("  endpoint      named pipe (path length not a constraint)");
    } else {
        outln!("  path length   {len} bytes (limit {max})");
    }
    let route = match (&fit, cfg.daemon.enabled) {
        (Err(t), _) => format!(
            "DEGRADED — in-process panes; socket is {} bytes over the limit. \
             Fix: set [daemon] socket to a shorter path",
            t.len - t.max
        ),
        (Ok(()), false) => "in-process panes ([daemon] enabled = false)".to_string(),
        (Ok(()), true) => "daemon-backed panes (survive UI detach)".to_string(),
    };
    outln!("  route         {route}");
    // The env kill-switches are the other reason panes go in-process; naming
    // them here stops a stray export looking like a daemon bug.
    for var in ["THEGN_NO_DAEMON", "THEGN_BENCH_FIRST_FRAME_EXIT"] {
        if std::env::var_os(var).is_some() {
            outln!("  override      {var} set — forcing in-process panes");
        }
    }
}

fn hook_kind_str(k: Option<thegn_core::merge_guard::HookKind>) -> &'static str {
    use thegn_core::merge_guard::HookKind as K;
    match k {
        None => "(absent)",
        Some(K::Current) => "thegn guard",
        Some(K::StaleOurs) => "thegn guard (older revision)",
        Some(K::Shim) => "pre-commit framework shim",
        Some(K::Foreign) => "another hook (preserved)",
    }
}

/// The `pre-merge-commit` arrangement. Reported because it is otherwise
/// invisible — the installer logs its plan at `debug` only — and one bad shape
/// fails *every* `git merge` in the checkout with a message about hook plumbing
/// that names neither thegn nor the real cause.
fn merge_guard_report(cfg: &Config) {
    use thegn_core::merge_guard;

    outln!("Merge guard ([git] merge_guard)");
    outln!("  enabled       {}", yn(cfg.git.merge_guard));
    let hooks = thegn_core::util::git_common_dir(&std::env::current_dir().unwrap_or_default())
        .join("hooks");
    outln!("  hooks dir     {}", hooks.display());
    match merge_guard::audit(&hooks) {
        Err(e) => outln!("  status        unreadable ({e})"),
        Ok(a) => {
            outln!("  slot          {}", hook_kind_str(a.slot));
            outln!("  .legacy       {}", hook_kind_str(a.legacy));
            outln!("  .thegn-orig   {}", hook_kind_str(a.chained));
            outln!("  guard runs    {}", yn(a.guard_runs()));
            match a.fault() {
                None => outln!("  status        OK"),
                Some(f) => {
                    let what = match f {
                        merge_guard::Fault::ShimChained => {
                            "BROKEN — a framework shim is parked at .thegn-orig; \
                             invoked from there it fails migration mode"
                        }
                        merge_guard::Fault::ChainedConflict => {
                            "not installed — different foreign hooks are present at the install path \
                             (the slot, or .legacy under a framework shim) and .thegn-orig; \
                             neither was overwritten"
                        }
                        merge_guard::Fault::NotInstalled => {
                            "not installed — a sandboxed merge here is unguarded"
                        }
                    };
                    outln!("  status        {what}");
                    outln!("  fix           {}", f.remedy());
                }
            }
        }
    }
}

fn merge_guard_json(cfg: &Config) -> serde_json::Value {
    let hooks = thegn_core::util::git_common_dir(&std::env::current_dir().unwrap_or_default())
        .join("hooks");
    let audit = thegn_core::merge_guard::audit(&hooks).ok();
    serde_json::json!({
        "enabled": cfg.git.merge_guard,
        "hooks_dir": hooks.display().to_string(),
        "slot": audit.map(|a| hook_kind_str(a.slot)),
        "legacy": audit.map(|a| hook_kind_str(a.legacy)),
        "chained": audit.map(|a| hook_kind_str(a.chained)),
        "guard_runs": audit.map(|a| a.guard_runs()),
        "fault": audit.and_then(|a| a.fault()).map(|f| match f {
            thegn_core::merge_guard::Fault::ShimChained => "shim_chained",
            thegn_core::merge_guard::Fault::ChainedConflict => "chained_conflict",
            thegn_core::merge_guard::Fault::NotInstalled => "not_installed",
        }),
    })
}

/// The `merge-tree --write-tree` floor the object-DB fold needs (git ≥ 2.38).
const MERGE_TREE_FLOOR: (u32, u32) = (2, 38);

/// Installed git version, if parseable (`git --version` → `(maj, min, patch)`).
fn git_version() -> Option<(u32, u32, u32)> {
    thegn_core::gitrefs::parse_git_version(&cmd_first_line("git", &["--version"])?)
}

/// The current repo root (the `.git` common dir's parent), for colocation and
/// merge-driver probes. `None` when `doctor` isn't run inside a repo.
fn current_repo_root() -> Option<std::path::PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    thegn_core::util::git_common_dir(&cwd)
        .parent()
        .map(|p| p.to_path_buf())
}

/// The top level of the linked worktree containing the current directory.
/// Distinct from `current_repo_root`, which deliberately follows the common
/// git directory back to the main checkout.
fn current_worktree_root() -> Option<std::path::PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    thegn_core::util::git_out_path(&cwd, &["rev-parse", "--show-toplevel"]).ok()
}

/// Names of custom `merge.<name>.driver` definitions in the repo's git config
/// (the drivers a `.gitattributes merge=<name>` can route a fold into).
/// Runs under the doctor probe bound, so a git config `include.path` on a hung
/// filesystem cannot block doctor.
// off-loop: doctor is a synchronous CLI verb.
fn custom_merge_drivers() -> MergeDriverProbe {
    let mut command = thegn_core::util::git_cmd(std::path::Path::new("."));
    command.args([
        "config",
        "--name-only",
        "--get-regexp",
        r"^merge\..*\.driver$",
    ]);
    merge_drivers_from(command)
}

#[derive(Debug, Default, PartialEq, Eq)]
struct MergeDriverProbe {
    drivers: Vec<String>,
    incomplete: bool,
}

/// Parse `merge.<name>.driver` names from a bounded run of `command`.
/// Timeout and failures keep the historical empty result; capped output is
/// marked incomplete so its retained prefix is never presented as the list.
fn merge_drivers_from(command: std::process::Command) -> MergeDriverProbe {
    let run = doctor_probe(command);
    if run.stdout.truncated {
        return MergeDriverProbe {
            drivers: Vec::new(),
            incomplete: true,
        };
    }
    if !(run.success() && run.group == thegn_proc::GroupState::Drained && run.stdout.eof) {
        return MergeDriverProbe::default();
    }
    let drivers = String::from_utf8_lossy(&run.stdout.bytes)
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        // `merge.<name>.driver` → `<name>`.
        .filter_map(|k| {
            k.strip_prefix("merge.")
                .and_then(|r| r.strip_suffix(".driver"))
        })
        .map(|s| s.to_string())
        .collect();
    MergeDriverProbe {
        drivers,
        incomplete: false,
    }
}

/// Cheap, non-interactive signing probe: sign a throwaway commit object over the
/// empty tree with `-S` and `GIT_TERMINAL_PROMPT=0`. Success ⇒ a fold can sign
/// headlessly; the created object is dangling (unreferenced) and GC-collected.
/// Only called when `sign_commits` is on (opt-in posture, not a seam probe).
fn signing_ready() -> std::result::Result<(), String> {
    use std::path::Path;
    use thegn_core::util::git_cmd;
    // Empty tree oid via `mktree` (sha1 or sha256, no hardcoded oid).
    let mut tree_command = git_cmd(Path::new("."));
    tree_command.arg("mktree");
    let tree_run = doctor_probe(tree_command);
    if !(tree_run.success()
        && tree_run.group == thegn_proc::GroupState::Drained
        && tree_run.stdout.eof)
    {
        return Err(tree_run.error().map_or_else(
            || "git mktree probe failed".into(),
            |error| error.to_string(),
        ));
    }
    let tree = String::from_utf8_lossy(&tree_run.stdout.bytes)
        .trim()
        .to_string();
    let mut command = git_cmd(Path::new("."));
    command
        .args(["commit-tree", &tree, "-S", "-m", "thegn signing probe"])
        .env("GIT_TERMINAL_PROMPT", "0");
    let run = doctor_probe(command);
    if run.success() && run.group == thegn_proc::GroupState::Drained && run.stdout.eof {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&run.stderr.bytes)
            .trim()
            .to_string();
        Err(if stderr.is_empty() {
            run.error().map_or_else(
                || "git signing probe failed".into(),
                |error| error.to_string(),
            )
        } else {
            stderr
        })
    }
}

/// One place reporting the repo's source-control workflow posture: git version
/// against the fold's `merge-tree --write-tree` floor, jj colocation, declared
/// custom merge drivers, and (only when `sign_commits` is on) non-interactive
/// signing readiness. Cheap and local — no network.
fn source_control_report(cfg: &Config) {
    let mq = current_repo_root()
        .map(|r| cfg.repo_merge_queue(&r))
        .unwrap_or_else(|| cfg.merge_queue.clone());
    outln!("Source-control workflow posture");
    match git_version() {
        Some((maj, min, patch)) => {
            let ok = (maj, min) >= MERGE_TREE_FLOOR;
            outln!(
                "  git version   {maj}.{min}.{patch}{}",
                if ok {
                    String::new()
                } else {
                    format!(
                        "  — below {}.{}; the merge queue's object-DB fold cannot run",
                        MERGE_TREE_FLOOR.0, MERGE_TREE_FLOOR.1
                    )
                }
            );
        }
        None => outln!("  git version   unknown (git not found or unparseable)"),
    }
    outln!("  land strategy {}", mq.land_strategy.as_str());
    match current_repo_root() {
        Some(root) => {
            outln!(
                "  jj colocated  {}",
                yn(thegn_core::jj::is_colocated(&root))
            );
        }
        None => outln!("  jj colocated  (not inside a repo)"),
    }
    let drivers = custom_merge_drivers();
    if drivers.incomplete {
        outln!("  merge drivers probe incomplete (output exceeded the doctor cap)");
    } else if drivers.drivers.is_empty() {
        outln!("  merge drivers none declared");
    } else {
        outln!(
            "  merge drivers {} (refused by merge-queue folds; conflicts defer to a human)",
            drivers.drivers.join(", ")
        );
    }
    outln!("  sign commits  {}", yn(mq.sign_commits));
    if mq.sign_commits {
        match signing_ready() {
            Ok(()) => outln!("  signing       ready (a fold can sign non-interactively)"),
            Err(e) => outln!("  signing       NOT ready — {e}"),
        }
    }
    if mq.rerere
        && let Some(root) = current_repo_root()
        && let Some(status) = crate::integrate::rerere_cache_status(&root)
        && status.present
    {
        outln!(
            "  rerere        {} (queue-private cache, {} entries, {} resolved)",
            yn(mq.rerere),
            status.entries,
            status.resolved
        );
    } else {
        outln!("  rerere        {} (queue-private cache)", yn(mq.rerere));
    }
    for hazard in crate::build_cache::shared_target_hazards(cfg, &mq.gate_target_dir) {
        outln!("  shared target {hazard}");
    }
}

fn source_control_json(cfg: &Config) -> serde_json::Value {
    let root = current_repo_root();
    let mq = root
        .as_ref()
        .map(|r| cfg.repo_merge_queue(r))
        .unwrap_or_else(|| cfg.merge_queue.clone());
    let ver = git_version();
    let signing = if mq.sign_commits {
        Some(match signing_ready() {
            Ok(()) => serde_json::json!({ "ready": true }),
            Err(e) => serde_json::json!({ "ready": false, "reason": e }),
        })
    } else {
        None
    };
    let rerere_cache = if mq.rerere {
        root.as_deref()
            .and_then(crate::integrate::rerere_cache_status)
            .map(|status| {
                serde_json::json!({
                    "path": status.path.display().to_string(),
                    "present": status.present,
                    "entries": status.entries,
                    "resolved": status.resolved,
                })
            })
    } else {
        None
    };
    let merge_drivers = custom_merge_drivers();
    let merge_drivers_complete = !merge_drivers.incomplete;
    serde_json::json!({
        "git_version": ver.map(|(a, b, c)| format!("{a}.{b}.{c}")),
        "merge_tree_floor": format!("{}.{}", MERGE_TREE_FLOOR.0, MERGE_TREE_FLOOR.1),
        "merge_tree_ok": ver.map(|(a, b, _)| (a, b) >= MERGE_TREE_FLOOR),
        "land_strategy": mq.land_strategy.as_str(),
        "jj_colocated": root.as_ref().map(|r| thegn_core::jj::is_colocated(r)),
        "custom_merge_drivers": merge_drivers.drivers,
        "custom_merge_drivers_complete": merge_drivers_complete,
        "sign_commits": mq.sign_commits,
        "signing": signing,
        "rerere": mq.rerere,
        "rerere_cache": rerere_cache,
        "shared_target_hazards": crate::build_cache::shared_target_hazards(
            cfg,
            &mq.gate_target_dir
        ),
    })
}

/// One-word status for a backend row. The three unusable states are kept
/// distinct because their remedies are: install something / start something you
/// already have / stop expecting it on this OS.
fn state_label(s: thegn_core::sandbox_support::BackendState) -> &'static str {
    use thegn_core::sandbox_support::BackendState as S;
    match s {
        S::Ready => "ready",
        S::NotRunning => "not running",
        S::NotInstalled => "not installed",
        S::Unsupported => "unsupported",
        S::Unreachable => "unreachable",
    }
}

/// Doctor lines for a reserved `backend` / `default_backend` value found by the
/// raw config validator (the lenient load already turned it into `auto`):
/// `sandbox backend "smol" is reserved: resolving via backend_chain`.
fn reserved_backend_lines<'a>(messages: impl Iterator<Item = &'a str>) -> Vec<String> {
    const MARKER: &str = "sandbox backend \"";
    let mut lines: Vec<String> = Vec::new();
    for message in messages {
        let Some(index) = message.find(MARKER) else {
            continue;
        };
        // The key path precedes the message (`sandbox.backend: …`,
        // `env.<n>.sandbox.default_backend: …`).
        let path = &message[..index];
        if !(path.contains("sandbox.backend") || path.contains("sandbox.default_backend")) {
            continue;
        }
        let Some((value, _)) = message[index + MARKER.len()..].split_once("\" is reserved") else {
            continue;
        };
        let line = format!("sandbox backend \"{value}\" is reserved: resolving via backend_chain");
        if !lines.contains(&line) {
            lines.push(line);
        }
    }
    lines
}

/// The chain's first usable backend, before the isolation floor is applied.
/// Labelled `first usable` (not `selected`) so it cannot read as a second,
/// disagreeing selection next to the floor-aware `selected` row.
fn first_usable_line(first: Option<&str>) -> String {
    match first {
        Some(name) => format!("  first usable  {name} (before the isolation floor)"),
        None => "  first usable  (none usable)".to_owned(),
    }
}

/// Print the resolved sandbox boundary honestly: which backend(s) would run, the
/// isolation class each one actually provides ("what would have to fail for an
/// escape"), and the policy each hardening preset imposes.
fn sandbox_report(cfg: &Config) {
    outln!("Sandbox boundary");
    active_escape_hatches_report(cfg);
    if !cfg.sandbox.enabled {
        outln!("  enabled       no  (panes run as plain host processes \u{2014} no containment)");
        outln!(
            "{}",
            super::doctor_local_agents::inspect(cfg, Backend::None).line()
        );
        stage_worker_access_report(cfg);
        return;
    }
    outln!("  enabled       yes");
    let resolved = Backend::from_config(cfg.sandbox.backend).is_some();
    if resolved {
        outln!("  backend       {}", cfg.sandbox.backend.as_str());
    } else {
        outln!(
            "  backend       {} (first usable entry below wins)",
            cfg.sandbox.backend.as_str()
        );
    }
    if let Some(rt) = cfg_oci_runtime(cfg) {
        let status = oci_runtime_status(Backend::from_config(cfg.sandbox.backend), rt);
        outln!("  oci_runtime   {rt}{status}");
    }
    let chain = shell_chain(cfg);
    // Actually PROBE, rather than listing the chain and calling it unknown. A
    // backend that is installed but whose service is down used to look exactly
    // like a working one here, which is how a first run could fail every pane
    // with nothing in `doctor` to explain it.
    let report = thegn_core::sandbox_support::support_report(
        &chain,
        &thegn_core::placement::Placement::Local,
        cfg_oci_runtime(cfg),
    );
    let mut all_weak = true;
    for row in &report {
        let Some(class) = isolation_of(&row.name, cfg_oci_runtime(cfg)) else {
            outln!("    {:<16} (unknown backend)", row.name);
            continue;
        };
        // Only a backend that could actually be selected counts toward "is any
        // real boundary available?" — a strong-but-unusable one is not a boundary.
        if row.state.usable()
            && !matches!(
                class,
                IsolationClass::SharedKernel | IsolationClass::HostProcess
            )
        {
            all_weak = false;
        }
        outln!(
            "    {:<16} {:<11} {} \u{2014} {}",
            row.name,
            state_label(row.state),
            class,
            class.escape_note()
        );
        // A configured runtime this engine cannot honor is stated in the
        // engine's own row, not just the header line above (which only knows
        // the concrete `backend` setting, not an `auto` chain).
        if cfg_oci_runtime(cfg).is_some()
            && let Some(backend) = Backend::parse(&row.name)
            && backend.is_oci()
            && !backend.accepts_runtime_flag()
        {
            outln!(
                "    {:<16} {:<11} oci_runtime ignored: {} has no --runtime",
                "",
                "",
                backend.label()
            );
        }
        let specific_remedy = if row.backend == Backend::Bwrap
            && row.state == thegn_core::sandbox_support::BackendState::NotRunning
        {
            bwrap_probe_remedy(&thegn_core::sandbox_userns::status())
        } else if row.backend == Backend::Systemd
            && row.state == thegn_core::sandbox_support::BackendState::NotRunning
        {
            let evidence = thegn_core::sandbox_backend::systemd_probe_failure_evidence();
            systemd_probe_remedy(evidence.as_deref())
        } else {
            None
        };
        if let Some(remedy) = specific_remedy.as_ref().or(row.remedy.as_ref()) {
            outln!("    {:<16} {:<11} \u{21b3} {remedy}", "", "");
        }
        // After the remedy: an unverified backend can also be stopped, and the
        // "start it" line is the more immediately actionable of the two.
        if let Some(caveat) = &row.caveat {
            outln!("    {:<16} {:<11} \u{21b3} {caveat}", "", "");
        }
    }
    let (selected, selected_class) = effective_first_ready(cfg, &report);
    outln!(
        "  selected      {} ({})",
        selected.label(),
        selected_class.as_str()
    );
    outln!(
        "{}",
        super::doctor_local_agents::inspect(cfg, selected).line()
    );
    outln!(
        "{}",
        first_usable_line(
            thegn_core::sandbox_support::first_ready(&report).map(|r| r.name.as_str())
        )
    );
    // Per-backend container-management ops (the Containers tab + `sandbox
    // gc/prune` surface). Reported for every usable OCI backend in the chain so
    // it's clear which ops each engine advertises (apple is list-only; podman/
    // docker carry the full set).
    let mut mgmt_lines: Vec<(String, String)> = Vec::new();
    for row in &report {
        if !row.state.usable() {
            continue;
        }
        let Some(backend) = Backend::parse(&row.name) else {
            continue;
        };
        let ops = thegn_core::sandbox_manage::manage_ops(backend);
        let names = ops.names();
        if !names.is_empty() {
            mgmt_lines.push((row.name.clone(), names.join(", ")));
        }
    }
    if !mgmt_lines.is_empty() {
        outln!("  management    (ops thegn manages its own containers with)");
        for (name, ops) in mgmt_lines {
            outln!("    {name:<16} {ops}");
        }
    }
    outln!("  network       {}", cfg.sandbox.network.as_str());
    outln!(
        "  shell profile {} ({})",
        cfg.sandbox.profile.as_str(),
        profile_policy(cfg.sandbox.profile)
    );
    let (backend, _) = effective_first_ready(cfg, &report);
    let exposure = git_metadata_for_config(cfg, backend);
    outln!(
        "  git metadata  {}",
        git_metadata_line(&exposure, cfg.sandbox.git.mode)
    );
    agent_exec_config_report();
    cpu_cap_report(cfg);
    super::doctor_placement::report();
    if all_weak {
        outln!("  note          even the strongest preset here shares the host kernel; for a");
        outln!("                stronger boundary on agent code set [sandbox] oci_runtime to");
        outln!(
            "                \"runsc\" (gVisor userspace kernel) or \"krun\" (libkrun microVM)."
        );
    }
    outln!("");
    enforcement_matrix_report(cfg);
    stage_worker_access_report(cfg);
}

/// Enumerate owner-controlled sandbox settings that reduce or bypass
/// containment. Repo overlays cannot grant these settings; listing them here
/// makes the effective owner choices visible during doctor review.
fn active_escape_hatches(cfg: &Config) -> Vec<String> {
    let sandbox = &cfg.sandbox;
    let mut active = Vec::new();
    if !sandbox.enabled {
        active.push("sandbox disabled ([sandbox] enabled = false)".to_string());
    }
    if sandbox.backend == SandboxBackend::None
        || sandbox
            .backend_chain
            .iter()
            .any(|backend| backend == "none" || backend == "host")
    {
        active.push("host backend selected (backend/backend_chain)".to_string());
    }
    if sandbox.isolation_floor == Some(IsolationFloor::Off) {
        active.push("isolation floor disabled (isolation_floor = off)".to_string());
    }
    if sandbox.profile == SandboxProfile::Open {
        active.push("open sandbox profile".to_string());
    }
    if !sandbox.mounts.is_empty() {
        active.push(format!(
            "additional sandbox mounts ({})",
            sandbox.mounts.len()
        ));
    }
    if !sandbox.env_passthrough.is_empty() {
        active.push(format!(
            "sandbox environment passthrough ({})",
            sandbox.env_passthrough.len()
        ));
    }
    let mut envs: Vec<_> = cfg.env.iter().collect();
    envs.sort_by(|a, b| a.0.cmp(b.0));
    for (name, env) in envs {
        let overlay = &env.sandbox;
        let prefix = format!("[env.{name}.sandbox]");
        if overlay.enabled == Some(false) {
            active.push(format!("{prefix} disables the sandbox"));
        }
        if overlay.backend == Some(SandboxBackend::None)
            || overlay.backend_chain.as_ref().is_some_and(|chain| {
                chain
                    .iter()
                    .any(|backend| backend == "none" || backend == "host")
            })
        {
            active.push(format!("{prefix} selects host execution"));
        }
        if overlay.isolation_floor == Some(IsolationFloor::Off) {
            active.push(format!("{prefix} disables the isolation floor"));
        }
        if overlay.profile == Some(SandboxProfile::Open) {
            active.push(format!("{prefix} selects the open profile"));
        }
        if overlay
            .mounts
            .as_ref()
            .is_some_and(|mounts| !mounts.is_empty())
        {
            active.push(format!("{prefix} adds sandbox mounts"));
        }
        if overlay
            .env_passthrough
            .as_ref()
            .is_some_and(|vars| !vars.is_empty())
        {
            active.push(format!("{prefix} adds environment passthrough"));
        }
    }
    if let Some(worktree) = current_worktree_root()
        && crate::agent::force_host_requested(&worktree.to_string_lossy())
    {
        active.push(format!("run-on-host session pin ({})", worktree.display()));
    }
    active
}

fn active_escape_hatches_report(cfg: &Config) {
    outln!("Active sandbox escape hatches");
    let active = active_escape_hatches(cfg);
    if active.is_empty() {
        outln!("  none in the owner configuration");
    } else {
        for hatch in active {
            outln!("  WARNING: {hatch}");
        }
    }
}

/// Report the empty executable-config placeholders currently present under
/// provider homes, along with symlinks that cannot be safely pinned.
fn agent_exec_config_report() {
    let Ok(home) = std::env::var("HOME") else {
        return;
    };
    let mut placeholders = Vec::new();
    let mut unpinnable = Vec::new();
    for provider in thegn_core::account::providers() {
        let mut dirs = Vec::new();
        if let Ok(value) = std::env::var(provider.home_env)
            && !value.is_empty()
        {
            dirs.push(std::path::PathBuf::from(thegn_core::util::expand_tilde(
                &value,
            )));
        } else {
            dirs.push(std::path::PathBuf::from(&home).join(provider.default_dir));
        }
        for dir in dirs {
            for entry in thegn_core::sandbox_mounts::agent_exec_config_entries(provider.id) {
                let path = dir.join(entry.path);
                match std::fs::symlink_metadata(&path) {
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        unpinnable.push(path.display().to_string());
                    }
                    Ok(metadata) => match entry.kind {
                        thegn_core::sandbox_mounts::AgentExecConfigKind::File
                            if metadata.is_file()
                                && entry.placeholder.is_some_and(|expected| {
                                    std::fs::read(&path)
                                        .is_ok_and(|bytes| bytes == expected.as_bytes())
                                }) =>
                        {
                            placeholders.push(path.display().to_string());
                        }
                        thegn_core::sandbox_mounts::AgentExecConfigKind::Directory
                            if metadata.is_dir()
                                && std::fs::read_dir(&path)
                                    .is_ok_and(|mut entries| entries.next().is_none()) =>
                        {
                            placeholders.push(path.display().to_string());
                        }
                        _ => {}
                    },
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => tracing::warn!(
                        target: "thegn::sandbox",
                        path = %path.display(),
                        %error,
                        "could not inspect agent executable config for doctor"
                    ),
                }
            }
        }
    }
    if !placeholders.is_empty() || !unpinnable.is_empty() {
        outln!("  agent config  executable-config placeholders and unpinnable entries");
        for path in placeholders {
            outln!("    placeholder  {path}");
        }
        for path in unpinnable {
            outln!("    symlink      {path} (cannot be pinned)");
        }
    }
}

fn compiler_cache_report(cfg: &Config, config_path: &std::path::Path, cli_overrides: &[String]) {
    let report = crate::build_cache::sandbox_cache_doctor_json(
        cfg,
        Some(config_path.to_path_buf()),
        cli_overrides,
    );
    let wrapper = &report["wrapper"];
    let candidates = &report["candidate_inputs"];
    let data = &report["data"];
    let transport = &report["transport"];
    let contained = &report["contained"];
    outln!("Sandbox compiler cache");
    outln!(
        "  authority     [sandbox].compiler_cache ({})",
        report["origin"].as_str().unwrap_or("unknown origin")
    );
    outln!(
        "  mode          {}",
        report["mode"].as_str().unwrap_or("off")
    );
    outln!(
        "  host wrapper  {}{}",
        if wrapper["host_available"].as_bool() == Some(true) {
            "available"
        } else {
            "missing"
        },
        wrapper["host_path"]
            .as_str()
            .map(|p| format!(" ({p})"))
            .unwrap_or_default()
    );
    outln!(
        "  inputs        disk={} · devshell={} · process={} (inputs are not authority)",
        yn(candidates["disk_sccache"].as_bool() == Some(true)),
        candidates["devshell_wrapper"].as_str().unwrap_or("(none)"),
        candidates["process_wrapper"].as_str().unwrap_or("(none)"),
    );
    outln!(
        "  host data     {} ({})",
        data["host_path"].as_str().unwrap_or("unresolved"),
        if data["host_exists"].as_bool() == Some(true) {
            if data["host_read_only"].as_bool() == Some(true) {
                "read-only"
            } else {
                "present; writable by permission bits"
            }
        } else {
            "not created"
        }
    );
    outln!(
        "  transport     {} · fallback {}",
        transport["kind"].as_str().unwrap_or("none"),
        transport["fail_soft"].as_str().unwrap_or("plain rustc")
    );
    let grants = contained["grants"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    outln!(
        "  grants        {}",
        if grants.is_empty() { "(none)" } else { &grants }
    );
    if let Some(last) = contained["last_launch_probe"].as_object() {
        outln!(
            "  contained     {}: {} ({})",
            last.get("backend")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown"),
            if last.get("active").and_then(|v| v.as_bool()) == Some(true) {
                "reachable + writable"
            } else {
                "fallback"
            },
            last.get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("no reason")
        );
    } else {
        outln!("  contained     not yet proven (next sandbox launch records the probe)");
    }
    if let Some(fallback) = report["last_runtime_fallback"].as_str() {
        outln!("  last fallback {fallback}");
    }
    outln!("  backend scope bwrap proven; other backends fall back to plain rustc");
    outln!(
        "  remediation   {}",
        report["remediation"].as_str().unwrap_or("use plain rustc")
    );
}

/// The derived enforcement matrix for THIS host: what each reachable backend
/// actually enforces (filesystem / network isolation, resource-ceiling strength,
/// process scoping, honest class), plus the demanded isolation floor and whether
/// it is met. Aggregation-only — every cell comes from
/// [`thegn_core::sandbox_matrix::row`], derived from the same predicates the
/// resolver uses, so it can never disagree with what actually launches. The
/// ceiling cell is refined by the probed
/// [`CpuCap`](thegn_core::sandbox_cpucap::CpuCap), so a host without cgroup cpu
/// delegation shows a soft ceiling for the host-toolchain backends, not hard.
fn enforcement_matrix_report(cfg: &Config) {
    use thegn_core::sandbox_matrix;
    let os = thegn_core::sandbox_backend::host_os();
    let probed = thegn_core::sandbox_cpucap::detect_cap_facts();
    outln!(
        "Enforcement matrix ({}, derived from the resolver)",
        os.as_str()
    );
    outln!(
        "  {:<14} {:<10} {:<22} {:<26} {:<10} {:<10} {:<26} class",
        "backend",
        "fs",
        "net",
        "ceiling",
        "memory",
        "pids",
        "scoping"
    );
    for r in sandbox_matrix::column_for(os) {
        let caveat = if r.verified { "" } else { "  (unverified)" };
        outln!(
            "  {:<14} {:<10} {:<22} {:<26} {:<10} {:<10} {:<26} {}{}",
            r.backend.label(),
            r.fs.as_str(),
            r.net.as_str(),
            r.ceiling_label(Some(probed)),
            r.memory_label(Some(probed)),
            r.pids.as_str(),
            r.scoping.as_str(),
            r.class.as_str(),
            caveat,
        );
    }
    floor_report(cfg);
    file_access_report(cfg);
    home_report(cfg);
    network_rules_report(cfg);
}

/// The `$HOME` confidentiality line (THE-215): whether the host `$HOME` is hidden,
/// read-only-visible, or writable for the launch this host would pick under the
/// configured profile. Read-only is NOT confidential — only `hidden` is.
fn home_report(cfg: &Config) {
    use thegn_core::sandbox_mounts::{HomeView, planned_home_view};
    let report = thegn_core::sandbox_support::support_report(
        &shell_chain(cfg),
        &Placement::Local,
        cfg_oci_runtime(cfg),
    );
    let backend = thegn_core::sandbox_support::first_ready(&report)
        .map(|r| r.backend)
        .unwrap_or(Backend::None);
    let profile = cfg.sandbox.profile;
    let view = planned_home_view(profile, backend);
    let note = match view {
        HomeView::Hidden => "private tmpfs + reviewed read-only allowlist",
        HomeView::ReadOnly => "whole host $HOME readable (integrity only, not confidential)",
        HomeView::Writable => "whole host $HOME readable AND writable",
    };
    outln!("  home          {} — {note}", view.as_str());
    for line in format_xdg_omissions(&current_xdg_omissions(cfg)) {
        outln!("                XDG carve-out omitted: {line}");
    }
    for line in home_report_lines(profile, view, cfg.sandbox.enabled) {
        outln!("                {line}");
    }
    // Sealed tiers drop any `[sandbox] mounts` entry reaching the credential deny
    // list. Say which, by path only.
    if profile.hides_home()
        && let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        for p in thegn_core::sandbox_mounts::sealed_dropped_cfg_mounts(
            &cfg.sandbox.mounts,
            std::path::Path::new(&home),
        ) {
            outln!("                dropped mount {p} (reaches a protected $HOME path)");
        }
    }
}

pub(crate) fn home_report_lines(
    profile: SandboxProfile,
    view: thegn_core::sandbox_mounts::HomeView,
    enabled: bool,
) -> Vec<String> {
    if profile.hides_home() && !enabled {
        vec![format!(
            "NOT ENFORCED: [sandbox] enabled = false — profile `{}` is not applied, panes run on the host with the whole $HOME. {}",
            profile.as_str(),
            thegn_core::sandbox_floor::standard_switch_hint(None)
        )]
    } else if profile.hides_home() && view != thegn_core::sandbox_mounts::HomeView::Hidden {
        vec![format!(
            "MISSED: profile `{}` demands a hidden $HOME; this host would refuse to launch it. {}",
            profile.as_str(),
            thegn_core::sandbox_floor::standard_switch_hint(None)
        )]
    } else {
        Vec::new()
    }
}

fn network_rules_report(cfg: &Config) {
    if !(cfg.sandbox.network_allow.is_empty() && cfg.sandbox.network_block.is_empty()) {
        let report = thegn_core::sandbox_support::support_report(
            &shell_chain(cfg),
            &Placement::Local,
            cfg_oci_runtime(cfg),
        );
        let backend = thegn_core::sandbox_support::first_ready(&report)
            .map(|r| r.backend)
            .unwrap_or(Backend::None);
        if let Some(line) = network_rules_line(&cfg.sandbox, backend) {
            outln!("  network rules {line}");
        }
    }
    for (name, env) in &cfg.env {
        if let Some(line) = env_network_rules_line(&cfg.sandbox, env) {
            outln!("  network rules [env.{name}] {line}");
        }
    }
}

fn network_rules_line(sb: &thegn_core::config::SandboxConfig, backend: Backend) -> Option<String> {
    rules_line(
        sb.network,
        &sb.network_allow,
        &sb.network_block,
        backend,
        &Placement::Local,
    )
}

/// The rules line for a provider env: its `[env.<n>] sandbox` lists (or the
/// inherited `[sandbox]` lists) against the env's provider placement, so a
/// provider without an egress policy API is reported as NOT enforcing them.
fn env_network_rules_line(
    base: &thegn_core::config::SandboxConfig,
    env: &thegn_core::config::EnvConfig,
) -> Option<String> {
    if env.placement != thegn_core::config::PlacementMode::Provider {
        return None;
    }
    let network = env.sandbox.network.unwrap_or(base.network);
    let allow = env
        .sandbox
        .network_allow
        .as_deref()
        .unwrap_or(base.network_allow.as_slice());
    let block = env
        .sandbox
        .network_block
        .as_deref()
        .unwrap_or(base.network_block.as_slice());
    let placement = Placement::Provider(thegn_core::placement::ProviderPlacement {
        provider: env.provider.provider.clone(),
        id: String::new(),
        interactive_prefix: Vec::new(),
        control_prefix: Vec::new(),
        up_command: Vec::new(),
        down_command: Vec::new(),
    });
    rules_line(network, allow, block, Backend::None, &placement)
}

fn rules_line(
    network: thegn_core::config::Network,
    allow: &[String],
    block: &[String],
    backend: Backend,
    placement: &Placement,
) -> Option<String> {
    if allow.is_empty() && block.is_empty() {
        return None;
    }
    if thegn_core::sandbox::lower_universal_deny(network, block)
        == thegn_core::config::Network::None
        && network.resolved() != thegn_core::config::Network::None
    {
        return Some("network_block contains `*` — launches are offline (network = none)".into());
    }
    thegn_core::sandbox::hostname_rules_note_for(
        network.resolved(),
        allow,
        block,
        backend,
        placement,
    )
    .map(|note| note.trim_start_matches("sandbox ").to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum GitMetadataExposure {
    SharedReadWrite { common_dir: std::path::PathBuf },
    InsideWorktree,
    HostFilesystem,
    NotMounted,
    NotInRepository,
    Unmodelled,
}

fn git_metadata_exposure(
    backend: Backend,
    file_access: FileAccess,
    worktree: Option<&std::path::Path>,
    git_common: Option<&std::path::Path>,
) -> GitMetadataExposure {
    let (Some(worktree), Some(git_common)) = (worktree, git_common) else {
        return GitMetadataExposure::NotInRepository;
    };
    if matches!(backend, Backend::Systemd | Backend::None)
        || matches!(file_access, FileAccess::All | FileAccess::Host)
    {
        return GitMetadataExposure::HostFilesystem;
    }
    if matches!(
        backend,
        Backend::Wsl | Backend::WinAppContainer | Backend::WinJobObject
    ) {
        return GitMetadataExposure::Unmodelled;
    }
    if file_access == FileAccess::None {
        return GitMetadataExposure::NotMounted;
    }
    if !backend.is_oci() && backend != Backend::Bwrap {
        return GitMetadataExposure::Unmodelled;
    }
    if git_common == worktree || git_common.starts_with(worktree) {
        GitMetadataExposure::InsideWorktree
    } else {
        GitMetadataExposure::SharedReadWrite {
            common_dir: git_common.to_path_buf(),
        }
    }
}

fn git_metadata_for_config(cfg: &Config, backend: Backend) -> GitMetadataExposure {
    if !cfg.sandbox.enabled {
        return GitMetadataExposure::HostFilesystem;
    }
    let worktree = current_worktree_root();
    let git_common = worktree.as_deref().map(thegn_core::util::git_common_dir);
    let git_common = git_common.map(|common| std::fs::canonicalize(&common).unwrap_or(common));
    git_metadata_exposure(
        backend,
        cfg.sandbox.file_access,
        worktree.as_deref(),
        git_common.as_deref(),
    )
}

/// `mode` is the resolved `[sandbox.git]` mode, which decides how the shared
/// `.git` of a linked worktree is actually mounted.
fn git_metadata_line(exposure: &GitMetadataExposure, mode: SandboxGitMode) -> String {
    match exposure {
        GitMetadataExposure::SharedReadWrite { common_dir } => match mode {
            SandboxGitMode::Full => format!(
                "shared git dir {} is mounted read-write into sandboxed panes ([sandbox.git] mode = \"full\": hooks and refs writable; .git/config pinned read-only)",
                common_dir.display()
            ),
            SandboxGitMode::ReadOnly => format!(
                "shared git dir {} is mounted read-only into sandboxed panes ([sandbox.git] mode = \"read-only\"; the worktree is read-only too)",
                common_dir.display()
            ),
            SandboxGitMode::CommitOnly | SandboxGitMode::PushLane => format!(
                "shared git dir {} is mounted into sandboxed panes as [sandbox.git] mode = \"{mode}\": shared .git read-only except the lane's refs/objects/worktree metadata (fully read-only when the worktree is not a namespaced lane branch)",
                common_dir.display()
            ),
        },
        GitMetadataExposure::InsideWorktree => {
            "git dir is inside the worktree and shares its read-write mount (hooks writable)"
                .to_string()
        }
        GitMetadataExposure::HostFilesystem => {
            "sandboxed panes see the host filesystem (no mount boundary for git metadata)"
                .to_string()
        }
        GitMetadataExposure::NotMounted => {
            "git metadata is not mounted (file_access = none)".to_string()
        }
        GitMetadataExposure::NotInRepository => "not run inside a git worktree".to_string(),
        GitMetadataExposure::Unmodelled => "not modelled for this backend".to_string(),
    }
}

fn git_metadata_json(exposure: &GitMetadataExposure, mode: SandboxGitMode) -> serde_json::Value {
    let (kind, path) = match exposure {
        GitMetadataExposure::SharedReadWrite { common_dir } => {
            ("shared_read_write", Some(common_dir.display().to_string()))
        }
        GitMetadataExposure::InsideWorktree => ("inside_worktree", None),
        GitMetadataExposure::HostFilesystem => ("host_filesystem", None),
        GitMetadataExposure::NotMounted => ("not_mounted", None),
        GitMetadataExposure::NotInRepository => ("not_in_repository", None),
        GitMetadataExposure::Unmodelled => ("unmodelled", None),
    };
    serde_json::json!({
        "exposure": kind,
        "path": path,
        "detail": git_metadata_line(exposure, mode),
    })
}

/// The isolation floor line: the effective minimum, its source, and whether
/// the launch this host would actually pick meets it — computed with the same
/// pure [`thegn_core::sandbox_floor::decide`] the launch path uses.
fn floor_report(cfg: &Config) {
    use thegn_core::config::IsolationFloor;
    use thegn_core::sandbox_floor::{
        FloorDecision, containment_summary, decide, floor_in_force, miss_policy_in_force,
    };
    let floor = floor_in_force(&cfg.sandbox, false);
    let macos = cfg!(target_os = "macos");
    let source = if cfg.sandbox.isolation_floor.is_some() {
        "configured"
    } else {
        "default"
    };
    let report = local_backend_report(cfg);
    let (backend, actual) = effective_first_ready(cfg, &report);
    // The strongest class any usable backend could give, for a concrete remedy.
    let best = report
        .iter()
        .filter(|r| r.state.usable())
        .filter_map(|r| r.isolation)
        .max_by_key(|c| c.rank().unwrap_or(0))
        .unwrap_or(actual);
    let isolation =
        thegn_core::sandbox_floor::isolation_report(&cfg.sandbox, backend, actual, best);
    if floor == IsolationFloor::Off && source == "default" {
        let bypass = if !cfg.sandbox.enabled {
            "sandbox disabled"
        } else {
            "backend = \"none\""
        };
        outln!("  floor         off (default floor not applied: {bypass})");
    } else if floor == IsolationFloor::Off {
        outln!("  floor         off (configured)");
    } else {
        outln!(
            "  floor         {} (on miss: {}; {})",
            floor.as_str(),
            miss_policy_in_force(&cfg.sandbox).as_str(),
            source
        );
        match decide(floor, miss_policy_in_force(&cfg.sandbox), actual, best) {
            FloorDecision::Ok => outln!(
                "                met — this host would launch at `{}`",
                actual
            ),
            FloorDecision::BypassProvider => {
                outln!(
                    "                {} — thegn does not enforce the floor on a provider placement",
                    thegn_core::sandbox_floor::PROVIDER_UNVERIFIED
                )
            }
            FloorDecision::Degrade(m) => {
                outln!("{}", floor_miss_line(&m, false, macos))
            }
            FloorDecision::Fail(m) => {
                outln!("{}", floor_miss_line(&m, true, macos))
            }
        }
    }
    for line in isolation_lines(&isolation) {
        outln!("{line}");
    }
    outln!(
        "{}",
        containment_line(containment_summary(cfg.sandbox.enabled, actual))
    );
    for line in crate::sandbox_admission::route_lines() {
        outln!("{line}");
    }
}

/// Render the doctor row for a floor miss using the platform of this doctor
/// process, which may differ from the class reported for a remote launch.
fn floor_miss_line(
    miss: &thegn_core::sandbox_floor::FloorMiss,
    refusal: bool,
    macos: bool,
) -> String {
    if refusal {
        format!(
            "                MISSED (would refuse to launch): {}",
            miss.refusal_for(macos)
        )
    } else {
        format!(
            "                MISSED (would degrade + warn): {}",
            miss.message_for(macos)
        )
    }
}

/// Format requested, resolved, and enforced isolation as three stable report lines.
fn isolation_lines(report: &thegn_core::sandbox_floor::IsolationReport) -> [String; 3] {
    [
        format!(
            "  requested     profile `{}`, network `{}`, floor `{}` ({}, on miss: {}), file access `{}`",
            report.requested.profile.as_str(),
            report.requested.network.as_str(),
            report.requested.floor.as_str(),
            if report.requested.floor_configured {
                "configured"
            } else {
                "default"
            },
            report.requested.on_floor_miss.as_str(),
            thegn_core::sandbox_floor::file_access_str(report.requested.file_access),
        ),
        format!(
            "  resolved      `{}` at `{}`, network `{}`",
            report.resolved.backend.label(),
            report.resolved.class.as_str(),
            report.requested.network.resolved().as_str(),
        ),
        format!(
            "  enforced      floor: {}; containment: {}; file access: {}; network: {}",
            report.enforced.floor.as_str(),
            report.enforced.containment.as_str(),
            if report.enforced.file_access {
                "enforced"
            } else {
                "NOT ENFORCED"
            },
            enforced_network_label(
                report.requested.network,
                report.resolved.backend,
                report.resolved.class,
            ),
        ),
    ]
}

/// The local support report for the shell chain (empty when the sandbox is disabled).
pub(super) fn local_backend_report(
    cfg: &Config,
) -> Vec<thegn_core::sandbox_support::BackendSupport> {
    if !cfg.sandbox.enabled {
        return Vec::new();
    }
    thegn_core::sandbox_support::support_report(
        &shell_chain(cfg),
        &Placement::Local,
        cfg_oci_runtime(cfg),
    )
}

/// Remediation for an installed bwrap whose live namespace probe failed.
/// A PATH hit alone is not enough to make bwrap usable on hosts whose user
/// namespaces are denied by container policy, sysctl, or AppArmor.
fn bwrap_probe_remedy(status: &thegn_core::sandbox_userns::UsernsStatus) -> Option<String> {
    use thegn_core::sandbox_userns::{BwrapFailure, UsernsStatus};
    match status {
        UsernsStatus::Available | UsernsStatus::SetuidBwrap => None,
        UsernsStatus::AppArmorRestricted { .. } => None,
        UsernsStatus::DisabledSysctl(key) => Some(format!(
            "bwrap user namespaces are disabled by `{key}`; enable unprivileged user namespaces or use rootless Podman"
        )),
        UsernsStatus::Denied(BwrapFailure::UidMapDenied) => Some(
            "bwrap could not set up its uid map (Permission denied); user namespaces are blocked by host/container policy, so enable them or use rootless Podman".into(),
        ),
        UsernsStatus::Denied(BwrapFailure::NoPermissionNs) => Some(
            "bwrap was denied permission to create user namespaces; check AppArmor/container policy or use rootless Podman".into(),
        ),
        UsernsStatus::Denied(BwrapFailure::RtmNewaddr) => Some(
            "bwrap could not create its network namespace; check host policy or use rootless Podman".into(),
        ),
        UsernsStatus::Denied(BwrapFailure::Other(stderr)) => Some(format!(
            "bwrap namespace probe failed: {}; check host namespace policy or use rootless Podman",
            sanitize_terminal_detail(stderr, 240)
        )),
        UsernsStatus::Unknown(reason) => Some(format!(
            "bwrap namespace probe could not confirm support ({reason}); retry the probe or use rootless Podman"
        )),
    }
}

/// Explain why an installed systemd-run is unavailable to this login.
fn systemd_probe_remedy(evidence: Option<&str>) -> Option<String> {
    let detail = evidence?.to_ascii_lowercase();
    let user_manager_failure = detail.contains("failed to connect to bus")
        || detail.contains("no medium found")
        || (detail.contains("user@") && detail.contains("not found"));
    user_manager_failure.then(|| {
        "systemd-run could not reach this login's user manager; start the user manager or use bwrap/rootless Podman".into()
    })
}

fn sanitize_terminal_detail(detail: &str, max_chars: usize) -> String {
    detail
        .chars()
        .map(|ch| {
            if ch.is_control() || ch.is_whitespace() {
                ' '
            } else {
                ch
            }
        })
        .filter(|ch| *ch != '\u{1b}')
        .take(max_chars)
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Resolve the backend and class the local shell would actually enter.
pub(super) fn effective_first_ready(
    cfg: &Config,
    report: &[thegn_core::sandbox_support::BackendSupport],
) -> (Backend, IsolationClass) {
    effective_first_ready_with(cfg, report, |backend| {
        backend.accepts_runtime_flag()
            && cfg_oci_runtime(cfg).is_some_and(
                |rt| match thegn_core::sandbox_runtime::runtime_req(rt) {
                    Some(req) => {
                        thegn_core::util::which_path(req.binary).is_some()
                            && (!req.needs_kvm || thegn_core::util::kvm_accessible())
                    }
                    None => true,
                },
            )
    })
}

fn effective_first_ready_with(
    cfg: &Config,
    report: &[thegn_core::sandbox_support::BackendSupport],
    runtime_works: impl Fn(Backend) -> bool,
) -> (Backend, IsolationClass) {
    if !cfg.sandbox.enabled {
        return (Backend::None, IsolationClass::HostProcess);
    }
    let floor = thegn_core::sandbox_floor::floor_in_force(&cfg.sandbox, false);
    let on_miss = thegn_core::sandbox_floor::miss_policy_in_force(&cfg.sandbox);
    for candidate in thegn_core::launch_backend::candidates(&cfg.sandbox) {
        let Some(backend) = Backend::from_config(candidate.backend) else {
            continue;
        };
        let ready = report
            .iter()
            .find(|row| row.backend == backend)
            .is_some_and(|row| row.state.usable());
        let runtime_works = runtime_works(backend);
        if backend != Backend::None && !ready {
            continue;
        }
        let actual = isolation_of(
            backend.label(),
            if runtime_works {
                cfg_oci_runtime(cfg)
            } else {
                None
            },
        )
        .unwrap_or(IsolationClass::HostProcess);
        let admitted = match thegn_core::sandbox_floor::decide(floor, on_miss, actual, actual) {
            thegn_core::sandbox_floor::FloorDecision::Ok
            | thegn_core::sandbox_floor::FloorDecision::BypassProvider
            | thegn_core::sandbox_floor::FloorDecision::Degrade(_) => true,
            thegn_core::sandbox_floor::FloorDecision::Fail(_) => false,
        };
        if admitted {
            return (backend, actual);
        }
    }
    (Backend::None, IsolationClass::HostProcess)
}

/// The human-readable containment state, kept pure for direct formatter tests.
fn containment_line(containment: thegn_core::sandbox_floor::Containment) -> String {
    use thegn_core::sandbox_floor::Containment;
    match containment {
        Containment::Uncontained => format!(
            "  containment   NOT CONTAINED — sandbox is enabled but this host would launch at host-process (no runtime in the chain is ready); {} (see the backend table above). To run unsandboxed deliberately, choose \"run on host\" in the launch prompt or set `[sandbox] enabled = false` (panes then have no containment)",
            thegn_core::sandbox_floor::no_backend_fix_here()
        ),
        Containment::Disabled => {
            "  containment   none — [sandbox] enabled = false: panes run on the host".to_string()
        }
        Containment::Contained(class) => {
            format!("  containment   contained at `{}`", class.as_str())
        }
        Containment::ProviderManaged => {
            "  containment   provider-managed (unverified by thegn)".to_string()
        }
    }
}

/// Report file-scope enforcement for the backend the local shell would enter.
fn file_access_report(cfg: &Config) {
    let report = local_backend_report(cfg);
    let (backend, _) = effective_first_ready(cfg, &report);
    if let Some(line) = file_access_line(cfg.sandbox.file_access, backend) {
        outln!("{line}");
    }
}

/// Pure explanation for a requested file scope that the selected backend cannot enforce.
fn file_access_line(file_access: FileAccess, backend: Backend) -> Option<String> {
    if thegn_core::sandbox_floor::file_access_enforced(backend, file_access) {
        return None;
    }
    let scope = match file_access {
        FileAccess::Worktree => "worktree",
        FileAccess::WorktreePlusCaches => "worktree_plus_caches",
        FileAccess::Custom => "custom",
        FileAccess::All => "all",
        FileAccess::Host => "host",
        FileAccess::None => "none",
    };
    let note = match backend {
        Backend::None => "the pane runs on the host",
        Backend::Systemd => {
            "the pane sees the host root (ProtectSystem/ProtectHome hardening only)"
        }
        Backend::WinJobObject => {
            "the pane runs as a host process; process scoping does not hide filesystem paths"
        }
        Backend::WinAppContainer => {
            "the requested scope is not translated into an AppContainer filesystem policy"
        }
        _ => "this backend does not enforce the requested filesystem scope",
    };
    Some(format!(
        "  file access   requested `{scope}` — NOT ENFORCED on {}: {note}",
        backend.label()
    ))
}

/// Machine-readable key for the CPU-cap enforcement mechanism.
fn cpu_cap_key(m: thegn_core::sandbox_cpucap::CpuCap) -> &'static str {
    use thegn_core::sandbox_cpucap::CpuCap;
    match m {
        CpuCap::ScopeHard => "cgroup-hard",
        CpuCap::NiceSoft => "nice-soft",
        CpuCap::None => "none",
    }
}

/// Report the resolved CPU/memory caps and the enforcement mechanism that would
/// apply on THIS host, so a user can see whether the cap is a hard cgroup
/// ceiling or a soft `nice` fallback (or unset). Detection only.
fn cpu_cap_report(cfg: &Config) {
    let limits = &cfg.sandbox.limits;
    let host_os = thegn_core::sandbox_backend::host_os();
    // The hardware count, matching what `set_aggregate_caps` would publish.
    let ncpu = thegn_core::sandbox_cpucap::physical_ncpu();
    let per_pane = limits.cpu.as_deref().filter(|s| !s.trim().is_empty());
    let total = thegn_core::sandbox_cpucap::resolve_cpu_total(
        limits.cpu_total.as_deref().unwrap_or("auto"),
        ncpu,
    );
    let mem_total = limits
        .memory_total
        .as_deref()
        .and_then(thegn_core::sandbox_cpucap::resolve_memory_total);
    let mem_pane = limits.memory.as_deref().filter(|s| !s.trim().is_empty());
    if per_pane.is_none() && total.is_none() && mem_total.is_none() && mem_pane.is_none() {
        outln!("  cpu cap       (unset)");
        return;
    }
    let facts = thegn_core::sandbox_cpucap::detect_cap_facts();
    let mut parts = Vec::new();
    if let Some(c) = per_pane {
        parts.push(format!("{c} cores/pane"));
    }
    if let Some(q) = &total {
        parts.push(format!("{q} total"));
    }
    if parts.is_empty() {
        outln!("  cpu cap       (unset)");
    } else {
        // `label_on`, not `label`: the mechanism can be genuinely *detected*
        // and genuinely unable to reach a pane on this OS. Reporting the probe
        // rather than the outcome is what had macOS claiming a `nice` cap that
        // never applies to anything.
        outln!(
            "  cpu cap       {}  ({})",
            parts.join(" · "),
            if host_os == thegn_core::sandbox_backend::HostOs::MacOs && facts.nice {
                "soft (nice/QoS)".to_string()
            } else {
                facts.label_on(host_os)
            }
        );
        if let Some(note) = thegn_core::sandbox_cpucap::detected_scope_skipped_note() {
            outln!("  cpu cap note  {note}");
        }
    }
    // Memory is reported separately because the two halves mean different
    // things: per-pane is a hard `MemoryMax` (exceed it and the pane's tree is
    // OOM-killed), aggregate is a `MemoryHigh` watermark (exceed it and the
    // slice is throttled and reclaimed, never killed).
    if let Some(summary) = memory_cap_summary(mem_pane, mem_total.as_deref(), host_os) {
        outln!("  mem cap       {summary}");
    }
    slice_live_report(total.as_deref(), mem_total.as_deref());
}

fn memory_cap_summary(
    per_pane: Option<&str>,
    total: Option<&str>,
    host_os: thegn_core::sandbox_backend::HostOs,
) -> Option<String> {
    let macos = host_os == thegn_core::sandbox_backend::HostOs::MacOs;
    let mut parts = Vec::new();
    if let Some(memory) = per_pane {
        if macos {
            parts.push(format!(
                "{memory}/pane memory limit not enforceable for local macOS host panes; use apple or podman for a hard ceiling"
            ));
        } else {
            parts.push(format!("{memory}/pane hard"));
        }
    }
    if let Some(memory) = total {
        if macos {
            parts.push(format!(
                "{memory} total not enforceable without a cgroup-backed host"
            ));
        } else {
            parts.push(format!("{memory} total (high-water)"));
        }
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// Configured-vs-live for the shared slice, plus a drift flag.
///
/// The config says what this thegn *would* publish; the slice says what is
/// actually bounding every pane, terminal and gate build right now. They came
/// apart in practice — `thegn.slice` is a single user-level unit and
/// `set-property` is last-writer-wins across every thegn on the session, so a
/// stale or nested writer could leave the live ceiling far below the configured
/// one with nothing in the config to show for it. Best-effort: no systemd, no
/// `systemctl`, or no such unit yet prints one honest line and never fails.
fn slice_live_report(configured_cpu: Option<&str>, configured_mem: Option<&str>) {
    let unit = thegn_core::sandbox_cpucap::CPU_SLICE;
    let Some(live) = live_slice_caps() else {
        outln!("  slice live    (not readable — user manager or slice properties unavailable)");
        return;
    };
    let shown = |v: Option<&str>| v.unwrap_or("unset").to_string();
    outln!(
        "  slice live    {unit}: CPUQuota={} CPUWeight={} MemoryHigh={}",
        shown(live.cpu_quota.as_deref()),
        shown(live.cpu_weight.as_deref()),
        shown(live.memory_high.as_deref()),
    );
    let mut drift = Vec::new();
    if live.cpu_quota.as_deref() != configured_cpu {
        drift.push(format!(
            "CPUQuota configured {} vs live {}",
            shown(configured_cpu),
            shown(live.cpu_quota.as_deref())
        ));
    }
    // Compared as BYTES: "56G" and "60129542144" are the same cap, and string
    // comparison flagged every correctly-applied one as drift.
    let as_bytes = |v: Option<&str>| v.and_then(thegn_core::sandbox_cpucap::mem_bytes);
    if as_bytes(live.memory_high.as_deref()) != as_bytes(configured_mem) {
        drift.push(format!(
            "MemoryHigh configured {} vs live {}",
            shown(configured_mem),
            shown(live.memory_high.as_deref())
        ));
    }
    if drift.is_empty() {
        return;
    }
    outln!("                DRIFT: {}", drift.join("; "));
    if thegn_core::sandbox_cpucap::inside_thegn_slice() {
        outln!(
            "                (this thegn is nested inside {unit} — it inherits the \
             ceiling and never publishes, so the live value is another instance's)"
        );
    } else {
        outln!(
            "                the live value wins until something republishes; \
             restart thegn to apply the configured one"
        );
    }
}

/// The pinned-vs-installed state phrase for a managed tool, given its resolution.
fn tool_version_state(tool: &ManagedTool, res: &Resolution) -> String {
    match res {
        Resolution::Managed { current: true, .. } => format!("pinned {}, current", tool.version),
        Resolution::Managed { .. } if tool.bin_path().exists() => {
            format!("pinned {}, installed differs", tool.version)
        }
        Resolution::Managed { .. } => {
            if crate::managed_tool::managed_install_unavailable(tool).is_some() {
                format!("pinned {}, managed install unavailable", tool.version)
            } else {
                format!("pinned {}, not installed", tool.version)
            }
        }
        _ => format!("external (managed pin {} bypassed)", tool.version),
    }
}

fn managed_install_note_for_resolution(tool: &ManagedTool, res: &Resolution) -> Option<String> {
    if matches!(res, Resolution::Managed { .. }) {
        crate::managed_tool::managed_install_unavailable(tool)
    } else {
        None
    }
}

/// Report each known managed tool: the tier that resolves it (override / PATH /
/// managed), its path, and the pinned-vs-installed state — so a user can see
/// whether a tool is overridden, found on PATH, or managed, and if the managed
/// copy is current. Detection only; resolves via config override + PATH.
fn managed_tools_report(cfg: &Config) {
    outln!("Managed tools ([managed_tools])");
    for tool in crate::managed_tool::known() {
        let over = cfg.managed_tools.get(&tool.name);
        let res = tool.resolve(over, thegn_core::util::which_path);
        outln!(
            "  {:<10} {:<9} {}",
            tool.name,
            res.tier(),
            tool_version_state(&tool, &res)
        );
        outln!("             {}", res.path());
        if let Some(reason) = managed_install_note_for_resolution(&tool, &res) {
            outln!("             note: {reason}");
        }
        // BugStalker is Linux-x86-64-only; flag the gate so a "not installed"
        // row on an unsupported host isn't read as merely "run setup".
        if tool.name == "bugstalker"
            && let Some(reason) = thegn_core::debug::unsupported_reason()
        {
            outln!("             note: {reason}");
        }
        if matches!(res, Resolution::Managed { .. }) {
            let status = crate::managed_tool::installed_provenance(&tool);
            let provenance = match &status {
                crate::managed_tool::ProvenanceStatus::NotApplicable => {
                    "n/a (release download)".to_owned()
                }
                crate::managed_tool::ProvenanceStatus::NotInstalled => "not installed".to_owned(),
                crate::managed_tool::ProvenanceStatus::Verified => "verified".to_owned(),
                crate::managed_tool::ProvenanceStatus::MissingRecord => {
                    "no install record (the next use reinstalls it through the contained installer)"
                        .to_owned()
                }
                crate::managed_tool::ProvenanceStatus::Mismatch(reason) => format!(
                    "MISMATCH: {reason} (refused until reinstalled: remove {})",
                    tool.managed_dir().display()
                ),
            };
            outln!("             provenance: {provenance}");
        }
    }
}

/// Every tool has a provenance status; `external` and a null reason mean the
/// tool resolves through an override or PATH rather than its managed install.
fn managed_tools_json(cfg: &Config) -> serde_json::Value {
    let tools: Vec<serde_json::Value> = crate::managed_tool::known()
        .into_iter()
        .map(|tool| {
            let over = cfg.managed_tools.get(&tool.name);
            let res = tool.resolve(over, thegn_core::util::which_path);
            let is_bugstalker = tool.name == "bugstalker";
            let mut report = serde_json::json!({
                "name": tool.name,
                "tier": res.tier(),
                "path": res.path(),
                "pinned": tool.version,
                "current": matches!(res, Resolution::Managed { current: true, .. }),
            });
            let (provenance, provenance_reason) = match &res {
                Resolution::Managed { .. } => {
                    let status = crate::managed_tool::installed_provenance(&tool);
                    (status.as_str(), status.reason().map(str::to_owned))
                }
                _ => ("external", None),
            };
            report["provenance"] = serde_json::json!(provenance);
            report["provenance_reason"] = serde_json::json!(provenance_reason);
            let managed_install_note = crate::managed_tool::managed_install_unavailable(&tool);
            report["managed_install_available"] = serde_json::json!(managed_install_note.is_none());
            report["managed_install_note"] = serde_json::json!(managed_install_note);
            if is_bugstalker {
                report["platform_supported"] =
                    serde_json::json!(thegn_core::debug::platform_supported());
                report["platform_note"] =
                    serde_json::json!(thegn_core::debug::unsupported_reason());
            }
            report
        })
        .collect();
    serde_json::Value::Array(tools)
}

/// Human-readable name for the resolved connectivity state.
fn connectivity_str(c: thegn_core::connectivity::Connectivity) -> &'static str {
    use thegn_core::connectivity::Connectivity;
    match c {
        Connectivity::Online => "online",
        Connectivity::Offline => "offline",
        Connectivity::Unknown => "unknown (no probe yet)",
    }
}

fn offline_network_summary() -> &'static str {
    "when offline  pause PR/CI/issue refreshes; MCPs may still need network (caches served stale)"
}

fn network_report(cfg: &Config) {
    // `cfg` is post-processed, so the forced mode is already installed into the
    // holder; `current()` reflects `[network] mode` here.
    outln!("Network / offline ([network])");
    outln!("  mode          {}", cfg.network.mode.as_str());
    outln!(
        "  resolved      {}",
        connectivity_str(thegn_core::connectivity::current())
    );
    outln!(
        "  offline after {} consecutive failures",
        cfg.network.offline_after_failures
    );
    outln!(
        "  recovery probe every {}s while offline",
        cfg.network.recovery_probe_secs
    );
    outln!("  {}", offline_network_summary());
}

fn network_json(cfg: &Config) -> serde_json::Value {
    serde_json::json!({
        "mode": cfg.network.mode.as_str(),
        "resolved": connectivity_str(thegn_core::connectivity::current()),
        "offline_after_failures": cfg.network.offline_after_failures,
        "recovery_probe_secs": cfg.network.recovery_probe_secs,
    })
}

/// Report MCP servers from thegn config and pipeline Codex settings.
fn mcp_servers_report(cfg: &Config) {
    outln!("MCP servers (thegn config + pipeline Codex settings)");
    let servers = mcp_servers(cfg);
    if servers.is_empty() {
        outln!("  (none declared)");
        return;
    }
    for (source, name, argv, grants, path) in servers {
        outln!("{}", mcp_server_headline(&source, &name, &argv));
        if let Some(status) =
            mcp_binary_status_in_path(argv.first().map(String::as_str), path.as_deref())
        {
            outln!("{}", mcp_binary_status_line(&status));
        }
        if let Some(grants) = grants {
            if grants.is_empty() {
                outln!("               grants: none (acquisition refused)");
            } else {
                outln!("               grants: {}", grants.join(", "));
            }
        } else {
            outln!("               settings: configured in Codex");
        }
    }
}

/// Keep untrusted text on one terminal line without rewriting ordinary path
/// or Unicode characters.
fn escape_control_characters(text: &str) -> String {
    text.chars()
        .flat_map(|ch| {
            if ch.is_control() {
                ch.escape_default().collect::<Vec<_>>()
            } else {
                vec![ch]
            }
        })
        .collect()
}

/// A launch argv as doctor may show it. Server arguments routinely carry API
/// keys (`--api-key …`, `TOKEN=…`, `https://user:pass@…`), and doctor output is
/// pasted into bug reports, so secret-bearing shapes become the placeholder.
fn mcp_display_argv(argv: &[String]) -> Vec<String> {
    thegn_core::log_redact::redact_argv(argv)
        .iter()
        .map(|word| thegn_core::log_redact::redact_text_line(word))
        .collect()
}

/// A binary-status row for the text report: secrets are redacted from the
/// command or path it quotes and controls are escaped before printing.
fn mcp_binary_status_line(status: &str) -> String {
    format!(
        "               binary: {}",
        escape_control_characters(&thegn_core::log_redact::redact_text_line(status))
    )
}

/// The first report line for one MCP server. Codex settings live in a provider
/// home an agent can write, so names and arguments are redacted and kept on
/// one terminal line with control characters escaped.
fn mcp_server_headline(source: &str, name: &str, argv: &[String]) -> String {
    format!(
        "  {:<12} {} ({})",
        escape_control_characters(name),
        escape_control_characters(&mcp_display_argv(argv).join(" ")),
        escape_control_characters(source)
    )
}

fn mcp_servers_json(cfg: &Config) -> serde_json::Value {
    serde_json::Value::Array(
        mcp_servers(cfg)
            .into_iter()
            .map(|(source, name, argv, grants, path)| {
                let binary_status =
                    mcp_binary_status_in_path(argv.first().map(String::as_str), path.as_deref())
                        .map(|status| thegn_core::log_redact::redact_text_line(&status));
                serde_json::json!({
                    "source": source,
                    "name": name,
                    "command": mcp_display_argv(&argv),
                    "binary_status": binary_status,
                    "grants": grants,
                })
            })
            .collect(),
    )
}

#[allow(clippy::type_complexity)]
fn mcp_servers(
    cfg: &Config,
) -> Vec<(
    String,
    String,
    Vec<String>,
    Option<Vec<String>>,
    Option<std::ffi::OsString>,
)> {
    let mut servers = cfg
        .mcp_servers
        .iter()
        .map(|(name, srv)| {
            (
                "thegn config".to_string(),
                name.clone(),
                thegn_core::mcp::config::launch_argv(srv),
                Some(
                    srv.grants
                        .iter()
                        .map(|g| format!("{}={}", g.kind, g.scope))
                        .collect(),
                ),
                srv.env
                    .get("PATH")
                    .map(|path| std::ffi::OsString::from(path.as_str())),
            )
        })
        .collect::<Vec<_>>();
    for stage in &cfg.pipeline.stages {
        let Ok(agent) =
            thegn_core::agent_task::effective_agent(cfg, &stage.agent, Some(&stage.name))
        else {
            continue;
        };
        if agent.harness != "codex" {
            continue;
        }
        let env = agent.expanded_env();
        let stage_path = env
            .iter()
            .find(|(key, _)| key == "PATH")
            .map(|(_, value)| std::ffi::OsString::from(value.as_str()));
        let codex_home = env
            .iter()
            .find(|(key, _)| key == "CODEX_HOME")
            .map(|(_, value)| value);
        let settings = codex_home
            .filter(|path| std::path::Path::new(path).is_absolute())
            .map(|path| std::path::PathBuf::from(path.as_str()))
            .unwrap_or_else(|| thegn_core::util::home().join(".codex"))
            .join("config.toml");
        let Ok(text) = std::fs::read_to_string(&settings) else {
            continue;
        };
        let Ok(document) = toml::from_str::<toml::Value>(&text) else {
            continue;
        };
        let Some(entries) = document.get("mcp_servers").and_then(toml::Value::as_table) else {
            continue;
        };
        for (name, value) in entries {
            let command = value
                .get("command")
                .and_then(toml::Value::as_str)
                .map(str::to_owned);
            let args = value
                .get("args")
                .and_then(toml::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(toml::Value::as_str)
                .map(str::to_owned);
            let argv = command.into_iter().chain(args).collect::<Vec<_>>();
            let path = value
                .get("env")
                .and_then(|env| env.get("PATH"))
                .and_then(toml::Value::as_str)
                .map(std::ffi::OsString::from)
                .or_else(|| stage_path.clone());
            servers.push((
                format!("pipeline `{}` Codex", stage.name),
                name.clone(),
                argv,
                None,
                path,
            ));
        }
    }
    servers
}

/// Inspect an MCP executable without starting the MCP server. Only a `thegn`
/// binary in the running install prefix receives a bounded version probe.
#[cfg(test)]
fn mcp_binary_status(command: Option<&str>) -> Option<String> {
    mcp_binary_status_in_path(command, None)
}

fn mcp_binary_status_in_path(
    command: Option<&str>,
    launch_path: Option<&std::ffi::OsStr>,
) -> Option<String> {
    let Some(command) = command else {
        return Some("missing (no command configured)".to_string());
    };
    let path = if command.contains('/') || command.contains('\\') {
        std::path::PathBuf::from(command)
    } else {
        let system_path = std::env::var_os("PATH");
        let Some(path) = executable_on_path(command, launch_path.or(system_path.as_deref())) else {
            return Some(format!("missing ({command} is not on PATH)"));
        };
        path
    };
    if !mcp_executable(&path) {
        return Some(format!("missing ({})", path.display()));
    }
    let resolved = std::fs::canonicalize(&path).ok();
    if is_build_tree(&path) || resolved.as_deref().is_some_and(is_build_tree) {
        return Some(format!(
            "inside build tree ({})",
            resolved.as_deref().unwrap_or(&path).display()
        ));
    }
    if path
        .file_name()
        .is_some_and(|name| name == std::ffi::OsStr::new("thegn"))
        && let Some(resolved) = resolved.as_deref()
        && verified_thegn_install(resolved)
    {
        let mut probe = std::process::Command::new(resolved);
        probe.arg("--version");
        let run = doctor_probe(probe);
        if run.success() && run.group == thegn_proc::GroupState::Drained && run.stdout.eof {
            let version = String::from_utf8_lossy(&run.stdout.bytes)
                .split_whitespace()
                .find(|word| word.chars().next().is_some_and(|ch| ch.is_ascii_digit()))
                .map(str::to_owned);
            if let Some(found) = version
                && let Some(message) = older_binary_diagnostic(&found)
            {
                return Some(message);
            }
        }
    }
    None
}

fn older_binary_diagnostic(found: &str) -> Option<String> {
    version_is_older(found, env!("CARGO_PKG_VERSION")).then(|| {
        format!(
            "older than running thegn ({found} < {})",
            env!("CARGO_PKG_VERSION")
        )
    })
}

fn verified_thegn_install(path: &std::path::Path) -> bool {
    let Ok(running) = std::env::current_exe() else {
        return false;
    };
    let Some(candidate_prefix) = crate::completions_health::prefix_of(path) else {
        return false;
    };
    let Some(running_prefix) = std::fs::canonicalize(running)
        .ok()
        .and_then(|exe| crate::completions_health::prefix_of(&exe))
    else {
        return false;
    };
    candidate_prefix == running_prefix
}

fn is_build_tree(path: &std::path::Path) -> bool {
    path.components()
        .any(|part| part.as_os_str() == std::ffi::OsStr::new("target"))
}

fn mcp_executable(path: &std::path::Path) -> bool {
    path.metadata().is_ok_and(|metadata| {
        metadata.is_file() && crate::platform::gate_path::executable_bit(&metadata) != Some(false)
    })
}

fn executable_on_path(command: &str, path: Option<&std::ffi::OsStr>) -> Option<std::path::PathBuf> {
    std::env::split_paths(path?)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(command))
        .find(|candidate| mcp_executable(candidate))
}

/// Compare the numeric and prerelease parts of the SemVer versions thegn
/// prints. Build metadata does not affect precedence.
fn version_is_older(found: &str, running: &str) -> bool {
    fn parse(version: &str) -> Option<(Vec<u64>, Option<Vec<String>>)> {
        let version = version.split('+').next()?;
        let (core, prerelease) = version
            .split_once('-')
            .map_or((version, None), |(core, pre)| (core, Some(pre)));
        let core = core
            .split('.')
            .map(str::parse::<u64>)
            .collect::<std::result::Result<Vec<_>, _>>()
            .ok()?;
        let prerelease = prerelease.map(|pre| pre.split('.').map(str::to_owned).collect());
        Some((core, prerelease))
    }
    fn prerelease_is_older(found: &[String], running: &[String]) -> bool {
        for (found_part, running_part) in found.iter().zip(running) {
            match (found_part.parse::<u64>(), running_part.parse::<u64>()) {
                (Ok(found), Ok(running)) if found != running => return found < running,
                (Ok(_), Err(_)) => return true,
                (Err(_), Ok(_)) => return false,
                (Err(_), Err(_)) if found_part != running_part => {
                    return found_part < running_part;
                }
                _ => {}
            }
        }
        found.len() < running.len()
    }
    let (Some((found_core, found_pre)), Some((running_core, running_pre))) =
        (parse(found), parse(running))
    else {
        return false;
    };
    if found_core != running_core {
        return found_core < running_core;
    }
    match (found_pre, running_pre) {
        (Some(_), None) => true,
        (None, Some(_)) => false,
        (Some(found), Some(running)) => prerelease_is_older(&found, &running),
        (None, None) => false,
    }
}

#[cfg(test)]
mod mcp_binary_status_tests {
    use super::{mcp_binary_status, version_is_older};
    use thegn_core::config::Config;

    #[test]
    fn version_check_detects_older_thegn_builds() {
        assert!(version_is_older("0.1.0-alpha.156", "0.1.0-alpha.159"));
        assert!(version_is_older("0.1.0-alpha.9", "0.1.0-alpha.10"));
        assert!(version_is_older("0.1.0-alpha.159", "0.1.0"));
        assert!(!version_is_older("0.1.0", "0.1.0-alpha.159"));
        assert!(!version_is_older("0.1.0-alpha.159", "0.1.0-alpha.159"));
        assert!(!version_is_older("0.1.invalid", "0.1.0"));
    }

    #[test]
    fn doctor_flags_mcp_binary_paths_inside_build_trees() {
        let tmp = tempfile::tempdir().unwrap();
        let binary = tmp.path().join("repo/target/release/thegn");
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        std::fs::write(&binary, "binary fixture").unwrap();
        crate::platform::make_shim_executable(&binary).unwrap();

        let status = mcp_binary_status(binary.to_str());
        assert!(status.is_some_and(|status| status.contains("inside build tree")));
    }

    #[test]
    fn doctor_flags_missing_mcp_binary_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let binary = tmp.path().join("missing/thegn");

        let status = mcp_binary_status(binary.to_str());
        assert!(status.is_some_and(|status| status.contains("missing")));
    }

    #[test]
    fn doctor_skips_non_executable_path_shadow() {
        let tmp = tempfile::tempdir().unwrap();
        let shadow = tmp.path().join("shadow");
        let installed = tmp.path().join("installed");
        std::fs::create_dir_all(&shadow).unwrap();
        std::fs::create_dir_all(&installed).unwrap();
        std::fs::write(shadow.join("thegn"), "not executable").unwrap();
        std::fs::write(installed.join("thegn"), "installed").unwrap();
        crate::platform::make_shim_executable(&installed.join("thegn")).unwrap();
        let path = std::env::join_paths([shadow, installed.clone()]).unwrap();

        assert_eq!(
            super::executable_on_path("thegn", Some(&path)),
            Some(installed.join("thegn"))
        );
    }

    #[test]
    fn pipeline_codex_mcp_settings_follow_relocated_stage_home() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("codex-home");
        let target = tmp.path().join("repo/target/debug/thegn");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, "fixture").unwrap();
        crate::platform::make_shim_executable(&target).unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[mcp_servers.build]\ncommand = {:?}\n\
                 [mcp_servers.missing]\ncommand = {:?}\n\
                 [mcp_servers.old]\ncommand = \"thegn\"\nargs = [\"mcp\", \"serve\"]\n",
                target.to_string_lossy(),
                tmp.path().join("absent/thegn").to_string_lossy(),
            ),
        )
        .unwrap();
        let cfg: Config = toml::from_str(&format!(
            "[[agents]]\nname = \"codex-agent\"\ncommand = \"codex\"\nenv = {{ CODEX_HOME = {:?} }}\n\
             [[pipeline.stages]]\nname = \"coder\"\nagent = \"codex-agent\"\n",
            home.to_string_lossy(),
        )).unwrap();
        assert!(cfg.mcp_servers.is_empty());

        let reported = super::mcp_servers(&cfg);
        assert_eq!(reported.len(), 3);
        assert!(
            reported
                .iter()
                .all(|(source, _, _, _, _)| source == "pipeline `coder` Codex")
        );
        assert!(reported.iter().any(|(_, name, argv, _, _)| {
            name == "old"
                && argv.iter().map(String::as_str).collect::<Vec<_>>()
                    == vec!["thegn", "mcp", "serve"]
        }));
        let json = super::mcp_servers_json(&cfg);
        assert!(json.as_array().is_some_and(|entries| {
            entries.iter().any(|entry| {
                entry["source"] == "pipeline `coder` Codex"
                    && entry["name"] == "old"
                    && entry["command"] == serde_json::json!(["thegn", "mcp", "serve"])
            }) && entries.iter().any(|entry| {
                entry["name"] == "build"
                    && entry["binary_status"]
                        .as_str()
                        .is_some_and(|status| status.contains("inside build tree"))
            }) && entries.iter().any(|entry| {
                entry["name"] == "missing"
                    && entry["binary_status"]
                        .as_str()
                        .is_some_and(|status| status.contains("missing"))
            })
        }));
        assert!(
            super::mcp_binary_status(Some(target.to_str().unwrap()))
                .is_some_and(|status| status.contains("inside build tree"))
        );
        assert!(
            super::mcp_binary_status(Some(tmp.path().join("absent/thegn").to_str().unwrap()))
                .is_some_and(|status| status.contains("missing"))
        );
        assert!(
            super::older_binary_diagnostic("0.1.0-alpha.156")
                .is_some_and(|status| status.contains("older than running thegn"))
        );
    }

    #[test]
    fn mcp_doctor_redacts_secret_arguments_and_escapes_terminal_controls() {
        let cfg: Config = toml::from_str(
            "[mcp_servers.tracker]\n\
             command = [\"tracker-mcp\", \"--api-key\", \"sentinel-one\", \"--token=sentinel-two\"]\n\
             args = [\"https://bot:sentinel-three@example.invalid/mcp\", \"https://ci:sentinel'password@cache.example.invalid/store\", \"https://cache.example.invalid/store?token=first,sentinel&ok=yes\", \"--verbose\"]\n",
        )
        .unwrap();
        let json = super::mcp_servers_json(&cfg).to_string();
        assert!(!json.contains("sentinel"), "{json}");
        assert!(json.contains("tracker-mcp") && json.contains("--verbose"));
        assert!(json.contains("example.invalid"));
        assert!(json.contains("cache.example.invalid") && json.contains("ok=yes"));

        let servers = super::mcp_servers(&cfg);
        let (source, name, argv, _, _) = &servers[0];
        let line = super::mcp_server_headline(source, name, argv);
        assert!(!line.contains("sentinel"), "{line}");
        assert!(line.contains("tracker-mcp") && line.contains("--verbose"));
        assert!(line.contains("cache.example.invalid") && line.contains("ok=yes"));

        let line = super::mcp_server_headline(
            "pipeline `coder` Codex",
            "evil\u{1b}[2Jname",
            &["tool".to_string(), "arg\r\n\u{1b}]0;title\u{7}".to_string()],
        );
        assert!(!line.chars().any(char::is_control), "{line:?}");
        assert!(line.contains("evil\\u{1b}[2Jname"));
    }

    #[test]
    fn mcp_doctor_sanitizes_binary_status_rows() {
        let mut cfg = Config::default();
        let hostile = thegn_core::mcp::config::McpServerConfig {
            command: vec!["missing\u{1b}[2J\rspoof".to_string()],
            ..Default::default()
        };
        cfg.mcp_servers.insert("hostile".into(), hostile);
        let secret = thegn_core::mcp::config::McpServerConfig {
            command: vec!["TOKEN=sentinel-status-credential".to_string()],
            ..Default::default()
        };
        cfg.mcp_servers.insert("secret".into(), secret);

        let json = super::mcp_servers_json(&cfg);
        let entries = json.as_array().expect("MCP server array");
        let hostile_entry = entries
            .iter()
            .find(|entry| entry["name"] == "hostile")
            .expect("hostile MCP entry");
        let status = hostile_entry["binary_status"]
            .as_str()
            .expect("binary status");
        assert!(status.contains("missing"), "{status}");
        let row = super::mcp_binary_status_line(status);
        assert!(!row.chars().any(char::is_control), "{row:?}");
        assert!(row.contains("missing\\u{1b}[2J\\rspoof"), "{row}");

        let missing_path =
            super::mcp_binary_status_in_path(Some("/tmp/missing\u{1b}[2J/path"), None)
                .expect("missing path status");
        let path_row = super::mcp_binary_status_line(&missing_path);
        assert!(!path_row.chars().any(char::is_control), "{path_row:?}");

        let servers = super::mcp_servers(&cfg);
        let (source, name, argv, _, _) = servers
            .iter()
            .find(|(_, name, _, _, _)| name == "hostile")
            .expect("hostile server");
        let headline = super::mcp_server_headline(source, name, argv);
        assert!(!headline.chars().any(char::is_control), "{headline:?}");
        assert!(headline.contains("missing\\u{1b}[2J\\rspoof"), "{headline}");

        let secret_entry = entries
            .iter()
            .find(|entry| entry["name"] == "secret")
            .expect("secret MCP entry");
        let secret_status = secret_entry["binary_status"]
            .as_str()
            .expect("secret binary status");
        assert!(secret_status.contains("missing"), "{secret_status}");
        assert!(
            !secret_status.contains("sentinel-status-credential"),
            "{secret_status}"
        );
        let secret_row = super::mcp_binary_status_line(secret_status);
        assert!(
            !secret_row.contains("sentinel-status-credential"),
            "{secret_row}"
        );
        assert!(
            !secret_entry["command"]
                .to_string()
                .contains("sentinel-status-credential")
        );
    }

    #[cfg(unix)]
    #[test]
    fn mcp_doctor_never_runs_an_untrusted_thegn_executable() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("invoked");
        let binary = tmp.path().join("thegn");
        std::fs::write(&binary, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        crate::platform::make_shim_executable(&binary).unwrap();

        let cfg: Config = toml::from_str(&format!(
            "[mcp_servers.untrusted]\ncommand = [{:?}]\n",
            binary.to_string_lossy(),
        ))
        .unwrap();
        let report = super::mcp_servers_json(&cfg);
        assert_eq!(report.as_array().map(Vec::len), Some(1));
        assert!(!marker.exists());
    }

    #[cfg(unix)]
    #[test]
    fn mcp_doctor_checks_build_tree_symlink_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("repo/target/release/thegn");
        let link = tmp.path().join("external/thegn");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::fs::write(&target, "fixture").unwrap();
        crate::platform::make_shim_executable(&target).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert!(
            super::mcp_binary_status(link.to_str())
                .is_some_and(|status| status.contains("inside build tree"))
        );
    }
}

/// The label for a registry entry's key origin.
fn lsp_origin(builtin: bool) -> &'static str {
    if builtin { "built-in" } else { "user" }
}

/// One human resolution phrase for a registry entry's command.
fn lsp_resolution_str(r: &thegn_svc::lsp::Resolution) -> String {
    use thegn_svc::lsp::Resolution;
    match r {
        Resolution::Disabled => "disabled (command = \"\")".to_string(),
        Resolution::Ready(cmd) => format!("{cmd} (ready)"),
        Resolution::Missing(cmd) => format!("{cmd} (missing)"),
    }
}

/// Report the LSP registry: every built-in and user-declared server, the
/// extensions it claims, its resolved command or `missing`, and whether it is
/// masked. Existence-only — no server is spawned (launching arbitrary servers
/// from `doctor` would be a surprising side effect). The house rule that every
/// backend seam carries a probe, applied to language servers.
fn lsp_report(cfg: &Config) {
    use thegn_svc::lsp::Registry;
    outln!("LSP servers ([lsp] + [[lsp.servers]])");
    outln!("  enabled       {}", yn(cfg.lsp.enabled));
    outln!(
        "  containment   {}",
        if cfg.lsp.require_containment {
            "required ([lsp] require_containment)"
        } else {
            "best-effort (one warning if the slice is unavailable)"
        }
    );
    if !cfg.lsp.enabled {
        outln!("  note          [lsp] enabled = false — every server below is masked");
    }
    let reg = Registry::build(&cfg.lsp.servers);
    for e in reg.entries() {
        let exts = if e.extensions.is_empty() {
            "(no extensions)".to_string()
        } else {
            e.extensions
                .iter()
                .map(|x| format!(".{x}"))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let res = reg
            .describe(&e.key)
            .map(|r| lsp_resolution_str(&r))
            .unwrap_or_default();
        outln!(
            "  {:<13} {:<8} {exts} → {res}",
            e.key,
            lsp_origin(e.builtin)
        );
    }
    // Trust: a worktree-local `.thegn.*` may not inject a server command (it runs
    // on first use). Such entries are ignored; surface why if one is present.
    if let Ok(cwd) = std::env::current_dir()
        && let Some(notice) = thegn_core::lsp_registry::repo_overlay_lsp_notice(&cwd)
    {
        outln!("  trust         {notice}");
    }
}

fn lsp_json(cfg: &Config) -> serde_json::Value {
    use thegn_svc::lsp::{Registry, Resolution};
    let reg = Registry::build(&cfg.lsp.servers);
    let servers: Vec<serde_json::Value> = reg
        .entries()
        .iter()
        .map(|e| {
            let (state, command) = match reg.describe(&e.key) {
                Some(Resolution::Ready(c)) => ("ready", Some(c)),
                Some(Resolution::Missing(c)) => ("missing", Some(c)),
                Some(Resolution::Disabled) | None => ("disabled", None),
            };
            serde_json::json!({
                "key": e.key,
                "extensions": e.extensions,
                "language_id": e.language_id,
                "builtin": e.builtin,
                "command": command,
                "state": state,
                // Masked when the master switch is off, regardless of resolution.
                "masked": !cfg.lsp.enabled,
            })
        })
        .collect();
    serde_json::json!({
        "enabled": cfg.lsp.enabled,
        "hover": cfg.lsp.hover,
        "require_containment": cfg.lsp.require_containment,
        "servers": servers,
    })
}

fn caps_json(c: &TermCaps) -> serde_json::Value {
    serde_json::json!({
        "color": color_str(c.color),
        "glyphs": unicode_str(c.unicode),
        "undercurl": c.undercurl,
        "mouse": c.mouse,
        "osc52": c.osc52,
        "sync_output": c.sync_output,
    })
}

/// A one-line human verdict: what's full vs degraded.
fn summary(c: &TermCaps) -> String {
    let mut on = Vec::new();
    let mut degraded = Vec::new();
    match c.color {
        ColorDepth::Truecolor => on.push("truecolor"),
        ColorDepth::Ansi256 => degraded.push("256-color"),
        ColorDepth::Ansi16 => degraded.push("16-color"),
        ColorDepth::None => degraded.push("no color"),
    }
    match c.unicode {
        UnicodeLevel::Full | UnicodeLevel::Basic => on.push("Unicode glyphs"),
        UnicodeLevel::Ascii => degraded.push("ASCII glyphs"),
    }
    if c.undercurl {
        on.push("undercurl");
    } else {
        degraded.push("plain underline");
    }
    if !c.mouse {
        degraded.push("no mouse");
    }
    let on = if on.is_empty() {
        "nothing".into()
    } else {
        on.join(", ")
    };
    if degraded.is_empty() {
        format!("full fidelity: {on}")
    } else {
        format!("enabled: {on} | degraded: {}", degraded.join(", "))
    }
}

#[path = "doctor_pins.rs"]
mod pins;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dumbpipe_line_reports_path_or_install_hint() {
        let found = dumbpipe_line(Some("/x/dumbpipe"));
        assert!(found.contains("/x/dumbpipe"), "{found}");
        assert!(!found.contains("NOT READY"), "{found}");

        let missing = dumbpipe_line(None);
        assert!(missing.contains("NOT READY"), "{missing}");
        assert!(missing.contains("dumbpipe:<ticket>"), "{missing}");
        assert!(missing.contains("cargo install dumbpipe"), "{missing}");
    }

    #[test]
    fn log_stale_compares_log_mtime_with_live_writer_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thegn.log");
        let marker = dir.path().join(format!(
            "thegn.log.writer-start.{}.test",
            std::process::id()
        ));

        std::fs::write(&path, b"old log").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        let writer = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&marker)
            .unwrap();
        writer.try_lock().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        assert_eq!(log_stale(&path), Some(true));

        std::thread::sleep(std::time::Duration::from_millis(10));
        std::fs::write(&path, b"current log").unwrap();
        assert_eq!(log_stale(&path), Some(false));

        drop(writer);
        std::fs::remove_file(marker).unwrap();
        assert_eq!(log_stale(&path), None);
    }

    #[test]
    fn offline_diagnostic_does_not_claim_network_mcps_are_skipped() {
        let diagnostic = offline_network_summary();
        assert!(diagnostic.contains("MCPs may still need network"));
        assert!(!diagnostic.contains("skip network MCPs"));
    }

    #[test]
    fn macos_doctor_reports_configured_memory_and_unenforced_matrix_cells() {
        let os = thegn_core::sandbox_backend::HostOs::MacOs;
        let summary = memory_cap_summary(Some("4g"), None, os).expect("configured memory summary");
        let facts = thegn_core::sandbox_cpucap::CapFacts {
            systemd_run: false,
            cgroup_cpu_delegated: false,
            user_manager: false,
            nice: true,
        };
        let row = thegn_core::sandbox_matrix::row(thegn_core::sandbox::Backend::None, os);
        let report = format!(
            "mem cap {summary}\nCPU {}\nmemory {}\npids {}",
            row.ceiling_label(Some(facts)),
            row.memory_label(Some(facts)),
            row.pids.as_str()
        );

        assert!(report.contains("4g/pane memory limit not enforceable for local macOS host panes"));
        assert!(report.contains("CPU soft (nice/QoS)"));
        assert!(report.contains("memory none"));
        assert!(report.contains("pids none"));
    }

    #[test]
    fn named_host_ssh_env_resolves_launch_placement_and_warns_without_tools() {
        let cfg: Config = toml::from_str(
            "[env.builder-env]\nplacement = \"ssh\"\nhost = \"builder\"\n\n\
             [host.builder]\nreach = \"ssh\"\n\n\
             [host.builder.ssh]\nhost = \"build@builder.invalid\"\ntransport = \"ssh\"\n",
        )
        .expect("named-host SSH config parses");
        let placements = ssh_env_placements(&cfg);
        assert_eq!(placements.len(), 1);
        let (name, ssh, mosh) = &placements[0];
        assert_eq!(name, "builder-env");
        assert_eq!(ssh.host, "build@builder.invalid");
        assert!(!mosh);

        let lines = ssh_env_lines(
            name,
            *mosh,
            false,
            false,
            RuntimeProbe::Absent,
            RuntimeProbe::Absent,
            &[],
        );
        assert!(
            lines.join("\n").contains("refusing to start this ssh pane"),
            "{lines:?}"
        );
    }

    #[test]
    fn jump_host_rows_report_ssh_with_a_note() {
        let cfg: Config = toml::from_str(
            "[env.inline]\nplacement = \"ssh\"\n\n\
             [env.inline.ssh]\nhost = \"me@build-host-1\"\njump_host = \"bastion\"\n\n\
             [env.direct]\nplacement = \"ssh\"\n\n\
             [env.direct.ssh]\nhost = \"me@build-host-2\"\n\n\
             [env.named]\nplacement = \"ssh\"\nhost = \"vm\"\n\n\
             [host.vm]\nreach = \"ssh\"\n\n\
             [host.vm.ssh]\nhost = \"me@build-host-1\"\njump_host = \"bastion\"\n",
        )
        .expect("jump-host config parses");
        let rows = ssh_persistence_unverified(&cfg);
        let row = |source: &str, name: &str| {
            rows.as_array()
                .unwrap()
                .iter()
                .find(|row| row["source"] == source && row["name"] == name)
                .unwrap_or_else(|| panic!("no {source} {name} row in {rows}"))
        };
        for (source, name) in [("env", "inline"), ("env", "named"), ("host", "vm")] {
            let row = row(source, name);
            assert_eq!(row["transport"], "ssh", "{row}");
            assert_eq!(
                row["transport_note"],
                thegn_core::placement::JUMP_HOST_SSH_NOTE,
                "{row}"
            );
        }
        let direct = row("env", "direct");
        assert_eq!(direct["transport"], "mosh");
        assert!(direct.get("transport_note").is_none(), "{direct}");
    }

    #[test]
    fn ssh_env_placements_follow_the_launch_target() {
        let cfg: Config = toml::from_str(
            "[env.inherits]\nplacement = \"ssh\"\n\n\
             [env.overlay]\nplacement = \"ssh\"\n\n\
             [env.overlay.ssh]\njump_host = \"bastion\"\n\n\
             [env.overlay.sandbox.remote]\nhost = \"me@build-host-2\"\n",
        )
        .expect("inherited-target config parses");
        let dir = tempfile::tempdir().unwrap();
        let target = |loc| LaunchTarget {
            repo_root: dir.path().to_path_buf(),
            worktree: dir.path().to_path_buf(),
            loc,
        };
        let noted = |ssh: &thegn_core::placement::SshPlacement, mosh: bool| {
            assert!(!mosh);
            assert_eq!(ssh.jump_host.as_deref(), Some("bastion"));
            assert_eq!(
                ssh.pane_transport_note(),
                Some(thegn_core::placement::JUMP_HOST_SSH_NOTE)
            );
        };

        // A destination that only `[env.*.sandbox.remote]` supplies.
        let local = target(thegn_core::remote::GitLoc::Local(dir.path().to_path_buf()));
        let found = ssh_env_placements_at(&cfg, &local);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, "overlay");
        assert_eq!(found[0].1.host, "me@build-host-2");
        noted(&found[0].1, found[0].2);

        // A destination and jump host inherited from the worktree.
        let mut ssh = thegn_core::remote::SshTarget::plain("me@build-host-1".into(), 22, false);
        ssh.jump_host = Some("bastion".into());
        let remote = target(thegn_core::remote::GitLoc::Remote {
            ssh,
            path: "/srv/repo/dev".into(),
        });
        let found = ssh_env_placements_at(&cfg, &remote);
        let inherits = found
            .iter()
            .find(|(name, ..)| name == "inherits")
            .expect("inherited env is listed");
        assert_eq!(inherits.1.host, "me@build-host-1");
        noted(&inherits.1, inherits.2);
    }

    #[test]
    fn builder_status_row_reports_reachability_heartbeat_headroom_and_image() {
        let row = thegn_core::host_db::HostRow {
            id: thegn_core::host::HostId::named("build-host-1"),
            name: "build-host-1".into(),
            reach_kind: "ssh".into(),
            state: thegn_core::host_machine::HostState::ImageReady,
            caps: None,
            arch: None,
            install_consent: None,
            heartbeat: Some(90),
            active_step: None,
            last_probe: Some(95),
            last_used: None,
            updated_at: 95,
            headroom: Some(thegn_core::host_probe::Headroom {
                cpus: 8,
                mem_total_kb: 16 * 1024 * 1024,
                mem_available_kb: 8 * 1024 * 1024,
                load1_milli: 1250,
                load1_available: true,
                disk_free_bytes: 10 * 1024 * 1024 * 1024,
                disk_free_available: true,
                containers_running: 2,
            }),
            last_headroom: Some(95),
        };

        let status = builder_status_row(
            "build-host-1",
            "host:build-host-1",
            Some("thegn-sandbox:latest".into()),
            Some(true),
            Some(&row),
            100,
        );

        assert_eq!(status["reachable"], true);
        assert_eq!(status["heartbeat_age_secs"], 10);
        assert_eq!(status["heartbeat"], "10s ago");
        assert_eq!(status["headroom_age_secs"], 5);
        assert_eq!(status["probe_age_secs"], 5);
        assert!(status["headroom"].as_str().unwrap().contains("8 cpu"));
        assert_eq!(status["host_id"], "host:build-host-1");
        assert_eq!(status["effective_image"], "thegn-sandbox:latest");
        assert_eq!(status["saved_checkpoint"], "image_ready");
    }

    #[test]
    fn builder_status_without_probe_or_state_reports_unknowns() {
        let status = builder_status_row(
            "build-host-1",
            "host:build-host-1",
            Some("thegn-sandbox:latest".into()),
            None,
            None,
            100,
        );

        assert!(status["reachable"].is_null());
        assert!(status["heartbeat"].is_null());
        assert!(status["headroom"].is_null());
        assert!(status["saved_checkpoint"].is_null());
        assert!(status["probe_age_secs"].is_null());
    }

    #[test]
    fn builder_status_rows_join_host_config_with_ssh_reachability() {
        let cfg: Config = toml::from_str(
            "[host.build-host-1]\nreach = \"ssh\"\n\
             [host.build-host-1.ssh]\nhost = \"build@builder.invalid\"\n",
        )
        .expect("SSH builder host config parses");
        let persistence = serde_json::json!([{
            "source": "host",
            "name": "build-host-1",
            "reachable": true,
        }]);

        let rows = builder_status_rows(&cfg, None, &persistence, 100);

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["name"], "build-host-1");
        assert_eq!(rows[0]["reachable"], true);
        assert!(rows[0]["heartbeat"].is_null());
        assert_eq!(rows[0]["saved_checkpoint"], serde_json::Value::Null);
    }

    /// `doctor` bypasses the per-process integrity memo and reports in-place
    /// page corruption instead of reading a damaged database (THE-4144).
    #[test]
    fn doctor_db_reports_in_place_corruption() {
        use std::io::{Seek, SeekFrom, Write};

        let _state = thegn_core::testenv::IsolatedState::new();
        let path = thegn_core::db::state_db_path();
        drop(Db::open_at(&path).unwrap());
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE corruption_probe (payload BLOB); \
             INSERT INTO corruption_probe VALUES (zeroblob(20000)); \
             PRAGMA wal_checkpoint(TRUNCATE); \
             PRAGMA journal_mode=DELETE;",
        )
        .unwrap();
        let page_size: i64 = conn
            .query_row("PRAGMA page_size", [], |row| row.get(0))
            .unwrap();
        let root_page: i64 = conn
            .query_row(
                "SELECT rootpage FROM sqlite_schema WHERE name = 'corruption_probe'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        drop(conn);
        let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start((page_size * (root_page - 1)) as u64))
            .unwrap();
        file.write_all(&[0; 100]).unwrap();
        drop(file);

        match doctor_db() {
            DoctorDb::Unavailable(reason) => {
                assert!(reason.contains("corrupt"), "unexpected reason: {reason}");
            }
            other => panic!("corrupt database was accepted: {}", other.describe()),
        }
    }

    #[test]
    fn builder_status_uses_cloud_binding_identity_and_sandbox_image_fallback() {
        use thegn_core::store::HostStore as _;

        let _state = thegn_core::testenv::IsolatedState::new();
        let cfg: Config = toml::from_str(
            "[host.build-host-1]\nreach = \"cloud\"\n\n\
             [host.build-host-1.cloud]\nprovider = \"sprites\"\ntemplate = \"base\"\n\n\
             [sandbox]\nimage = \"registry.example/build-base:v3\"\n",
        )
        .expect("cloud builder config parses");
        let binding = cfg.host_binding("build-host-1").expect("cloud binding");
        let db = Db::open().expect("create isolated db");
        db.host_checkpoint(
            &binding.id,
            "build-host-1",
            "cloud",
            &thegn_core::host_machine::HostState::Ready,
            None,
            90,
        )
        .expect("save cloud host checkpoint");
        let persistence = serde_json::json!([{
            "source": "host",
            "name": "build-host-1",
            "reachable": true,
        }]);

        let rows = builder_status_rows(&cfg, Some(&db), &persistence, 100);

        assert_eq!(rows[0]["host_id"], "cloud:sprites/base");
        assert_eq!(rows[0]["reachable"], true);
        assert_eq!(rows[0]["effective_image"], "registry.example/build-base:v3");
        assert_eq!(rows[0]["saved_checkpoint"], "ready");
    }

    #[test]
    fn builder_status_headroom_projection_preserves_load_availability_and_age() {
        let mut row = thegn_core::host_db::HostRow {
            id: thegn_core::host::HostId::named("build-host-1"),
            name: "build-host-1".into(),
            reach_kind: "ssh".into(),
            state: thegn_core::host_machine::HostState::Ready,
            caps: None,
            arch: None,
            install_consent: None,
            heartbeat: None,
            active_step: None,
            last_probe: None,
            last_used: None,
            updated_at: 100,
            headroom: Some(thegn_core::host_probe::Headroom {
                cpus: 4,
                mem_total_kb: 8 * 1024 * 1024,
                mem_available_kb: 4 * 1024 * 1024,
                load1_milli: 0,
                load1_available: false,
                disk_free_bytes: 0,
                disk_free_available: false,
                containers_running: 0,
            }),
            last_headroom: Some(95),
        };

        let mut saved = row.clone();
        let unavailable_load = builder_status_row(
            "build-host-1",
            "host:build-host-1",
            Some("debian:stable".into()),
            None,
            Some(&saved),
            100,
        );
        assert!(
            unavailable_load["headroom"]
                .as_str()
                .unwrap()
                .contains("load unavailable")
        );
        assert_eq!(unavailable_load["headroom_age_secs"], 5);

        row.headroom
            .as_mut()
            .expect("sample exists")
            .load1_available = true;
        saved = row;
        let measured_zero = builder_status_row(
            "build-host-1",
            "host:build-host-1",
            Some("debian:stable".into()),
            None,
            Some(&saved),
            100,
        );
        assert!(
            measured_zero["headroom"]
                .as_str()
                .unwrap()
                .contains("load 0.0")
        );
    }

    #[test]
    fn doctor_image_text_escapes_terminal_control_characters() {
        assert_eq!(
            escape_terminal_controls("image\u{1b}[31m"),
            "image\\u{1b}[31m"
        );
    }

    #[test]
    fn ssh_env_lines_unreachable_stops_after_one_line() {
        let lines = ssh_env_lines(
            "box",
            true,
            false,
            false,
            RuntimeProbe::Unreachable,
            RuntimeProbe::Unreachable,
            &[],
        );
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[1].contains("reachable   NO"), "{lines:?}");
    }

    #[test]
    fn unreachable_target_names_the_hop_that_failed() {
        use thegn_core::placement::{SshPlacement, TransportKind};

        let mut ssh =
            SshPlacement::plain("build@127.0.0.1".into(), 60022, false, TransportKind::Ssh);
        let direct = Placement::Ssh(ssh.clone());
        ssh.jump_host = Some("me@example-host".into());
        let jumped = Placement::Ssh(ssh);
        let mut asked = Vec::new();
        let mut probe = |placement: &Placement, reachable: bool, answer: Option<bool>| {
            with_jump_host_answer(
                serde_json::json!({ "reachable": reachable }),
                placement,
                &mut |jump: &SshPlacement| {
                    asked.push(jump.host.clone());
                    answer
                },
            )
        };

        let vm_down = probe(&jumped, false, Some(true));
        let jump_down = probe(&jumped, false, Some(false));
        let no_client = probe(&jumped, false, None);
        let healthy = probe(&jumped, true, Some(true));
        let no_jump = probe(&direct, false, Some(true));
        assert_eq!(asked, ["me@example-host"; 3]);

        assert_eq!(vm_down["jump_host_reachable"], true);
        assert_eq!(jump_down["jump_host_reachable"], false);
        let vm_line = failed_hop_line(&vm_down).expect("VM down line");
        let jump_line = failed_hop_line(&jump_down).expect("jump host down line");
        assert!(vm_line.starts_with("jump host reachable, target not reachable"));
        assert!(jump_line.starts_with("jump host not reachable"));
        for row in [no_client, healthy, no_jump] {
            assert_eq!(failed_hop_line(&row), None, "{row}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn ssh_job_doctor_probes_each_inline_runner_and_reports_unreachable_builder() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let fake_ssh = dir.path().join("ssh");
        std::fs::write(&fake_ssh, "#!/bin/sh\nexit 255\n").unwrap();
        let mut permissions = std::fs::metadata(&fake_ssh).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_ssh, permissions).unwrap();

        let mut cfg = Config::default();
        for (name, host) in [("builder-a", "build-host-1"), ("builder-b", "example-host")] {
            let mut env = thegn_core::config::EnvConfig {
                placement: thegn_core::config::PlacementMode::Ssh,
                ..Default::default()
            };
            env.ssh.host = host.into();
            cfg.env.insert(name.into(), env);
        }

        let lines = ssh_job_runner_lines_with(&cfg, |spec| {
            thegn_svc::ssh_job::SshSelectedRunner::new(spec.clone())
                .unwrap()
                .with_programs(fake_ssh.display().to_string(), "git")
                .check()
                .line(&spec.env, &spec.target.host, spec.max_heavy)
        });
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains("ssh runner builder-a (build-host-1): unreachable"));
        assert!(lines[1].contains("ssh runner builder-b (example-host): unreachable"));
    }

    #[test]
    fn ssh_env_lines_configured_none_backend_suppresses_runtime_recommendation() {
        let lines = ssh_env_lines(
            "box",
            true,
            false,
            true,
            RuntimeProbe::Present,
            RuntimeProbe::Absent,
            &[
                ("podman", RuntimeProbe::Absent),
                ("docker", RuntimeProbe::Absent),
            ],
        );
        let text = lines.join("\n");
        assert!(text.contains("reachable   yes"), "{text}");
        assert!(text.contains("mosh-server absent"), "{text}");
        assert!(text.contains("dtach       present"), "{text}");
        assert!(!text.contains("no container runtime found"), "{text}");
    }

    #[test]
    fn ssh_env_lines_warn_when_remote_has_no_pane_persistence() {
        let lines = ssh_env_lines(
            "box",
            true,
            false,
            false,
            RuntimeProbe::Absent,
            RuntimeProbe::Absent,
            &[],
        );
        let text = lines.join("\n");
        assert!(text.contains("mosh-server absent"), "{text}");
        assert!(text.contains("dtach       absent"), "{text}");
        assert!(text.contains("refusing to start this ssh pane"), "{text}");
        assert!(
            text.contains(
                "install dtach on the remote host and ensure it is on the non-interactive SSH PATH"
            ),
            "{text}"
        );
        assert!(
            text.contains("or install the local mosh client and remote mosh-server"),
            "{text}"
        );

        let plain_ssh_with_mosh_server = ssh_env_lines(
            "box",
            false,
            false,
            false,
            RuntimeProbe::Absent,
            RuntimeProbe::Present,
            &[],
        );
        assert!(
            plain_ssh_with_mosh_server
                .join("\n")
                .contains("refusing to start this ssh pane"),
            "{plain_ssh_with_mosh_server:?}"
        );
        assert!(
            plain_ssh_with_mosh_server.join("\n").contains(
                "install dtach on the remote host and ensure it is on the non-interactive SSH PATH"
            ),
            "{plain_ssh_with_mosh_server:?}"
        );

        let mosh_transport_with_server = ssh_env_lines(
            "box",
            true,
            true,
            false,
            RuntimeProbe::Absent,
            RuntimeProbe::Present,
            &[],
        );
        assert!(
            !mosh_transport_with_server
                .join("\n")
                .contains("refusing to start this ssh pane"),
            "{mosh_transport_with_server:?}"
        );
    }

    #[test]
    fn ssh_env_lines_with_runtime_or_none_backend_has_no_hint() {
        let ok = ssh_env_lines(
            "box",
            true,
            false,
            true,
            RuntimeProbe::Present,
            RuntimeProbe::Absent,
            &[("podman", RuntimeProbe::Present)],
        );
        assert!(!ok.join("\n").contains("no container runtime"));
        assert!(ok.join("\n").contains("mosh-server absent"));
        let none = ssh_env_lines(
            "box",
            true,
            true,
            true,
            RuntimeProbe::Present,
            RuntimeProbe::Absent,
            &[],
        );
        assert!(!none.join("\n").contains("no container runtime"));
    }
    use thegn_core::notification::{Notification, NotificationKind};

    #[test]
    fn doctor_runtime_status_uses_kvm_accessible() {
        let status = oci_runtime_status_with("krun", &|_| true, &|| false);
        assert!(status.contains("unavailable"), "{status}");
        assert!(status.contains("/dev/kvm"), "{status}");

        let status = oci_runtime_status_with("krun", &|_| true, &|| true);
        assert_eq!(status, " (available)");
    }

    #[test]
    fn db_space_suffix_names_the_next_step() {
        use thegn_core::{AutoVacuum, MaintenanceStep};
        const MIB: u64 = 1024 * 1024;
        assert_eq!(
            db_space_suffix(MaintenanceStep::Nothing, AutoVacuum::Incremental),
            "; auto-maintained"
        );
        assert_eq!(
            db_space_suffix(
                MaintenanceStep::Incremental { pages: 2048 },
                AutoVacuum::Incremental
            ),
            "; auto-maintained"
        );
        assert_eq!(
            db_space_suffix(MaintenanceStep::Convert, AutoVacuum::None),
            "; converts automatically at the next idle pass"
        );
        assert_eq!(
            db_space_suffix(
                MaintenanceStep::TooLargeForAuto {
                    live_bytes: 300 * MIB,
                    free_bytes: MIB,
                },
                AutoVacuum::None
            ),
            "; run 'thegn db vacuum'"
        );
        assert_eq!(
            db_space_suffix(
                MaintenanceStep::LowDisk {
                    need_bytes: 464 * MIB,
                    free_bytes: 10 * MIB,
                },
                AutoVacuum::None
            ),
            "; needs 464 MB free to compact"
        );
        assert_eq!(
            db_space_suffix(MaintenanceStep::Nothing, AutoVacuum::None),
            ""
        );
    }

    #[test]
    fn sprites_report_lines_cover_bridge_ledger_memory_and_hold() {
        use thegn_core::config::EnvProviderConfig;
        let mut pc = EnvProviderConfig {
            provider: "sprites".into(),
            ..Default::default()
        };
        let lines = sprites_report_lines(&pc, false, (3, 1));
        assert!(lines[0].contains("`just bridge`"), "{lines:?}");
        assert_eq!(lines[1], "ownership ledger: 3 recorded, 1 creating");
        assert_eq!(lines[2], "memory limit: platform default");
        assert!(lines[3].contains("up to 4h"), "{lines:?}");
        pc.min_ram_gb = 4;
        pc.max_lifetime_secs = 7200;
        let lines = sprites_report_lines(&pc, true, (0, 0));
        assert_eq!(lines[0], "bridge binary: present");
        assert_eq!(lines[2], "memory limit: 4096 MiB");
        assert!(lines[3].contains("up to 2h"), "{lines:?}");
    }

    #[test]
    fn sprites_doctor_json_keys_only_for_sprites_envs() {
        use thegn_core::config::{EnvConfig, EnvProviderConfig};
        let _state = crate::testenv::IsolatedState::with_env_unset(&[], &["SPRITES_TOKEN"]);
        let mut cfg = Config::default();
        cfg.env.insert(
            "sprites".into(),
            EnvConfig {
                provider: EnvProviderConfig {
                    provider: "sprites".into(),
                    min_ram_gb: 2,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        cfg.env.insert(
            "vps".into(),
            EnvConfig {
                provider: EnvProviderConfig {
                    provider: "hetzner".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let v = provider_cache_json(&cfg);
        assert_eq!(v["sprites"]["sprites_memory_limit_mb"], 2048);
        assert_eq!(v["sprites"]["sprites_hold_ceiling_secs"], 4 * 3600);
        assert_eq!(v["sprites"]["sprites_api_version"], 1);
        assert_eq!(v["sprites"]["sprites_api_reachability"], "token unresolved");
        assert!(v["sprites"]["sprites_ledger"]["recorded"].is_u64());
        assert!(v["vps"].get("sprites_ledger").is_none());
        assert!(v["vps"].get("sprites_hold_ceiling_secs").is_none());
    }

    #[test]
    fn sprites_doctor_probes_the_selected_version_without_exposing_the_token() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};
        use thegn_core::config::{EnvConfig, EnvProviderConfig};

        let _state =
            crate::testenv::IsolatedState::with_env(&[("SPRITES_TOKEN", "secret-test-token")]);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let observed = Arc::new(Mutex::new(None));
        let server_observed = Arc::clone(&observed);
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or_default() == 0 || line.trim().is_empty() {
                    break;
                }
                if line
                    .to_ascii_lowercase()
                    .starts_with("sprites-api-version:")
                {
                    *server_observed.lock().unwrap() = Some(line.trim().to_string());
                }
            }
            let body = r#"{"sprites":[],"has_more":false,"next_continuation_token":null}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let mut cfg = Config::default();
        cfg.env.insert(
            "sprites".into(),
            EnvConfig {
                provider: EnvProviderConfig {
                    provider: "sprites".into(),
                    api_base: format!("http://{address}/v1"),
                    api_key_env: "SPRITES_TOKEN".into(),
                    api_version: Some(2),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let report = provider_cache_json(&cfg);
        assert_eq!(report["sprites"]["sprites_api_version"], 2);
        assert_eq!(report["sprites"]["sprites_api_reachability"], "reachable");
        assert_eq!(
            observed.lock().unwrap().as_deref(),
            Some("sprites-api-version: 2026-12-01")
        );
        assert!(!report.to_string().contains("secret-test-token"));
    }

    #[test]
    fn sprite_cli_required_only_for_sprites_pinned_to_cli_exec() {
        use thegn_core::config::{EnvProviderConfig, ProviderExecMode};
        let pc = |provider: &str, exec: ProviderExecMode| EnvProviderConfig {
            provider: provider.into(),
            exec,
            ..Default::default()
        };
        assert!(sprite_cli_required(&pc("sprites", ProviderExecMode::Cli)));
        assert!(sprite_cli_required(&pc(" sprites ", ProviderExecMode::Cli)));
        assert!(!sprite_cli_required(&pc("sprites", ProviderExecMode::Auto)));
        assert!(!sprite_cli_required(&pc("sprites", ProviderExecMode::Api)));
        assert!(!sprite_cli_required(&pc("daytona", ProviderExecMode::Cli)));
        assert!(!sprite_cli_required(&pc("fly", ProviderExecMode::Cli)));
        // The default exec mode (`auto`) never demands the vendor CLI.
        assert!(!sprite_cli_required(&EnvProviderConfig {
            provider: "sprites".into(),
            ..Default::default()
        }));
    }

    #[test]
    fn ignored_cli_bridge_flags_only_non_cli_sprites_with_a_bridge_set() {
        use thegn_core::config::{EnvProviderConfig, ProviderExecMode};
        let cli = vec!["sprite".to_string(), "exec".into(), "{id}".into()];
        let pc = |provider: &str, exec: ProviderExecMode, exec_cmd: bool, interactive: bool| {
            EnvProviderConfig {
                provider: provider.into(),
                exec,
                exec_command: if exec_cmd { cli.clone() } else { Vec::new() },
                interactive_command: if interactive { cli.clone() } else { Vec::new() },
                ..Default::default()
            }
        };
        // Flagged: sprites on auto/api with either bridge key set.
        for exec in [ProviderExecMode::Auto, ProviderExecMode::Api] {
            assert!(ignored_cli_bridge(&pc("sprites", exec, true, false)).is_some());
            assert!(ignored_cli_bridge(&pc("sprites", exec, false, true)).is_some());
            assert!(ignored_cli_bridge(&pc(" sprites ", exec, true, true)).is_some());
            // Nothing set → nothing to warn about.
            assert!(ignored_cli_bridge(&pc("sprites", exec, false, false)).is_none());
        }
        // `exec = "cli"` actually uses the keys.
        assert!(ignored_cli_bridge(&pc("sprites", ProviderExecMode::Cli, true, true)).is_none());
        // Other kinds: exec_command wins, never ignored.
        for kind in ["hetzner", "daytona", "fly", "machine0", ""] {
            assert!(
                ignored_cli_bridge(&pc(kind, ProviderExecMode::Auto, true, true)).is_none(),
                "{kind}"
            );
        }
        let msg = ignored_cli_bridge(&pc("sprites", ProviderExecMode::Auto, true, false)).unwrap();
        assert!(
            msg.contains("set but ignored") && msg.contains("exec = \"cli\""),
            "{msg}"
        );
    }

    fn vercel_pc(token_ref: &str) -> thegn_core::config::EnvProviderConfig {
        thegn_core::config::EnvProviderConfig {
            provider: "vercel".into(),
            api_key_env: token_ref.into(),
            team_id: "team_abc".into(),
            ..Default::default()
        }
    }

    #[test]
    fn vercel_report_lines_cover_ids_token_warnings_and_ledger() {
        let mut pc = vercel_pc("env:THEGN_TEST_DOCTOR_VERCEL_ABSENT");
        pc.host_cache = true;
        pc.connect = thegn_core::config::ProviderConnect::Ssh;
        let lines = vercel_report_lines(&pc, false, 2, 1).join("\n");
        assert!(
            lines.contains("team_id set: yes · project_id set: no"),
            "{lines}"
        );
        assert!(lines.contains("token ref resolves: no"), "{lines}");
        assert!(
            lines.contains("host_cache is set but ignored for vercel"),
            "{lines}"
        );
        assert!(
            lines.contains("connect = \"ssh\" is set but ignored for vercel"),
            "{lines}"
        );
        assert!(
            lines.contains("2 expired") && lines.contains("1 orphan"),
            "{lines}"
        );
        let clean = vercel_report_lines(&vercel_pc(""), true, 0, 0).join("\n");
        assert!(clean.contains("token ref resolves: yes") && !clean.contains("warning"));
    }

    /// Perf regression: the provider-cache report re-read the whole VPS ledger
    /// from disk for every sprites/vercel env, though it is the same ledger,
    /// and re-scanned it for the provider-wide counts on every env.
    #[test]
    fn provider_cache_json_reads_the_vps_ledger_once_for_all_envs() {
        let _state = crate::testenv::IsolatedState::new();
        let mut cfg = Config::default();
        for name in ["vc-a", "vc-b", "vc-c"] {
            let env = thegn_core::config::EnvConfig {
                provider: vercel_pc("env:THEGN_TEST_DOCTOR_VERCEL_LEDGER_TOKEN"),
                ..Default::default()
            };
            cfg.env.insert(name.into(), env);
        }
        for name in ["sp-a", "sp-b"] {
            let env = thegn_core::config::EnvConfig {
                provider: thegn_core::config::EnvProviderConfig {
                    provider: "sprites".into(),
                    ..Default::default()
                },
                ..Default::default()
            };
            cfg.env.insert(name.into(), env);
        }
        let mut reads = 0;
        let v = provider_cache_json_from(&cfg, None, &mut || {
            reads += 1;
            use thegn_svc::vps::registry::VpsRecord;
            let rec = |provider: &str, state: &str| VpsRecord {
                name: "n".into(),
                provider: provider.into(),
                state: state.into(),
                instance_id: String::new(),
                ip: String::new(),
                created_at: 0,
                intent_id: None,
                owner: String::new(),
                account: String::new(),
                worktree: String::new(),
            };
            vec![
                rec("vercel", "expired"),
                rec("vercel", "creating"),
                rec("sprites", "ready"),
                rec("sprites", "creating"),
            ]
        });
        assert_eq!(reads, 1, "one ledger read serves every provider env");
        for name in ["vc-a", "vc-b", "vc-c"] {
            assert_eq!(v[name]["vercel"]["expired"], 1);
            assert_eq!(v[name]["vercel"]["orphans"], 1);
        }
        for name in ["sp-a", "sp-b"] {
            assert_eq!(v[name]["sprites_ledger"]["recorded"], 2);
            assert_eq!(v[name]["sprites_ledger"]["creating"], 1);
        }

        // No ledger-backed provider configured: the ledger is never read.
        let mut reads = 0;
        let empty = provider_cache_json_from(&Config::default(), None, &mut || {
            reads += 1;
            Vec::new()
        });
        assert_eq!(empty, serde_json::json!({}));
        assert_eq!(reads, 0);
    }

    #[test]
    fn provider_cache_url_credentials_never_reach_doctor_output() {
        let _state = crate::testenv::IsolatedState::new();
        let urls = [
            (
                "userinfo",
                "https://ci:sentinel'password@cache.example.invalid/store",
            ),
            (
                "query",
                "https://cache.example.invalid/store?token=first,sentinel&ok=yes",
            ),
            ("apostrophe", "https://cache.example.invalid/store's"),
        ];
        let mut cfg = Config::default();
        for (name, url) in urls {
            let mut env = thegn_core::config::EnvConfig::default();
            env.provider.provider = "hetzner".into();
            env.provider.binary_cache_url = url.into();
            cfg.env.insert(name.into(), env);
        }
        let json = provider_cache_json_with(&cfg, None);
        let json_text = json.to_string();
        assert!(!json_text.contains("sentinel"), "{json_text}");
        let userinfo = json["userinfo"]["binary_cache_url"]
            .as_str()
            .expect("userinfo cache URL");
        assert_eq!(
            userinfo,
            "https://***redacted***@cache.example.invalid/store"
        );
        assert_eq!(binary_cache_url_display(urls[0].1), userinfo);
        let query = json["query"]["binary_cache_url"]
            .as_str()
            .expect("query cache URL");
        assert_eq!(
            query,
            "https://cache.example.invalid/store?token=***redacted***&ok=yes"
        );
        let query_text = binary_cache_url_display(urls[1].1);
        assert_eq!(query_text, query);
        assert!(!query_text.contains("first"));
        assert!(!query_text.contains(",sentinel"));
        assert_eq!(
            json["apostrophe"]["binary_cache_url"],
            "https://cache.example.invalid/store's"
        );
        assert_eq!(
            binary_cache_url_display(" https://cache.example.invalid/store "),
            "https://cache.example.invalid/store"
        );
        assert!(
            !binary_cache_url_display("https://cache.example.invalid/\u{1b}[2J")
                .chars()
                .any(char::is_control)
        );
    }

    #[test]
    fn vercel_json_reports_unresolved_then_resolved_token() {
        let _state = crate::testenv::IsolatedState::new();
        let mut cfg = Config::default();
        let env = thegn_core::config::EnvConfig {
            provider: vercel_pc("env:THEGN_TEST_DOCTOR_VERCEL_TOKEN"),
            ..Default::default()
        };
        cfg.env.insert("vc".into(), env);
        let v = provider_cache_json_with(&cfg, None);
        assert_eq!(v["vc"]["vercel"]["team_id_set"], true);
        assert_eq!(v["vc"]["vercel"]["project_id_set"], false);
        assert_eq!(v["vc"]["vercel"]["token_resolves"], false);
        assert_eq!(v["vc"]["vercel"]["expired"], 0);
        assert_eq!(v["vc"]["vercel"]["orphans"], 0);
        // SAFETY: test-only env mutation under IsolatedState.
        unsafe { std::env::set_var("THEGN_TEST_DOCTOR_VERCEL_TOKEN", "x") };
        // Different ref string so the 60s presence memo cannot mask the change.
        let env = thegn_core::config::EnvConfig {
            provider: vercel_pc("env:THEGN_TEST_DOCTOR_VERCEL_TOKEN2"),
            ..Default::default()
        };
        // SAFETY: as above.
        unsafe { std::env::set_var("THEGN_TEST_DOCTOR_VERCEL_TOKEN2", "x") };
        cfg.env.insert("vc".into(), env);
        let v = provider_cache_json_with(&cfg, None);
        assert_eq!(v["vc"]["vercel"]["token_resolves"], true);
        assert!(!v.to_string().contains("\"x\""));
        // SAFETY: as above.
        unsafe {
            std::env::remove_var("THEGN_TEST_DOCTOR_VERCEL_TOKEN");
            std::env::remove_var("THEGN_TEST_DOCTOR_VERCEL_TOKEN2");
        }
    }

    #[test]
    fn vercel_ledger_counts_only_vercel_expired_and_creating() {
        use thegn_svc::vps::registry::VpsRecord;
        let rec = |provider: &str, state: &str| VpsRecord {
            name: "n".into(),
            provider: provider.into(),
            state: state.into(),
            instance_id: String::new(),
            ip: String::new(),
            created_at: 0,
            intent_id: None,
            owner: String::new(),
            account: String::new(),
            worktree: String::new(),
        };
        let rows = [
            rec("vercel", "expired"),
            rec("vercel", "creating"),
            rec("vercel", "ready"),
            rec("hetzner", "expired"),
        ];
        assert_eq!(vercel_ledger_counts(&rows), (1, 1));
    }

    fn row(kind: NotificationKind, source: &str, msg: &str, created: i64) -> Notification {
        Notification {
            id: 0,
            kind,
            source_ref: source.into(),
            message: msg.into(),
            created_at_ms: created,
            read: false,
            worktree_path: String::new(),
        }
    }

    #[test]
    fn reaper_holds_empty_prints_none_recorded() {
        assert!(reaper_holds_from(&[], 1_000).is_empty());
        let lines = reaper_hold_lines(&[]);
        assert_eq!(lines[0], "Provider reaper holds (last 7 days)");
        assert_eq!(lines[1], "  none recorded");
        assert_eq!(reaper_holds_json(&[]), serde_json::json!([]));
    }

    #[test]
    fn reaper_holds_lists_two_kinds_and_filters_old_and_unrelated_rows() {
        let now = 10_000_000;
        let rows = vec![
            row(
                NotificationKind::ResourceAlert,
                "reaper-kept:fly:00aa",
                "fly kept 2",
                now - 120,
            ),
            row(
                NotificationKind::ResourceAlert,
                "reaper-kept:sprite:00bb",
                "sprite kept 1",
                now - 7200,
            ),
            row(
                NotificationKind::ResourceAlert,
                "reaper-kept:fly:00cc",
                "too old",
                now - 8 * 86_400,
            ),
            row(
                NotificationKind::ResourceAlert,
                "cpu:high",
                "not a reaper row",
                now - 5,
            ),
            row(
                NotificationKind::Mentioned,
                "reaper-kept:fly:00dd",
                "wrong kind",
                now - 5,
            ),
        ];
        let holds = reaper_holds_from(&rows, now);
        let expect: Vec<ReaperHold> = vec![
            ("fly".into(), 120, "fly kept 2".into()),
            ("sprite".into(), 7200, "sprite kept 1".into()),
        ];
        assert_eq!(holds, expect);
        let lines = reaper_hold_lines(&holds);
        assert_eq!(lines.len(), 3);
        assert!(
            lines[1].contains("fly")
                && lines[1].contains("2m ago")
                && lines[1].contains("fly kept 2")
        );
        assert!(lines[2].contains("sprite") && lines[2].contains("2h ago"));
        assert_eq!(reaper_holds_json(&holds)[1]["kind"], "sprite");
    }

    #[test]
    fn reaper_hold_text_and_json_are_terminal_safe_and_json_keeps_values() {
        let holds: Vec<ReaperHold> = vec![(
            "fly\u{9b}\u{202e}".into(),
            60,
            "kept \u{1b}]0;owned\u{7}box-1\u{1b}[2J\tand\nbox-2\u{9b}\u{2066}".into(),
        )];
        let lines = reaper_hold_lines(&holds);
        assert!(
            lines[1]
                .chars()
                .all(|ch| !thegn_core::terminal_text::is_terminal_sensitive(ch)),
            "terminal-sensitive characters reached text output: {:?}",
            lines[1]
        );
        assert!(lines[1].contains("box-1") && lines[1].contains("box-2"));

        let rows = reaper_holds_json(&holds);
        let raw_json = serde_json::to_string(&rows).expect("serialize JSON fixture");
        let safe_json = thegn_core::pipeline_report::json_terminal_safe(&raw_json);
        assert!(
            safe_json
                .chars()
                .all(|ch| { !thegn_core::terminal_text::is_terminal_sensitive(ch) })
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&safe_json).expect("parse safe JSON"),
            rows,
            "JSON escaping must preserve decoded field values"
        );
    }

    #[test]
    fn control_master_probe_is_bounded_and_reports_a_hung_master_as_unknown() {
        let Some(ok) = crate::platform::gate_test_shell("exit 0") else {
            return;
        };
        assert_eq!(control_master_check_status(ok), "  (ControlMaster alive)");

        let Some(hung) = crate::platform::gate_test_shell("sleep 60") else {
            return;
        };
        let started = std::time::Instant::now();
        let status = control_master_check_status(hung);
        assert!(status.contains("timed out") && status.contains("status unknown"));
        assert!(!status.contains("cleared on next connect"));
        assert!(
            started.elapsed() < DOCTOR_PROBE_TIMEOUT + std::time::Duration::from_secs(5),
            "ssh -O check probe was not bounded: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn live_slice_caps_parse_systemctl_output_reject_incomplete_and_bound_hung_manager() {
        let Some(ok) = crate::platform::gate_test_shell(
            "printf 'CPUQuotaPerSecUSec=6s\\nCPUWeight=[not set]\\nMemoryHigh=60129542144\\n'",
        ) else {
            return;
        };
        let live = live_slice_caps_from(ok).expect("parsed");
        assert_eq!(live.cpu_quota.as_deref(), Some("600%"));
        assert_eq!(live.cpu_weight, None);
        assert_eq!(live.memory_high.as_deref(), Some("56G"));

        let Some(failed) = crate::platform::gate_test_shell("exit 1") else {
            return;
        };
        assert!(live_slice_caps_from(failed).is_none());

        let Some(capped) = crate::platform::gate_test_shell(
            "printf 'CPUQuotaPerSecUSec=6s\\n'; printf '%5000s' x",
        ) else {
            return;
        };
        assert!(live_slice_caps_from(capped).is_none());

        let Some(hung) = crate::platform::gate_test_shell("sleep 60") else {
            return;
        };
        let started = std::time::Instant::now();
        assert!(live_slice_caps_from(hung).is_none());
        assert!(
            started.elapsed() < DOCTOR_PROBE_TIMEOUT + std::time::Duration::from_secs(5),
            "systemctl show probe was not bounded: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn reaper_holds_caps_at_ten_rows() {
        let now = 1_000_000;
        let rows: Vec<Notification> = (0..15)
            .map(|i| {
                row(
                    NotificationKind::ResourceAlert,
                    "reaper-kept:fly:x",
                    "m",
                    now - i,
                )
            })
            .collect();
        assert_eq!(reaper_holds_from(&rows, now).len(), 10);
    }

    #[test]
    fn doctor_json_credential_notes_match_shared_value_free_rows() {
        use thegn_core::secretref::BareAs;
        use thegn_svc::ci_credential_report::{self, CredentialMode, Placement, Provider};

        let mut cfg = Config::default();
        cfg.ci.gitlab.token = "literal-token-configured-in-test".into();
        let report = doctor_json(&cfg);
        let provider = report["providers"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["id"] == "auto"))
            .expect("auto CI provider row");
        let notes = provider["notes"]
            .as_array()
            .expect("provider notes")
            .iter()
            .filter_map(serde_json::Value::as_str)
            .filter(|note| note.starts_with("credential placement:"))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let mode = ci_credential_report::gitlab_mode(
            &cfg.ci.gitlab.token,
            &thegn_svc::secret::resolve_outcome(&cfg.ci.gitlab.token, BareAs::Literal, "ci:gitlab"),
        );
        // `auto` may resolve to either provider per worktree origin, so the
        // GitHub rows show beside the GitLab ones (THE-3333).
        let expected = [
            (Provider::Github, CredentialMode::GithubCliManaged),
            (Provider::Gitlab, mode),
        ]
        .into_iter()
        .flat_map(|(provider, mode)| {
            Placement::ALL.map(|placement| ci_credential_report::report(provider, mode, placement))
        })
        .map(|row| row.note())
        .collect::<Vec<_>>();
        assert_eq!(notes, expected);
        let json_providers = provider["credential_placements"]
            .as_array()
            .expect("auto credential placement JSON rows")
            .iter()
            .map(|row| row["provider"].as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            json_providers,
            ["github", "github", "github", "gitlab", "gitlab", "gitlab"]
        );
        assert!(
            notes
                .iter()
                .all(|note| !note.contains("literal-token-configured-in-test"))
        );
        assert_eq!(
            CredentialMode::GitlabTokenRefPresent { explicit: true },
            mode
        );
    }

    #[test]
    fn doctor_credential_rows_report_not_probed_without_secret_values() {
        use thegn_core::config::CiProviderKind;

        let cases = [
            (
                "literal-token-configured-in-test",
                CiProviderKind::Gitlab,
                Some("literal-token-configured-in-test"),
            ),
            ("", CiProviderKind::Gitlab, None),
            (
                "env:THE541_SURELY_UNSET_VAR",
                CiProviderKind::Gitlab,
                Some("env:THE541_SURELY_UNSET_VAR"),
            ),
        ];
        assert!(std::env::var_os("THE541_SURELY_UNSET_VAR").is_none());

        for (secret, provider_kind, expected_secret) in cases {
            let mut cfg = Config::default();
            cfg.ci.provider = provider_kind;
            cfg.ci.gitlab.token = secret.into();

            let rows = ci_credential_placement_rows(&cfg);
            assert_eq!(rows.len(), 3);
            for row in &rows {
                assert!(row.note().contains("configured (not probed)"));
                assert!(!row.note().contains("ready"));
                assert!(!row.note().contains("OK"));
                if let Some(secret) = expected_secret {
                    assert!(!row.note().contains(secret));
                }
            }

            let report = doctor_json(&cfg);
            let provider = report["providers"]
                .as_array()
                .and_then(|providers| {
                    providers
                        .iter()
                        .find(|provider| provider["seam"] == "ci" && provider["id"] == "gitlab")
                })
                .expect("GitLab CI provider row");
            let json_rows = provider["credential_placements"]
                .as_array()
                .expect("credential placement JSON rows");
            assert_eq!(json_rows.len(), 3);
            for row in json_rows {
                assert_eq!(row["probe"], "not_probed");
                assert!(
                    row.as_object()
                        .expect("credential row object")
                        .contains_key("probe")
                );
            }
            let rendered = serde_json::to_string(&report).expect("render doctor JSON");
            if let Some(secret) = expected_secret {
                assert!(!rendered.contains(secret));
            }
        }
    }

    #[test]
    fn doctor_json_carries_the_worktree_sandbox_pins_key() {
        assert_eq!(super::pins::json(&[]), serde_json::json!([]));
    }

    #[test]
    fn doctor_json_tailnet_detail_never_disturbs_non_identity_rows() {
        // THE-2682: `--full` threads into the provider registry, but only the
        // tailnet row's note text may carry identity. With the client binary
        // absent there is no identity to reveal (hermetic — `which` fails, no
        // subprocess), so both detail modes must render byte-equal rows and
        // the redacted view is what the default doctor/bundle path uses.
        let mut cfg = Config::default();
        cfg.host_discovery.tailnet.tailscale_bin = "/nonexistent/thegn-no-tailscale-xyz".into();
        let full = providers_json(&cfg, thegn_core::tailnet::IdentityDetail::Full);
        let redacted = providers_json(&cfg, thegn_core::tailnet::IdentityDetail::Redacted);
        assert_eq!(full, redacted, "detail rewrites note text only");
        let tailnet = redacted
            .as_array()
            .expect("provider rows")
            .iter()
            .find(|r| r["seam"] == "host_discovery")
            .expect("host_discovery row");
        assert_eq!(tailnet["id"], "tailnet");
        assert_eq!(tailnet["availability"]["state"], "unavailable");
        let reason = tailnet["availability"]["reason"].as_str().expect("reason");
        assert!(reason.contains("thegn-no-tailscale-xyz"), "{reason}");
    }

    #[test]
    fn doctor_reports_refusal_for_world_readable_file_secret() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("doctor-token");
        std::fs::write(&path, b"doctor-secret-value").unwrap();
        match thegn_core::fsperm::set_mode_for_test(&path, 0o644) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return,
            Err(error) => panic!("fixture mode: {error}"),
        }

        let status = key_ref_state(&format!("file:{}", path.display()));
        assert!(status.contains("REFUSED"), "{status}");
        assert!(status.contains("world-accessible"), "{status}");
        assert!(!status.contains("doctor-secret-value"), "{status}");
    }

    #[test]
    fn cpu_cap_limits_json_carries_the_soft_reason_key() {
        let limits = limits_json(&Config::default());
        let reason = limits
            .get("cpu_soft_reason")
            .expect("cpu_soft_reason key is present");
        assert!(reason.is_null() || reason.is_string(), "{reason}");
    }

    #[test]
    fn model_proxy_json_carries_the_tgproxy_skipped_key() {
        let value = model_proxy_json(&Config::default());
        let skipped = value
            .get("tgproxy_skipped")
            .expect("tgproxy_skipped key is present");
        assert!(skipped.is_null() || skipped.is_string(), "{skipped}");
    }

    #[test]
    fn model_proxy_json_reports_an_invalid_listen_address() {
        let cfg = Config {
            model_proxy: thegn_core::config_model_proxy::ModelProxyConfig {
                enabled: true,
                listen: "localhost:8383".into(),
                ..Default::default()
            },
            ..Default::default()
        };

        let value = model_proxy_json(&cfg);
        assert!(value["reachable"].is_null());
        assert!(
            value["reachability_error"]
                .as_str()
                .is_some_and(|error| error.contains("invalid [model_proxy] listen address"))
        );
    }

    #[test]
    fn model_proxy_doctor_separates_a_refused_listen_from_an_opted_in_one() {
        let mut cfg = Config {
            model_proxy: thegn_core::config_model_proxy::ModelProxyConfig {
                enabled: true,
                listen: "0.0.0.0:47997".into(),
                ..Default::default()
            },
            ..Default::default()
        };

        let value = model_proxy_json(&cfg);
        assert!(
            value["listen_error"]
                .as_str()
                .is_some_and(|error| error.contains("allow_non_loopback"))
        );
        assert_eq!(value["warnings"], serde_json::json!([]));
        let text = model_proxy_listen_lines(&cfg.model_proxy).join("\n");
        assert!(text.contains("ERROR:"), "{text}");
        assert!(!text.contains("WARNING"), "{text}");

        cfg.model_proxy.allow_non_loopback = true;
        let value = model_proxy_json(&cfg);
        assert!(value["listen_error"].is_null());
        assert_eq!(value["warnings"].as_array().map(Vec::len), Some(1));
        let text = model_proxy_listen_lines(&cfg.model_proxy).join("\n");
        assert!(text.contains("WARNING"), "{text}");
        assert!(!text.contains("ERROR:"), "{text}");
    }

    #[test]
    fn medium_word_maps_each_network_medium() {
        assert_eq!(medium_word(thegn_metrics::NetMedium::Ethernet), "ethernet");
        assert_eq!(medium_word(thegn_metrics::NetMedium::Wifi), "wifi");
        assert_eq!(medium_word(thegn_metrics::NetMedium::Unknown), "generic");
    }

    #[test]
    fn network_path_json_explains_selected_interface_and_fallback() {
        let selected = thegn_metrics::MediumSelection {
            medium: thegn_metrics::NetMedium::Ethernet,
            iface: Some("eth0".into()),
            reason: thegn_metrics::MediumReason::DefaultRoute,
        };
        assert_eq!(
            network_path_json(&selected),
            serde_json::json!({
                "medium": "ethernet",
                "interface": "eth0",
                "reason": "default route",
            })
        );

        let ambiguous = thegn_metrics::MediumSelection {
            medium: thegn_metrics::NetMedium::Unknown,
            iface: None,
            reason: thegn_metrics::MediumReason::AmbiguousDefaultRoutes,
        };
        assert_eq!(
            network_path_json(&ambiguous),
            serde_json::json!({
                "medium": "generic",
                "interface": null,
                "reason": "ambiguous default routes",
            })
        );
    }

    #[test]
    fn run_does_not_panic_on_default_config() {
        let gh_config = tempfile::tempdir().unwrap();
        let _state = crate::testenv::IsolatedState::with_env(&[
            ("GH_CONFIG_DIR", gh_config.path().to_str().unwrap()),
            ("GH_TOKEN", ""),
            ("GITHUB_TOKEN", ""),
        ]);
        let cfg = Config::default();
        assert!(
            run(
                &cfg,
                false,
                false,
                false,
                false,
                false,
                Config::path(),
                None,
                &[]
            )
            .is_ok()
        );
        assert!(
            run(
                &cfg,
                true,
                false,
                false,
                false,
                false,
                Config::path(),
                None,
                &[]
            )
            .is_ok()
        );
    }

    #[test]
    fn ghostty_copy_rebind_parser_requires_performable_prefix() {
        assert!(!ghostty_has_performable_copy_rebind(
            "keybind = ctrl+shift+c=copy_to_clipboard\n"
        ));
        assert!(ghostty_has_performable_copy_rebind(
            "keybind = performable:ctrl+shift+c=copy_to_clipboard\n"
        ));
    }

    /// THE-70. The three states must read differently — "unknown" in
    /// particular must never be phrased as a failure, because thegn assumes the
    /// chords work unless the terminal said otherwise.
    #[test]
    fn keyboard_states_are_distinct_and_unknown_is_not_a_failure() {
        let (ok, broken, unknown) = (
            keyboard_str(Some(true)),
            keyboard_str(Some(false)),
            keyboard_str(None),
        );
        assert_ne!(ok, broken);
        assert_ne!(ok, unknown);
        assert_ne!(broken, unknown);
        assert!(ok.contains("modifyOtherKeys=2"));
        assert!(broken.contains("cannot reach thegn"));
        assert!(unknown.contains("assuming supported"));
    }

    /// A broken row is only useful with a fix attached, and the fix differs:
    /// inside tmux it is a tmux option, outside it is the terminal or a rebind.
    #[test]
    fn keyboard_remedy_is_actionable_in_both_environments() {
        let tmux = keyboard_remedy(true).join("\n");
        assert!(tmux.contains("extended-keys on"));
        assert!(tmux.contains("extkeys"));

        let plain = keyboard_remedy(false).join("\n");
        assert!(plain.contains("modifyOtherKeys level 2"));
        // The rebind escape hatch (design D1: the family stays on Ctrl+<digit>
        // BECAUSE it is rebindable) must name ids `Action::from_key` parses.
        assert!(plain.contains("summon-project-1"));
        assert!(plain.contains("summon-pin-1"));
        assert_eq!(
            crate::keymap::Action::from_key("summon-workspace-1"),
            Some(crate::keymap::Action::SummonWorkspace(1)),
        );
        assert_eq!(
            crate::keymap::Action::from_key("summon-pin-1"),
            Some(crate::keymap::Action::SummonPin(1)),
        );
    }

    /// `--json` carries the state so a bug report can be pasted rather than
    /// described. `null` when the probe was skipped — the same "unknown".
    #[test]
    fn doctor_json_exposes_the_keyboard_state() {
        let v = doctor_json(&Config::default());
        let kb = &v["keyboard"];
        assert!(kb.is_object(), "keyboard key missing: {v}");
        for k in [
            "modify_other_keys",
            "kitty_keyboard",
            "ctrl_digits_reportable",
        ] {
            assert!(kb.get(k).is_some(), "keyboard.{k} missing: {kb}");
        }
        // Tests never own a tty, so the probe is skipped and every field is
        // null — which is exactly the "unknown ⇒ assume it works" state.
        assert!(kb["ctrl_digits_reportable"].is_null());
    }

    #[test]
    fn doctor_json_reports_preview_renderer_containment() {
        let report = doctor_json(&Config::default());
        let renderers = report["preview_renderers"]["renderers"]
            .as_array()
            .expect("preview renderer rows missing");
        assert_eq!(
            renderers
                .iter()
                .map(|row| row["program"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["pdftoppm", "pdftotext", "mmdc"]
        );
        assert!(renderers.iter().all(|row| row["contained"].is_boolean()));
        assert!(!renderers[2]["contained"].as_bool().unwrap());
    }

    #[test]
    fn doctor_json_reports_quarantined_merge_gate_workspaces() {
        let report = doctor_json(&Config::default());
        assert!(report["merge_gate_quarantines"].is_array());
    }

    #[test]
    fn warm_pool_rows_json_names_reason_age_and_provider() {
        let rows = [
            thegn_core::db::PoolSpare {
                sandbox_name: "claimed-one".into(),
                repo_path: "/repo".into(),
                env_name: "sprites".into(),
                state: "claimed".into(),
                quarantine_reason: None,
                checkpoint_id: Some("cp".into()),
                lock_hash: Some("lock".into()),
                created_at: 1_000,
                updated_at: 1_000,
                provider_scope: None,
                attempt_id: None,
                resource_generation: None,
                row_version: 0,
            },
            thegn_core::db::PoolSpare {
                sandbox_name: "quarantined-one".into(),
                repo_path: "/repo".into(),
                env_name: "gone".into(),
                state: "quarantined".into(),
                quarantine_reason: Some("Sprite absent from inventory".into()),
                checkpoint_id: None,
                lock_hash: None,
                created_at: 2_000,
                updated_at: 2_000,
                provider_scope: None,
                attempt_id: None,
                resource_generation: None,
                row_version: 0,
            },
        ];

        let report = warm_pool_rows_json(&rows, 1_600, &Config::default());
        assert!(
            report[0]["reason"]
                .as_str()
                .unwrap()
                .contains("no worktree is bound")
        );
        assert_eq!(report[0]["age_secs"], 600);
        assert!(!report[0]["provider_configured"].as_bool().unwrap());
        assert!(
            report[1]["reason"]
                .as_str()
                .unwrap()
                .contains("Sprite absent from inventory")
        );
        assert!(report[1]["age_secs"].is_null());
    }

    #[test]
    fn warm_pool_json_is_always_present_with_a_state() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let report = doctor_json(&Config::default())["warm_pool"].clone();
        assert!(report.is_object());
        assert_eq!(report["state_db"], "no database yet");
        assert!(report["spares"].is_array());
    }

    #[test]
    fn warm_pool_reason_redacts_terminal_controls_and_sensitive_urls() {
        let reason = sanitize_warm_pool_reason(
            "inventory failed at https://api.example.invalid/v1?token=secret\u{1b}[31m",
        );
        assert!(reason.contains("[URL redacted]"));
        assert!(!reason.contains("secret"));
        assert!(!reason.contains('\u{1b}'));
    }

    #[test]
    fn resident_bridge_json_is_always_present_with_a_state() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let report = doctor_json(&Config::default())["resident_bridge"].clone();
        assert!(report.is_object());
        assert!(matches!(
            report["state"].as_str(),
            Some("absent" | "unreadable" | "present")
        ));
    }

    #[test]
    fn doctor_json_exposes_local_control_identity_and_hardening() {
        let local = doctor_json(&Config::default())["local_control"].clone();
        assert!(local["endpoint"].is_string());
        assert!(local["legacy_socket"]["path"].is_string());
        assert!(matches!(
            local["legacy_socket"]["state"].as_str(),
            Some("live" | "stale" | "absent")
        ));
        assert!(matches!(
            (local["auth"].as_str(), local["peer_identity"].as_str()),
            (Some("same-euid-or-token"), Some("native-effective-uid"))
                | (Some("local-pipe-or-token"), Some("local-only-named-pipe"))
        ));
        assert!(local["hardening"].is_string());
    }

    #[test]
    fn doctor_and_api_expose_the_same_coverage_document() {
        let doctor = doctor_json(&Config::default());
        let api = crate::cmd::api::coverage_json(&crate::cmd::api::coverage_report());
        assert_eq!(doctor["control_surface_coverage"], api);
        assert!(
            api["revision"]
                .as_str()
                .is_some_and(|revision| !revision.is_empty())
        );
        assert!(api["schema_version"].is_number());
    }

    #[test]
    fn doctor_distinguishes_safe_secure_unsafe_and_incomplete_remote_transport() {
        let safe = remote_control_transport_json(&Config::default());
        assert_eq!(safe["status"], "safe-loopback");
        assert_eq!(safe["http"], "http");
        assert_eq!(safe["websocket"], "ws");

        let mut secure_cfg = Config::default();
        secure_cfg.serve.topology = thegn_core::config::ServeTopology::TlsTerminated;
        secure_cfg.serve.advertise_host = "control.example.test".into();
        let secure = remote_control_transport_json(&secure_cfg);
        assert_eq!(secure["status"], "tls-terminated");
        assert_eq!(secure["http"], "https");
        assert_eq!(secure["websocket"], "wss");

        secure_cfg.serve.advertise_host.clear();
        let incomplete = remote_control_transport_json(&secure_cfg);
        assert_eq!(incomplete["status"], "invalid");
        assert!(
            incomplete["error"]
                .as_str()
                .unwrap()
                .contains("advertise_host")
        );

        let mut unsafe_cfg = Config::default();
        unsafe_cfg.serve.bind = "0.0.0.0:5380".into();
        unsafe_cfg.serve.advertise_host = "host.example".into();
        unsafe_cfg.serve.unsafe_allow_plaintext_non_loopback = true;
        assert_eq!(
            remote_control_transport_json(&unsafe_cfg)["status"],
            "unsafe-plaintext"
        );
    }

    #[test]
    fn doctor_json_exposes_lifecycle_hook_sources() {
        let hooks = doctor_json(&Config::default())["lifecycle_hooks"].clone();
        assert!(hooks["events"].is_object());
        for event in HookEvent::ALL {
            let row = &hooks["events"][event.as_str()];
            assert!(row["global"].is_u64());
            assert!(row["workspace"].is_u64());
            assert!(row["repo"].is_u64());
            assert!(row["repo_trust"].is_string());
        }
    }

    #[test]
    fn lsp_resolution_phrases_are_distinct() {
        use thegn_svc::lsp::Resolution;
        assert_eq!(
            lsp_resolution_str(&Resolution::Ready("gopls".into())),
            "gopls (ready)"
        );
        assert_eq!(
            lsp_resolution_str(&Resolution::Missing("zls".into())),
            "zls (missing)"
        );
        assert_eq!(
            lsp_resolution_str(&Resolution::Disabled),
            "disabled (command = \"\")"
        );
        assert_eq!(lsp_origin(true), "built-in");
        assert_eq!(lsp_origin(false), "user");
    }

    #[test]
    fn lsp_json_lists_builtins_and_marks_masked_when_disabled() {
        let mut cfg = Config::default();
        cfg.lsp.enabled = false;
        cfg.lsp.servers = vec![thegn_core::config::LspServerConfig {
            lang: "zig".into(),
            command: "zls".into(),
            args: vec![],
            extensions: vec!["zig".into()],
            language_id: None,
        }];
        let v = lsp_json(&cfg);
        assert_eq!(v["enabled"], serde_json::json!(false));
        assert_eq!(v["require_containment"], serde_json::json!(false));
        let servers = v["servers"].as_array().unwrap();
        // 6 built-ins + the user zig entry.
        assert_eq!(servers.len(), 7);
        assert!(
            servers
                .iter()
                .all(|s| s["masked"] == serde_json::json!(true))
        );
        let zig = servers.iter().find(|s| s["key"] == "zig").unwrap();
        assert_eq!(zig["builtin"], serde_json::json!(false));
        assert_eq!(zig["extensions"], serde_json::json!(["zig"]));
    }

    #[test]
    fn option_as_alt_hint_names_the_setting_for_each_known_terminal() {
        // Every terminal in `docs/help/terminal-compatibility.md` must be
        // answerable here, INCLUDING Terminal.app — the default on every Mac and
        // the `.app` bundle's guaranteed fallback, which the help table omitted.
        for (prog, needle) in [
            ("Apple_Terminal", "Use Option as Meta key"),
            ("iTerm.app", "Esc+"),
            ("ghostty", "macos-option-as-alt"),
            ("WezTerm", "send_composed_key"),
            ("Alacritty", "option_as_alt"),
            ("kitty", "macos_option_as_alt"),
        ] {
            let hint = option_as_alt_hint(Some(prog))
                .unwrap_or_else(|| panic!("no Option-as-Alt hint for {prog}"));
            assert!(hint.contains(needle), "{prog}: {hint}");
        }
        // An unknown or absent terminal yields no hint, so the caller falls back
        // to generic advice rather than naming a setting that doesn't exist.
        assert_eq!(option_as_alt_hint(None), None);
        assert_eq!(option_as_alt_hint(Some("some-new-terminal")), None);
    }

    #[test]
    fn home_layer_report_no_panic_and_json_includes_strategy() {
        // Default config: report runs without panicking and the JSON carries the
        // personal-shell strategy + portable-only flag.
        let cfg = Config::default();
        home_layer_report(&cfg);
        let j = home_json(&cfg);
        assert_eq!(j["strategy"], "portable");
        assert_eq!(j["portable_dotfiles_only"], true);
        assert!(j["env_overrides"].is_object());
        // sandbox_json embeds it too.
        assert_eq!(
            sandbox_json_with(&cfg, Backend::None, IsolationClass::HostProcess)["home"]["strategy"],
            "portable"
        );
    }

    #[test]
    fn xdg_omission_formatter_reports_path_and_reason_only() {
        let omissions = [thegn_core::sandbox_mounts::XdgOmissionEntry {
            path: std::path::PathBuf::from("/private/state"),
            reason: thegn_core::sandbox_mounts::XdgOmission::SymlinkedRoot,
        }];
        let lines = format_xdg_omissions(&omissions);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("/private/state"));
        assert!(lines[0].contains("XDG root is a symlink"));
    }

    #[test]
    fn full_access_command_classifier_matches_only_known_tokens() {
        for token in [
            "--dangerously-skip-permissions",
            "--dangerously-bypass-approvals-and-sandbox",
            "--yolo",
            "danger-full-access",
        ] {
            assert!(
                has_full_access_token(&format!("agent '{token}'")),
                "{token}"
            );
        }
        assert!(!has_full_access_token("agent --yolo-mode"));
        assert!(!has_full_access_token(
            "agent prompt-mentions-danger-full-access"
        ));
        assert!(has_full_access_token("codex --sandbox=danger-full-access"));
        assert!(has_full_access_token(
            "codex -c sandbox_mode=\"danger-full-access\""
        ));
    }

    #[test]
    fn pipeline_stage_warning_uses_effective_agent_command_and_containment() {
        let mut cfg = Config {
            agents: vec![
                toml::from_str(
                    r#"name = "unsafe"
command = "claude --dangerously-skip-permissions"
"#,
                )
                .unwrap(),
            ],
            ..Config::default()
        };
        cfg.pipeline.stages = vec![
            toml::from_str(
                r#"name = "coder"
agent = "unsafe"
"#,
            )
            .unwrap(),
        ];

        cfg.sandbox.enabled = false;
        assert_eq!(unsafe_full_access_stages(&cfg, Backend::Bwrap).len(), 1);
        cfg.sandbox.enabled = true;
        assert!(unsafe_full_access_stages(&cfg, Backend::Bwrap).is_empty());
        assert_eq!(unsafe_full_access_stages(&cfg, Backend::None).len(), 1);
    }

    #[test]
    fn stage_worker_readiness_is_containment_absent_when_the_sandbox_is_disabled() {
        assert_eq!(
            stage_worker_readiness(
                false,
                Backend::Bwrap,
                &[],
                std::path::Path::new("/w/t"),
                None,
                (true, true),
                (None, true),
            ),
            thegn_core::sandbox_worker_ready::WorkerReadiness::ContainmentAbsent
        );
    }

    #[test]
    fn stage_worker_readiness_is_unsupported_off_linux_before_anything_else() {
        assert_eq!(
            stage_worker_readiness(
                false,
                Backend::Bwrap,
                &[],
                std::path::Path::new("/w/t"),
                None,
                (true, false),
                (None, true),
            ),
            thegn_core::sandbox_worker_ready::WorkerReadiness::UnsupportedPlatform
        );
    }

    #[test]
    fn stage_worker_readiness_is_ready_for_bwrap_with_writable_worktree_and_git_dir() {
        let root = std::env::temp_dir().join("thegn-doctor-worker-readiness");
        let worktree = root.join("worktree");
        let git_common_dir = root.join("git-common");
        let mount = |path: &std::path::Path, ro| {
            let text = path.to_string_lossy().into_owned();
            thegn_core::sandbox::Mount {
                host: text.clone(),
                dest: text,
                ro,
                cache: false,
            }
        };
        let mounts = [mount(&worktree, false), mount(&git_common_dir, false)];
        assert_eq!(
            stage_worker_readiness(
                true,
                Backend::Bwrap,
                &mounts,
                &worktree,
                Some(&git_common_dir),
                (true, true),
                (None, true),
            ),
            thegn_core::sandbox_worker_ready::WorkerReadiness::Ready
        );
    }

    #[test]
    #[cfg(unix)]
    fn stage_worker_readiness_reports_a_read_only_git_dir_and_a_stale_callback() {
        let mounts = [
            thegn_core::sandbox::Mount {
                host: "/w/t".into(),
                dest: "/w/t".into(),
                ro: false,
                cache: false,
            },
            thegn_core::sandbox::Mount {
                host: "/g/c".into(),
                dest: "/g/c".into(),
                ro: true,
                cache: false,
            },
        ];
        let git_dir = Some(std::path::Path::new("/g/c"));
        assert_eq!(
            stage_worker_readiness(
                true,
                Backend::Bwrap,
                &mounts,
                std::path::Path::new("/w/t"),
                git_dir,
                (false, true),
                (None, true),
            ),
            thegn_core::sandbox_worker_ready::WorkerReadiness::CannotWriteGitMetadata
        );

        let writable_mounts = [
            mounts[0].clone(),
            thegn_core::sandbox::Mount {
                ro: false,
                ..mounts[1].clone()
            },
        ];
        assert_eq!(
            stage_worker_readiness(
                true,
                Backend::Bwrap,
                &writable_mounts,
                std::path::Path::new("/w/t"),
                git_dir,
                (false, true),
                (None, true),
            ),
            thegn_core::sandbox_worker_ready::WorkerReadiness::CallbackUnavailable
        );
    }

    #[test]
    fn stage_worker_readiness_is_unsupported_backend_for_systemd() {
        assert_eq!(
            stage_worker_readiness(
                true,
                Backend::Systemd,
                &[],
                std::path::Path::new("/w/t"),
                None,
                (true, true),
                (None, true),
            ),
            thegn_core::sandbox_worker_ready::WorkerReadiness::UnsupportedBackend
        );
    }

    #[test]
    #[cfg(unix)]
    fn stage_provider_homes_follow_each_stages_effective_agent_env() {
        let cfg: Config = toml::from_str(
            r#"
[[agents]]
name = "codex-agent"
command = "codex"
env = { CODEX_HOME = "/pipeline/codex-home" }

[[agents]]
name = "plain-agent"
command = "claude"

[[pipeline.stages]]
name = "coder"
agent = "codex-agent"

[[pipeline.stages]]
name = "reviewer"
agent = "plain-agent"
"#,
        )
        .unwrap();

        assert_eq!(
            stage_provider_homes(&cfg),
            vec![(
                "coder".to_owned(),
                std::path::PathBuf::from("/pipeline/codex-home"),
            )]
        );
    }

    #[test]
    fn stage_worker_readiness_reports_a_missing_provider_home_and_accepts_an_existing_one() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let worktree = root.join("worktree");
        let git_common_path = root.join("git-common");
        let home = root.join("provider-home");
        let mount = |path: &std::path::Path, ro| {
            let text = path.to_string_lossy().into_owned();
            thegn_core::sandbox::Mount {
                host: text.clone(),
                dest: text,
                ro,
                cache: false,
            }
        };
        let mounts = [mount(&worktree, false), mount(&git_common_path, false)];
        let git_common_dir = Some(git_common_path.as_path());
        let missing = stage_worker_readiness(
            true,
            Backend::Bwrap,
            &mounts,
            &worktree,
            git_common_dir,
            (true, true),
            (Some(&home), false),
        );
        std::fs::create_dir(&home).unwrap();
        let carved = thegn_core::sandbox_worker_ready::with_provider_home_mount(&mounts, &home);
        let existing = stage_worker_readiness(
            true,
            Backend::Bwrap,
            &carved,
            &worktree,
            git_common_dir,
            (true, true),
            (Some(&home), true),
        );

        let readonly_home_mounts = [
            mount(&worktree, false),
            mount(&git_common_path, false),
            mount(&home, true),
        ];
        let preserved = thegn_core::sandbox_worker_ready::with_provider_home_mount(
            &readonly_home_mounts,
            &home,
        );
        let existing_but_readonly = stage_worker_readiness(
            true,
            Backend::Bwrap,
            &preserved,
            &worktree,
            git_common_dir,
            (true, true),
            (Some(&home), true),
        );

        assert_eq!(
            missing,
            thegn_core::sandbox_worker_ready::WorkerReadiness::ProviderHomeUnavailable
        );
        assert_eq!(
            existing,
            thegn_core::sandbox_worker_ready::WorkerReadiness::Ready
        );
        assert_eq!(
            existing_but_readonly,
            thegn_core::sandbox_worker_ready::WorkerReadiness::ProviderHomeUnavailable
        );
    }

    #[test]
    fn stage_provider_home_line_names_the_stage_and_the_home_and_is_not_a_pass() {
        let line = provider_home_line("coder", std::path::Path::new("/provider/home"));

        assert!(line.starts_with("  NOT READY"), "{line}");
        assert!(line.contains("coder"), "{line}");
        assert!(line.contains("/provider/home"), "{line}");
        assert!(line.contains("provider-home-unavailable"), "{line}");
    }

    #[test]
    fn worker_readiness_line_covers_every_variant_and_only_ready_is_a_pass() {
        use thegn_core::sandbox_worker_ready::WorkerReadiness;

        let variants = [
            WorkerReadiness::Ready,
            WorkerReadiness::ContainmentAbsent,
            WorkerReadiness::UnsupportedPlatform,
            WorkerReadiness::UnsupportedBackend,
            WorkerReadiness::CannotWriteWorktree,
            WorkerReadiness::CannotWriteGitMetadata,
            WorkerReadiness::CallbackUnavailable,
            WorkerReadiness::ProviderHomeUnavailable,
        ];
        for readiness in variants {
            let line = worker_readiness_line(readiness, Backend::Bwrap);
            assert!(line.contains(readiness.as_str()), "{line}");
            match readiness {
                WorkerReadiness::Ready => {
                    assert!(line.starts_with("  worker        ready"), "{line}")
                }
                WorkerReadiness::UnsupportedPlatform | WorkerReadiness::UnsupportedBackend => {
                    assert!(line.contains("NOT PROVEN"), "{line}");
                }
                WorkerReadiness::ContainmentAbsent
                | WorkerReadiness::CannotWriteWorktree
                | WorkerReadiness::CannotWriteGitMetadata
                | WorkerReadiness::CallbackUnavailable
                | WorkerReadiness::ProviderHomeUnavailable => {
                    assert!(line.contains("NOT READY"), "{line}");
                }
            }
        }
    }

    #[test]
    fn summary_flags_degraded_terminal() {
        let caps = TermCaps {
            color: ColorDepth::None,
            unicode: UnicodeLevel::Ascii,
            undercurl: false,
            mouse: false,
            osc52: true,
            sync_output: false,
        };
        let s = summary(&caps);
        assert!(s.contains("degraded"), "{s}");
        assert!(s.contains("ASCII glyphs"), "{s}");
        assert!(s.contains("no color"), "{s}");
    }

    #[test]
    fn summary_reports_full_fidelity() {
        let s = summary(&TermCaps::FULL);
        assert!(s.starts_with("full fidelity"), "{s}");
    }

    #[test]
    fn isolation_of_resolves_known_backends() {
        use thegn_core::sandbox_backend::HostOs;
        // Pinned per-OS so this asserts what the classifier does, not what the
        // machine running the suite happens to be.
        let isolation_of = |b, rt| isolation_of_on(b, rt, HostOs::Linux);
        assert_eq!(
            isolation_of("bwrap", None),
            Some(IsolationClass::SharedKernel)
        );
        assert_eq!(
            isolation_of("podman", None),
            Some(IsolationClass::SharedKernel)
        );
        // …and on a Mac the same backend is behind a VM.
        assert_eq!(
            isolation_of_on("podman", None, HostOs::MacOs),
            Some(IsolationClass::GuestKernel)
        );
        assert_eq!(
            isolation_of("host", None),
            Some(IsolationClass::HostProcess)
        );
        assert_eq!(isolation_of("not-a-backend", None), None);
        // A stronger OCI runtime raises the reported class for OCI backends…
        assert_eq!(
            isolation_of("podman", Some("runsc")),
            Some(IsolationClass::UserspaceKernel)
        );
        assert_eq!(
            isolation_of("podman", Some("krun")),
            Some(IsolationClass::GuestKernel)
        );
        // Apple's `container` has no `--runtime` flag, so a configured runtime
        // must not change its real per-container VM class on macOS.
        assert_eq!(
            isolation_of_on("apple", Some("runsc"), HostOs::MacOs),
            Some(IsolationClass::GuestKernel)
        );
        // …but a non-OCI backend ignores it, and runc/crun stay shared-kernel.
        assert_eq!(
            isolation_of("bwrap", Some("krun")),
            Some(IsolationClass::SharedKernel)
        );
        assert_eq!(
            isolation_of("podman", Some("crun")),
            Some(IsolationClass::SharedKernel)
        );
    }

    #[test]
    fn doctor_gives_uid_map_remediation_for_denied_bwrap() {
        let remedy = bwrap_probe_remedy(&thegn_core::sandbox_userns::UsernsStatus::Denied(
            thegn_core::sandbox_userns::BwrapFailure::UidMapDenied,
        ))
        .expect("denied user namespace has a remedy");
        assert!(remedy.contains("uid map (Permission denied)"), "{remedy}");
        assert!(remedy.contains("rootless Podman"), "{remedy}");
    }

    #[test]
    fn doctor_sanitizes_other_bwrap_probe_detail_for_terminal_output() {
        let remedy = bwrap_probe_remedy(&thegn_core::sandbox_userns::UsernsStatus::Denied(
            thegn_core::sandbox_userns::BwrapFailure::Other("bad\u{1b}[31m\nsecond line".into()),
        ))
        .unwrap();
        assert!(!remedy.contains('\u{1b}'));
        assert!(!remedy.contains('\n'));
        assert!(remedy.contains("bad [31m second line"), "{remedy}");
    }

    #[test]
    fn doctor_explains_systemd_user_manager_only_for_matching_evidence() {
        let remedy = systemd_probe_remedy(Some("Failed to connect to bus: No medium found"))
            .expect("user manager failure evidence has a remedy");
        assert!(remedy.contains("user manager"), "{remedy}");
        assert!(remedy.contains("rootless Podman"), "{remedy}");
        assert_eq!(systemd_probe_remedy(Some("unknown runtime error")), None);
        assert_eq!(systemd_probe_remedy(None), None);
    }

    #[test]
    fn doctor_marks_runtime_ignored_for_unsupported_engine() {
        assert_eq!(
            oci_runtime_status(Some(Backend::Apple), "runsc"),
            " (ignored: apple has no --runtime)"
        );
        // An `auto` chain (no concrete backend) keeps the availability probe
        // instead of going silent; runc needs nothing, so it reports nothing.
        assert_eq!(oci_runtime_status(None, "runc"), "");
        // A non-OCI engine never had a runtime to ignore.
        assert_eq!(oci_runtime_status(Some(Backend::Bwrap), "runc"), "");
    }

    #[test]
    fn profile_policy_describes_sealed_lockdown() {
        let p = profile_policy(SandboxProfile::Sealed);
        assert!(p.contains("network=none"), "{p}");
        assert!(p.contains("drop ALL"), "{p}");
        // The standard compatibility preset leaves caps at runtime defaults.
        let h = profile_policy(SandboxProfile::Hardened);
        assert!(h.contains("runtime default"), "{h}");
    }

    #[test]
    fn managed_tools_json_reports_bs_and_honors_override() {
        // Default config: bugstalker is a managed tool, resolved to the managed
        // tier (nothing on PATH in the test env, no override) and reported.
        let cfg = Config::default();
        let tools = managed_tools_json(&cfg);
        let arr = tools.as_array().expect("array");
        let bs = arr
            .iter()
            .find(|t| t["name"] == "bugstalker")
            .expect("bugstalker reported");
        assert_eq!(bs["pinned"], thegn_core::debug::bs_tool().version);
        assert_eq!(
            bs["platform_supported"],
            thegn_core::debug::platform_supported()
        );
        assert_eq!(
            bs["platform_note"],
            serde_json::to_value(thegn_core::debug::unsupported_reason()).unwrap()
        );
        // The JSON formatter consumes the same pure gate used by the core
        // debugger policy; exercise both sides without changing the host.
        assert!(thegn_core::debug::bs_supported(
            thegn_core::managed_tool::Os::Linux,
            thegn_core::managed_tool::Arch::X64,
        ));
        assert!(!thegn_core::debug::bs_supported(
            thegn_core::managed_tool::Os::Macos,
            thegn_core::managed_tool::Arch::X64,
        ));

        // A user override (as parsed from `[managed_tools.bugstalker]`) wins
        // the tier.
        let mut cfg = Config::default();
        cfg.managed_tools.insert(
            "bugstalker".to_string(),
            thegn_core::managed_tool::ToolOverride {
                path: "/opt/custom/bs".into(),
                args: vec![],
            },
        );
        let arr = managed_tools_json(&cfg);
        let bs = arr
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "bugstalker")
            .unwrap()
            .clone();
        assert_eq!(bs["tier"], "override");
        assert_eq!(bs["path"], "/opt/custom/bs");
        // The report runs without panicking too.
        managed_tools_report(&cfg);
    }

    #[test]
    fn managed_tools_json_reports_provenance_keys() {
        let tools = managed_tools_json(&Config::default());
        let rows = tools.as_array().expect("managed tools array");
        for tool in rows {
            let provenance = tool
                .get("provenance")
                .and_then(serde_json::Value::as_str)
                .expect("provenance string");
            assert!(
                [
                    "external",
                    "not-applicable",
                    "not-installed",
                    "verified",
                    "missing",
                    "mismatch",
                ]
                .contains(&provenance),
                "unexpected provenance {provenance}"
            );
            let reason = tool
                .get("provenance_reason")
                .expect("provenance_reason key");
            assert!(reason.is_null() || reason.is_string());
        }
    }

    #[test]
    fn managed_tools_json_marks_the_difft_managed_install_unavailable() {
        if thegn_core::managed_tool::Os::current().is_none()
            || thegn_core::managed_tool::Arch::current().is_none()
        {
            return;
        }

        let tools = managed_tools_json(&Config::default());
        let rows = tools.as_array().expect("managed tools array");
        let difft = rows
            .iter()
            .find(|tool| tool["name"] == "difft")
            .expect("difft row");
        assert!(
            !difft["managed_install_available"]
                .as_bool()
                .expect("availability bool")
        );
        assert!(
            difft["managed_install_note"]
                .as_str()
                .expect("difft unavailable note")
                .contains("SHA-256")
        );

        let bugstalker = rows
            .iter()
            .find(|tool| tool["name"] == "bugstalker")
            .expect("bugstalker row");
        assert!(
            bugstalker["managed_install_available"]
                .as_bool()
                .expect("availability bool")
        );
        assert!(bugstalker["managed_install_note"].is_null());
    }

    #[test]
    fn managed_tool_note_is_omitted_when_difft_resolves_externally() {
        let difft = thegn_core::difft::difft_tool();
        let resolutions = [
            Resolution::OnPath {
                path: "/usr/bin/difft".into(),
            },
            Resolution::Override {
                path: "/opt/difft".into(),
                args: Vec::new(),
            },
        ];

        for resolution in &resolutions {
            assert!(
                managed_install_note_for_resolution(&difft, resolution).is_none(),
                "external resolution should not show managed download advice: {resolution:?}"
            );
        }
    }

    #[test]
    fn managed_tool_version_state_says_unavailable_for_an_unpinned_release_tool() {
        let state = tool_version_state(
            &thegn_core::difft::difft_tool(),
            &Resolution::Managed {
                path: "/nonexistent/difft".into(),
                current: false,
            },
        );
        assert!(state.contains("managed install unavailable"), "{state}");
    }

    #[test]
    fn managed_tools_override_parses_from_toml() {
        // `[managed_tools.bs]` layers into Config like the other keyed maps.
        let toml = r#"
[managed_tools.bs]
path = "/usr/local/bin/bs"
args = ["--verbose"]
"#;
        let cfg: Config = toml::from_str(toml).expect("parse");
        let over = cfg.managed_tools.get("bs").expect("override present");
        assert_eq!(over.path, "/usr/local/bin/bs");
        assert_eq!(over.args, vec!["--verbose".to_string()]);
    }

    #[test]
    fn core_deps_json_reports_git_and_gh_without_panicking() {
        let gh_config = tempfile::tempdir().unwrap();
        let _state = crate::testenv::IsolatedState::with_env(&[
            ("GH_CONFIG_DIR", gh_config.path().to_str().unwrap()),
            ("GH_TOKEN", ""),
            ("GITHUB_TOKEN", ""),
        ]);
        // Never panics regardless of whether git/gh are installed; the shape is
        // always present/path/(version|authenticated) for both binaries.
        let v = core_deps_json();
        assert!(v["git"]["present"].is_boolean());
        assert!(v["gh"]["present"].is_boolean());
        // `present` and `path.is_some()` agree.
        assert_eq!(
            v["git"]["present"].as_bool().unwrap(),
            !v["git"]["path"].is_null()
        );
        assert_eq!(
            v["gh"]["present"].as_bool().unwrap(),
            !v["gh"]["path"].is_null()
        );
        for name in [
            "podman",
            "docker",
            "bwrap",
            "systemd-run",
            "ssh",
            "nix",
            "git",
        ] {
            assert!(v["local_tools"][name]["present"].is_boolean(), "{name}");
            assert_eq!(
                v["local_tools"][name]["present"].as_bool().unwrap(),
                !v["local_tools"][name]["path"].is_null(),
                "{name}"
            );
        }
        // The human report also runs without panicking.
        core_deps_report();
    }

    #[test]
    fn local_tool_rows_name_each_missing_runtime_and_install_hint() {
        let lines = local_tool_lines_with(|_| None);
        assert_eq!(
            lines
                .iter()
                .map(|line| line.split_whitespace().next().unwrap_or_default())
                .collect::<Vec<_>>(),
            [
                "podman",
                "docker",
                "bwrap",
                "systemd-run",
                "ssh",
                "nix",
                "git"
            ]
        );
        for line in lines {
            assert!(line.contains("MISSING"), "{line}");
            assert!(line.contains("install"), "{line}");
        }
    }

    #[test]
    fn local_tool_rows_escape_control_characters_in_present_paths() {
        let lines = local_tool_lines_with(|_| Some("/tmp/tool\n\t\u{1b}[31m".into()));
        assert!(
            lines[0].contains(r"/tmp/tool\n\t\u{1b}[31m"),
            "{}",
            lines[0]
        );
        assert!(!lines[0].contains('\n'));
        assert!(!lines[0].contains('\t'));
    }

    const ALL_WORKER_READINESS: [thegn_core::sandbox_worker_ready::WorkerReadiness; 8] = {
        use thegn_core::sandbox_worker_ready::WorkerReadiness::{
            CallbackUnavailable, CannotWriteGitMetadata, CannotWriteWorktree, ContainmentAbsent,
            ProviderHomeUnavailable, Ready, UnsupportedBackend, UnsupportedPlatform,
        };
        [
            Ready,
            ContainmentAbsent,
            UnsupportedPlatform,
            UnsupportedBackend,
            CannotWriteWorktree,
            CannotWriteGitMetadata,
            CallbackUnavailable,
            ProviderHomeUnavailable,
        ]
    };

    fn readiness_status(
        readiness: thegn_core::sandbox_worker_ready::WorkerReadiness,
    ) -> StageWorkerStatus {
        StageWorkerStatus::Readiness {
            readiness,
            backend: Backend::None,
        }
    }

    #[test]
    fn stage_worker_json_ready_is_the_only_ready_state() {
        use thegn_core::sandbox_worker_ready::WorkerReadiness;
        for variant in ALL_WORKER_READINESS {
            let v = stage_worker_json_from(&readiness_status(variant), &[]);
            assert_eq!(v["ready"], variant == WorkerReadiness::Ready);
            assert_eq!(v["state"], variant.as_str());
        }
    }

    #[test]
    fn stage_worker_json_unsupported_and_empty_states_are_not_proven() {
        use thegn_core::sandbox_worker_ready::WorkerReadiness;
        for status in [
            StageWorkerStatus::NoStages,
            StageWorkerStatus::NotInWorktree,
            readiness_status(WorkerReadiness::UnsupportedPlatform),
            readiness_status(WorkerReadiness::UnsupportedBackend),
        ] {
            let v = stage_worker_json_from(&status, &[]);
            assert_eq!(v["proven"], false, "{status:?}");
            assert_eq!(v["ready"], false, "{status:?}");
        }
        for readiness in [
            WorkerReadiness::ContainmentAbsent,
            WorkerReadiness::CannotWriteWorktree,
        ] {
            let v = stage_worker_json_from(&readiness_status(readiness), &[]);
            assert_eq!(v["proven"], true);
            assert_eq!(v["ready"], false);
        }
    }

    #[test]
    fn stage_worker_json_lists_unsafe_stages_and_provider_home() {
        let status = StageWorkerStatus::ProviderHome {
            stage: "s".into(),
            home: std::path::PathBuf::from("/x/home"),
            backend: Backend::None,
        };
        let v = stage_worker_json_from(&status, &[("s".into(), "a".into())]);
        assert_eq!(
            v["provider_home"],
            serde_json::json!({ "stage": "s", "path": "/x/home" })
        );
        assert_eq!(
            v["unsafe_full_access"],
            serde_json::json!([{ "stage": "s", "agent": "a" }])
        );
        assert_eq!(v["state"], "provider-home-unavailable");
        assert_eq!(v["ready"], false);
    }

    #[test]
    fn stage_worker_json_has_the_documented_key_set() {
        let v = stage_worker_json_from(&StageWorkerStatus::NoStages, &[]);
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "backend",
                "proven",
                "provider_home",
                "ready",
                "reason",
                "state",
                "unsafe_full_access"
            ]
        );
    }

    #[test]
    fn stage_worker_status_is_no_stages_for_the_default_config() {
        let cfg = Config::default();
        assert!(cfg.pipeline.stages.is_empty());
        assert_eq!(stage_worker_status(&cfg), StageWorkerStatus::NoStages);
    }

    #[test]
    fn sandbox_json_is_well_formed() {
        let v = sandbox_json_with(
            &Config::default(),
            Backend::None,
            IsolationClass::HostProcess,
        );
        assert!(v.get("enabled").is_some());
        assert!(v.get("candidates").unwrap().is_array());
        assert!(v.get("shell_profile").unwrap().get("policy").is_some());
    }

    #[test]
    fn source_control_posture_reports_without_panicking() {
        // Default config: sign_commits is off, so NO signing probe runs and the
        // JSON carries `signing: null`. Both the human and JSON paths run clean.
        let v = source_control_json(&Config::default());
        assert!(v.get("merge_tree_floor").is_some());
        assert_eq!(v["land_strategy"], "merge");
        assert_eq!(v["sign_commits"], false);
        assert!(v["signing"].is_null(), "no probe when signing is off");
        assert!(v["rerere_cache"].is_null());
        assert_eq!(v["shared_target_hazards"], serde_json::json!([]));
        assert!(v["custom_merge_drivers"].is_array());
        source_control_report(&Config::default());
    }

    #[test]
    fn source_control_json_lists_shared_target_hazards() {
        let cfg = Config {
            disk: thegn_core::config::DiskConfig {
                shared_target_dir: "/tmp/shared".into(),
                ..Default::default()
            },
            merge_queue: thegn_core::config::MergeQueueConfig {
                gate_target_dir: "/tmp/gate".into(),
                ..Default::default()
            },
            ..Config::default()
        };
        let json = source_control_json(&cfg);
        let hazards = json["shared_target_hazards"].as_array().unwrap();
        assert_eq!(hazards.len(), 2);
        assert!(hazards[0].as_str().unwrap().contains("shared_target_dir"));
        assert!(hazards[1].as_str().unwrap().contains("gate_target_dir"));
    }

    /// Regression: the persistence pass runs earlier and may fail transiently,
    /// so its unreachable answer must not suppress the fresh runtime probes.
    /// A fresh probe that recovers is probed across the whole chain; a fresh
    /// failure marks later backends as not probed rather than live results.
    #[test]
    fn remote_sandbox_probes_after_an_earlier_persistence_failure() {
        let chain: Vec<String> = ["podman", "docker", "none", "not-a-backend"]
            .into_iter()
            .map(String::from)
            .collect();

        // The persistence row said unreachable, but the host recovered by the
        // runtime report: the first fresh probe succeeds and probes continue.
        let persistence = serde_json::json!([
            { "source": "host", "name": "build-host-1", "reachable": false },
        ]);
        assert_eq!(persistence[0]["reachable"].as_bool(), Some(false));
        let mut calls = Vec::new();
        let recovered = host_runtime_probes(&chain, |bin| {
            calls.push(bin.to_string());
            if bin == "podman" {
                RuntimeProbe::Present
            } else {
                RuntimeProbe::Absent
            }
        });
        assert_eq!(calls, ["podman", "docker"]);
        assert_eq!(
            recovered,
            vec![
                (
                    "podman".to_string(),
                    HostRuntimeProbe::Observed(RuntimeProbe::Present)
                ),
                (
                    "docker".to_string(),
                    HostRuntimeProbe::Observed(RuntimeProbe::Absent)
                ),
            ]
        );

        // A fresh failure stops later probes, but reports them as not probed.
        let mut calls = 0;
        let failed = host_runtime_probes(&chain, |_| {
            calls += 1;
            RuntimeProbe::Unreachable
        });
        assert_eq!(calls, 1);
        assert_eq!(
            failed,
            vec![
                (
                    "podman".to_string(),
                    HostRuntimeProbe::Observed(RuntimeProbe::Unreachable)
                ),
                (
                    "docker".to_string(),
                    HostRuntimeProbe::SkippedAfterUnreachable
                ),
            ]
        );
        let skipped_word = host_runtime_probe_word(failed[1].1);
        assert!(
            skipped_word.contains("not probed"),
            "skipped backend must be represented as not probed: {skipped_word}"
        );
        assert_eq!(
            host_runtime_json_word(HostRuntimeProbe::SkippedAfterUnreachable),
            "unreachable (not probed)"
        );
        assert_ne!(
            host_runtime_json_word(failed[1].1),
            host_runtime_json_word(failed[0].1)
        );
    }

    #[test]
    fn remote_sandbox_probe_is_empty_without_ssh_hosts() {
        // Default config has no [host.*] — the live-probe surface is an empty
        // object and the report doesn't ssh anywhere (so the tests never dial).
        let cfg = Config::default();
        assert!(remote_ssh_placements(&cfg).is_empty());
        assert_eq!(remote_sandbox_json(&cfg), serde_json::json!({}));
        remote_sandbox_report(&cfg);
        assert_eq!(probe_word(RuntimeProbe::Present), "present");
        assert!(probe_word(RuntimeProbe::Unreachable).starts_with("unreachable"));
    }

    #[test]
    fn agent_only_envs_never_get_sandbox_lifecycle_or_unverified_text() {
        let _state = crate::testenv::IsolatedState::new();
        use thegn_core::config::{EnvConfig, EnvProviderConfig, PlacementMode};
        let mut cfg = Config::default();
        // Even a provider name whose sandbox kind is live-unverified stays out
        // of the sandbox provider section once it is agent-only.
        for (name, provider) in [("agents", "daytona"), ("fake", "fake-worker")] {
            cfg.env.insert(
                name.into(),
                EnvConfig {
                    placement: PlacementMode::AgentOnly,
                    provider: EnvProviderConfig {
                        provider: provider.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            );
        }
        assert!(provider_env_names(&cfg).is_empty());
        assert_eq!(provider_cache_json(&cfg), serde_json::json!({}));

        use thegn_svc::worker::doctor::DoctorLevel;
        let env = crate::worker_reaper::WorkerEnv {
            name: "fake".into(),
            provider: "fake-worker".into(),
            account: "default".into(),
        };
        let rows = vec![
            DoctorRow::new("slots", DoctorLevel::Ok, "0 of 4 in use"),
            DoctorRow::new(
                "provider.version",
                DoctorLevel::Info,
                "not checked by this provider",
            ),
        ];
        let envs = vec![
            (env.clone(), Ok(rows)),
            (
                crate::worker_reaper::WorkerEnv {
                    name: "agents".into(),
                    ..env
                },
                Err("worker provider \"daytona\" is not available on this release channel".into()),
            ),
        ];
        let text = worker_doctor_lines(&envs).join("\n");
        assert!(text.contains("ok    slots"), "{text}");
        assert!(text.contains("info  provider.version"), "{text}");
        assert!(!text.contains("experimental"), "{text}");
        assert!(!text.contains("unverified"), "{text}");
        let json = worker_doctor_json(&envs);
        assert_eq!(json["fake"]["rows"][0]["check"], "slots");
        assert_eq!(json["fake"]["rows"][0]["level"], "ok");
        assert!(json["agents"]["error"].is_string());
        // No agent-only env (the stable channel clamps them away): hidden.
        assert!(worker_doctor(&Config::default()).is_empty());
        assert!(worker_doctor_lines(&[]).is_empty());
        assert_eq!(worker_doctor_json(&[]), serde_json::json!({}));
    }

    #[test]
    fn provider_cache_reports_env_devshell_and_bridge_relation() {
        let _state = crate::testenv::IsolatedState::new();
        // No provider envs by default → the surface is an empty object.
        let mut cfg = Config::default();
        assert!(provider_env_names(&cfg).is_empty());
        assert_eq!(provider_cache_json(&cfg), serde_json::json!({}));

        cfg.env.insert(
            "cloud-worker".into(),
            EnvConfig {
                placement: thegn_core::config::PlacementMode::AgentOnly,
                provider: EnvProviderConfig {
                    provider: "claude-cloud".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        assert!(provider_env_names(&cfg).is_empty());
        assert_eq!(provider_cache_json(&cfg), serde_json::json!({}));
        assert_eq!(
            worker_readiness_json(&cfg),
            serde_json::json!([{
                "env": "cloud-worker",
                "provider": "claude-cloud",
                "ready": false,
                "reason": "Claude Cloud worker adapter is not integrated",
            }])
        );

        // A provider env with host_cache + a per-env devshell override is reported;
        // `host_cache_effective` is exactly `host_cache && bridge_present` (we don't
        // assert the absolute bridge state — it depends on the test host).
        use thegn_core::config::{EnvConfig, EnvProviderConfig, SandboxOverlay};
        let mut cfg = Config::default();
        cfg.env.insert(
            "sprites".into(),
            EnvConfig {
                provider: EnvProviderConfig {
                    provider: "sprites".into(),
                    host_cache: true,
                    ..Default::default()
                },
                sandbox: SandboxOverlay {
                    devshell: Some("sprite-full".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        cfg.env.insert(
            "vps".into(),
            EnvConfig {
                provider: EnvProviderConfig {
                    provider: "hetzner".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        );

        let v = provider_cache_json(&cfg);
        let s = &v["sprites"];
        assert_eq!(s["provider"], "sprites");
        assert_eq!(s["devshell"], "sprite-full");
        assert_eq!(s["host_cache"], true);
        assert_eq!(s["live_verified"], true);
        let bridge = s["bridge_present"].as_bool().unwrap();
        assert_eq!(s["host_cache_effective"], bridge);
        assert_eq!(v["vps"]["live_verified"], false);
        assert_eq!(
            provider_cache_lifecycle_note("hetzner"),
            Some("               experimental: lifecycle not verified on a live account")
        );
        assert_eq!(provider_cache_lifecycle_note("sprites"), None);
        assert_eq!(provider_maintenance_note("hetzner"), None);
        // env_devshell falls back to the global default when no override is set.
        let plain = EnvConfig {
            provider: EnvProviderConfig {
                provider: "fly".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(env_devshell(&cfg, &plain), "default");
        // The human report runs without panicking.
        provider_cache_report(&cfg);
    }

    #[test]
    fn provider_cache_reports_the_installation_signer_without_key_material() {
        use crate::nix_signing::InstallKeyStatus;
        use thegn_core::config::{EnvConfig, EnvProviderConfig};

        const PUBLIC_KEY: &str = "thegn-0123456789abcdef-1:cHVibGlj";
        const SECRET_KEY: &str = "thegn-0123456789abcdef-1:c2VjcmV0";

        let cfg = Config {
            env: [
                (
                    "sprites".to_string(),
                    EnvConfig {
                        provider: EnvProviderConfig {
                            provider: "sprites".into(),
                            host_cache: true,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                ),
                (
                    "vercel".to_string(),
                    EnvConfig {
                        provider: EnvProviderConfig {
                            provider: "vercel".into(),
                            host_cache: true,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                ),
                (
                    "vps".to_string(),
                    EnvConfig {
                        provider: EnvProviderConfig {
                            provider: "hetzner".into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                ),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        let key_dir = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(key_dir.path()).unwrap();
        thegn_core::fsperm::write_owner_only_new(
            &key_dir.path().join("public-key"),
            PUBLIC_KEY.as_bytes(),
        )
        .unwrap();
        thegn_core::fsperm::write_owner_only_new(
            &key_dir.path().join("secret-key"),
            SECRET_KEY.as_bytes(),
        )
        .unwrap();
        let present = crate::nix_signing::install_key_status_in(key_dir.path());
        assert_eq!(present.name(), Some("thegn-0123456789abcdef-1"));
        let bridge = crate::bridge_sup::bridge_binary_path().is_some();
        let json = provider_cache_json_with(&cfg, Some(&present));
        assert_eq!(json["sprites"]["signer"], "thegn-0123456789abcdef-1");
        assert_eq!(json["sprites"]["signer_state"], "present");
        // Scopes are reported only when the cache is effective (bridge present).
        let scoped = |field: &str, needle: &str| {
            let value = json["sprites"][field].as_str().unwrap();
            if bridge {
                assert!(value.contains(needle), "{field}: {value}");
            } else {
                assert_eq!(value, "disabled", "{field}");
            }
        };
        scoped("scope", "installation-signed paths");
        scoped("closure_scope", "no per-worktree");
        scoped("sharing_scope", "checkpoints");
        assert_eq!(
            json["sprites"]["verification"],
            if bridge {
                "host cache serves installation-signed paths; Nix checks trusted signatures"
            } else {
                "Nix signatures required by default"
            }
        );
        assert_eq!(json["sprites"]["host_cache_effective"], bridge);
        assert_eq!(
            json["sprites"]["host_cache_admission_state"],
            if bridge {
                "configured and admitted"
            } else {
                "unavailable"
            }
        );
        assert!(
            json["sprites"]["selected_store"]
                .as_str()
                .unwrap()
                .contains("/nix/store")
        );
        assert_eq!(json["vercel"]["host_cache_effective"], false);
        assert_eq!(json["vercel"]["host_cache_admission_state"], "unavailable");
        let rendered = json.to_string();
        assert!(!rendered.contains("cHVibGlj"), "public key material leaked");
        assert!(!rendered.contains("c2VjcmV0"), "secret key material leaked");
        assert!(json["sprites"].get("require_sigs").is_some());
        assert!(json["vps"]["signer"].is_null());
        assert_eq!(json["vps"]["signer_state"], "unused");
        assert_eq!(json["vps"]["scope"], "disabled");
        assert_eq!(json["vps"]["require_sigs"], true);
        assert_eq!(json["vps"]["require_sigs_explicit"], false);

        let json = provider_cache_json_with(&cfg, Some(&InstallKeyStatus::Missing));
        assert!(json["sprites"]["signer"].is_null());
        assert_eq!(json["sprites"]["signer_state"], "missing");

        let invalid_dir = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(invalid_dir.path()).unwrap();
        thegn_core::fsperm::write_owner_only_new(
            &invalid_dir.path().join("public-key"),
            PUBLIC_KEY.as_bytes(),
        )
        .unwrap();
        let invalid_status = crate::nix_signing::install_key_status_in(invalid_dir.path());
        assert!(matches!(invalid_status, InstallKeyStatus::Invalid(_)));
        let invalid_json = provider_cache_json_with(&cfg, Some(&invalid_status)).to_string();
        let invalid_text = signer_line(
            &invalid_status,
            crate::nix_signing::host_cache_plan_facts(true, bridge, true),
        );
        assert!(!invalid_json.contains("cHVibGlj"));
        assert!(!invalid_json.contains("c2VjcmV0"));
        assert!(!invalid_text.contains("cHVibGlj"));
        assert!(!invalid_text.contains("c2VjcmV0"));

        assert!(
            signer_line(
                &present,
                crate::nix_signing::host_cache_plan_facts(true, bridge, true)
            )
            .contains("thegn-0123456789abcdef-1")
        );
        assert!(
            signer_line(
                &InstallKeyStatus::Missing,
                crate::nix_signing::host_cache_plan_facts(true, bridge, true)
            )
            .contains("signer: none ")
        );
        let invalid = signer_line(
            &InstallKeyStatus::Invalid("x".repeat(500)),
            crate::nix_signing::host_cache_plan_facts(true, bridge, true),
        );
        assert!(invalid.len() <= 300);
        assert!(invalid.contains("INVALID"));
    }

    #[test]
    fn provider_cache_signer_scope_and_require_sigs_cover_statuses_and_cache_switch() {
        use crate::nix_signing::InstallKeyStatus;
        use thegn_core::config::{EnvConfig, EnvProviderConfig};

        let statuses = [
            InstallKeyStatus::Present {
                name: "thegn-0123456789abcdef-1".into(),
            },
            InstallKeyStatus::Missing,
            InstallKeyStatus::Invalid("bad key".into()),
        ];
        let bridge = crate::bridge_sup::bridge_binary_path().is_some();
        for host_cache in [false, true] {
            for status in &statuses {
                let cfg = Config {
                    env: [(
                        "sprites".to_string(),
                        EnvConfig {
                            provider: EnvProviderConfig {
                                provider: "sprites".into(),
                                host_cache,
                                ..Default::default()
                            },
                            ..Default::default()
                        },
                    )]
                    .into_iter()
                    .collect(),
                    ..Default::default()
                };
                let plan = crate::nix_signing::host_cache_plan_facts(host_cache, bridge, true);
                let line = signer_line(status, plan);
                // The closure scope follows the effective plan (cache on, bridge
                // present), so a host without the bridge reports it disabled.
                assert!(line.contains(if plan.effective {
                    "closure: installation-signed paths"
                } else {
                    "closure: disabled"
                }));
                assert!(line.contains(if plan.require_sigs {
                    "require_sigs: yes (explicit)"
                } else {
                    "require_sigs: yes (nix default)"
                }));

                let json = provider_cache_json_with(&cfg, Some(status));
                let row = &json["sprites"];
                assert!(row.get("scope").is_some());
                assert!(row.get("closure_scope").is_some());
                assert!(row.get("sharing_scope").is_some());
                assert!(row.get("verification").is_some());
                assert!(row.get("require_sigs").is_some());
                assert_eq!(
                    row["scope"],
                    if plan.effective {
                        crate::nix_signing::HOST_CACHE_SCOPE
                    } else {
                        "disabled"
                    }
                );
                assert_eq!(row["require_sigs"], true);
                assert_eq!(row["require_sigs_explicit"], host_cache && bridge);
            }
        }
    }

    fn hard_link_test_supported() -> bool {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("probe");
        let linked = dir.path().join("probe-link");
        std::fs::write(&source, b"probe").unwrap();
        std::fs::hard_link(&source, &linked).unwrap();
        thegn_core::fsperm::extra_hard_links(&std::fs::symlink_metadata(&source).unwrap()) > 0
    }

    #[test]
    fn secret_hard_link_notes_find_sandbox_env_but_skip_single_link_vpn_files() {
        if !hard_link_test_supported() {
            return;
        }
        let state = tempfile::tempdir().unwrap();
        let sandbox_env = state.path().join("sandbox-env");
        std::fs::create_dir(&sandbox_env).unwrap();
        let vpn_container = state.path().join("vpn/c1");
        std::fs::create_dir_all(&vpn_container).unwrap();
        let secret = sandbox_env.join("x.env");
        std::fs::write(&secret, b"canary").unwrap();
        std::fs::hard_link(&secret, state.path().join("outside")).unwrap();
        std::fs::write(vpn_container.join("environment"), b"single").unwrap();

        let notes = secret_hard_link_notes(state.path());
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("x.env"));
        assert!(notes[0].contains("1 other hard link"));
    }

    #[test]
    fn secret_hard_link_notes_are_empty_without_state_entries() {
        assert!(secret_hard_link_notes(tempfile::tempdir().unwrap().path()).is_empty());
    }

    #[test]
    fn provider_cache_lifecycle_note_daytona_has_maintenance_line() {
        let _state = crate::testenv::IsolatedState::new();
        assert_eq!(
            provider_cache_lifecycle_note("daytona"),
            Some("               experimental: lifecycle not verified on a live account")
        );
        let maintenance = provider_maintenance_note("daytona").expect("daytona maintenance line");
        assert!(maintenance.contains("maintenance:"), "{maintenance}");
        assert!(maintenance.contains("daytona-v0"), "{maintenance}");
        for other in [
            "hetzner",
            "sprites",
            "fly",
            "machine0",
            "digitalocean",
            "custom",
        ] {
            assert_eq!(provider_maintenance_note(other), None, "{other}");
        }

        use thegn_core::config::{EnvConfig, EnvProviderConfig};
        let mut cfg = Config::default();
        cfg.env.insert(
            "daytona".into(),
            EnvConfig {
                provider: EnvProviderConfig {
                    provider: "daytona".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        assert_eq!(provider_cache_json(&cfg)["daytona"]["live_verified"], false);
    }

    #[test]
    fn provider_cache_lifecycle_note_does_not_call_stable_vercel_experimental() {
        let note = provider_cache_lifecycle_note("vercel").expect("live verification note");
        assert!(note.contains("lifecycle not verified"));
        assert!(!note.contains("experimental"));
        assert_eq!(provider_cache_lifecycle_note("sprites"), None);
        assert!(
            provider_cache_lifecycle_note("daytona")
                .unwrap()
                .contains("experimental")
        );
    }

    #[test]
    fn doctor_prints_reserved_backend_finding() {
        let errors = thegn_core::config_validate::validate_str("[sandbox]\nbackend = \"smol\"\n");
        let lines = reserved_backend_lines(errors.iter().map(String::as_str));
        assert_eq!(
            lines,
            ["sandbox backend \"smol\" is reserved: resolving via backend_chain"],
            "{errors:?}"
        );
        // Other findings are ignored.
        assert!(
            reserved_backend_lines(["ci.provider: ci provider \"drone\" is reserved"].into_iter())
                .is_empty()
        );
    }

    #[test]
    fn doctor_lists_each_configured_sandbox_escape_hatch() {
        let cfg: Config = toml::from_str(
            r#"
                [sandbox]
                enabled = false
                backend = "none"
                backend_chain = ["none"]
                isolation_floor = "off"
                profile = "open"
                mounts = ["/data:/data:ro"]
                env_passthrough = ["EXAMPLE_TOKEN"]
                [env.open.sandbox]
                profile = "open"
                backend = "none"
            "#,
        )
        .unwrap();
        let active = active_escape_hatches(&cfg).join("\n");
        for hatch in [
            "sandbox disabled",
            "host backend selected",
            "isolation floor disabled",
            "open sandbox profile",
            "additional sandbox mounts (1)",
            "sandbox environment passthrough (1)",
            "[env.open.sandbox] selects host execution",
            "[env.open.sandbox] selects the open profile",
        ] {
            assert!(active.contains(hatch), "missing {hatch}: {active}");
        }
    }

    #[test]
    fn network_rules_line_for_provider_env() {
        use thegn_core::config::{EnvConfig, EnvProviderConfig, PlacementMode, SandboxOverlay};
        // Hostname lists only matter with networking on; networking must be on.
        let base = thegn_core::config::SandboxConfig {
            network: thegn_core::config::Network::Nat,
            ..Default::default()
        };
        let env_for = |provider: &str| EnvConfig {
            placement: PlacementMode::Provider,
            provider: EnvProviderConfig {
                provider: provider.into(),
                ..Default::default()
            },
            sandbox: SandboxOverlay {
                network_allow: Some(vec!["github.com".into()]),
                ..Default::default()
            },
            ..Default::default()
        };
        let daytona = env_network_rules_line(&base, &env_for("daytona"))
            .expect("daytona lists are unenforced");
        assert!(daytona.contains("NOT enforced"), "{daytona}");
        assert!(daytona.contains("'daytona'"), "{daytona}");
        assert!(env_network_rules_line(&base, &env_for("sprites")).is_none());
        // No lists anywhere: nothing to report.
        let mut empty = env_for("daytona");
        empty.sandbox.network_allow = None;
        assert!(env_network_rules_line(&base, &empty).is_none());
        // A local env is reported by the global line, not here.
        let mut local = env_for("daytona");
        local.placement = PlacementMode::Local;
        assert!(env_network_rules_line(&base, &local).is_none());
    }

    #[test]
    fn network_rules_line_says_advisory_and_offline() {
        let blocked = thegn_core::config::SandboxConfig {
            network: thegn_core::config::Network::Nat,
            network_block: vec!["*".into()],
            ..Default::default()
        };
        let offline = network_rules_line(&blocked, Backend::Bwrap).unwrap();
        assert!(offline.contains("network_block contains `*`"));
        assert!(offline.contains("offline (network = none)"));

        let allowed = thegn_core::config::SandboxConfig {
            network: thegn_core::config::Network::Nat,
            network_allow: vec!["example.com".into()],
            ..Default::default()
        };
        let note = network_rules_line(&allowed, Backend::Bwrap).unwrap();
        assert!(note.contains("are advisory"), "{note}");
        assert!(
            note.contains("no backend enforces hostname rules"),
            "{note}"
        );
        assert!(!note.contains("DNS-only"), "{note}");
        assert!(
            network_rules_line(
                &thegn_core::config::SandboxConfig::default(),
                Backend::Bwrap
            )
            .is_none()
        );
    }

    #[test]
    fn git_metadata_linked_worktree_on_bwrap_and_oci_is_shared_read_write() {
        let worktree = std::path::Path::new("/w/feat");
        let common = std::path::Path::new("/repo/.git");
        for backend in [Backend::Bwrap, Backend::Podman] {
            let exposure = git_metadata_exposure(
                backend,
                FileAccess::WorktreePlusCaches,
                Some(worktree),
                Some(common),
            );
            assert_eq!(
                exposure,
                GitMetadataExposure::SharedReadWrite {
                    common_dir: common.to_path_buf(),
                }
            );
            let line = git_metadata_line(&exposure, SandboxGitMode::Full);
            assert!(line.contains("read-write"));
            assert!(line.contains("hooks"));
            let line = git_metadata_line(&exposure, SandboxGitMode::CommitOnly);
            assert!(line.contains("read-only except the lane's refs/objects/worktree metadata"));
            assert!(!line.contains("read-write"));
        }
    }

    #[test]
    fn git_metadata_main_checkout_is_inside_worktree() {
        let worktree = std::path::Path::new("/w/main");
        let common = worktree.join(".git");
        assert_eq!(
            git_metadata_exposure(
                Backend::Bwrap,
                FileAccess::WorktreePlusCaches,
                Some(worktree),
                Some(&common),
            ),
            GitMetadataExposure::InsideWorktree
        );
    }

    #[test]
    fn git_metadata_host_backends_and_full_access_report_host_filesystem() {
        let worktree = std::path::Path::new("/w/main");
        let common = worktree.join(".git");
        for (backend, file_access) in [
            (Backend::Systemd, FileAccess::Worktree),
            (Backend::None, FileAccess::Worktree),
            (Backend::Bwrap, FileAccess::All),
            (Backend::Bwrap, FileAccess::Host),
        ] {
            assert_eq!(
                git_metadata_exposure(backend, file_access, Some(worktree), Some(&common),),
                GitMetadataExposure::HostFilesystem
            );
        }
        assert!(
            git_metadata_line(
                &GitMetadataExposure::HostFilesystem,
                SandboxGitMode::default()
            )
            .contains("host filesystem")
        );
    }

    #[test]
    fn git_metadata_none_access_unmodelled_and_no_repo() {
        let worktree = std::path::Path::new("/w/feat");
        let common = std::path::Path::new("/repo/.git");
        assert_eq!(
            git_metadata_exposure(
                Backend::Bwrap,
                FileAccess::None,
                Some(worktree),
                Some(common),
            ),
            GitMetadataExposure::NotMounted
        );
        assert_eq!(
            git_metadata_exposure(
                Backend::Wsl,
                FileAccess::Worktree,
                Some(worktree),
                Some(common),
            ),
            GitMetadataExposure::Unmodelled
        );
        assert_eq!(
            git_metadata_exposure(Backend::Bwrap, FileAccess::Worktree, None, Some(common)),
            GitMetadataExposure::NotInRepository
        );
        assert_eq!(
            git_metadata_exposure(Backend::Bwrap, FileAccess::Worktree, Some(worktree), None),
            GitMetadataExposure::NotInRepository
        );
        let json = git_metadata_json(
            &GitMetadataExposure::SharedReadWrite {
                common_dir: common.to_path_buf(),
            },
            SandboxGitMode::Full,
        );
        assert_eq!(json["exposure"], "shared_read_write");
        assert_eq!(json["path"], "/repo/.git");
        assert!(
            json["detail"]
                .as_str()
                .unwrap()
                .contains("hooks and refs writable")
        );
    }

    #[test]
    fn git_metadata_sandbox_json_reports_disabled_host_filesystem() {
        let cfg = Config {
            sandbox: thegn_core::config::SandboxConfig {
                enabled: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let value = sandbox_json(&cfg);
        assert_eq!(value["git_metadata"]["exposure"], "host_filesystem");
        assert!(
            value["git_metadata"]["detail"]
                .as_str()
                .unwrap()
                .contains("host filesystem")
        );
    }

    #[test]
    fn containment_line_for_each_case() {
        use thegn_core::sandbox_floor::Containment;
        assert!(containment_line(Containment::Disabled).contains("enabled = false"));
        let uncontained = containment_line(Containment::Uncontained);
        assert!(uncontained.contains("NOT CONTAINED"));
        assert!(uncontained.contains(thegn_core::sandbox_floor::NO_BACKEND_MARKER));
        assert!(uncontained.contains("run on host"));
        assert_eq!(
            containment_line(Containment::Contained(IsolationClass::SharedKernel)),
            "  containment   contained at `shared-kernel`"
        );
        assert!(containment_line(Containment::ProviderManaged).contains("provider-managed"));
    }

    #[test]
    fn file_access_line_systemd_worktree_not_enforced_and_bwrap_none() {
        let line = file_access_line(FileAccess::Worktree, Backend::Systemd)
            .expect("systemd does not enforce a private worktree root");
        assert!(line.contains("requested `worktree` — NOT ENFORCED on systemd"));
        assert!(line.contains("host root (ProtectSystem/ProtectHome hardening only)"));
        assert_eq!(file_access_line(FileAccess::None, Backend::Bwrap), None);
    }

    #[test]
    fn sandbox_json_reports_containment_and_file_access() {
        use thegn_core::config::{IsolationFloor, OnFloorMiss, SandboxBackend, SandboxConfig};
        let cfg = Config {
            sandbox: SandboxConfig {
                backend: SandboxBackend::None,
                file_access: FileAccess::Worktree,
                isolation_floor: Some(IsolationFloor::Off),
                on_floor_miss: OnFloorMiss::Fail,
                ..SandboxConfig::default()
            },
            ..Config::default()
        };
        let value = sandbox_json_with(&cfg, Backend::None, IsolationClass::HostProcess);
        assert_eq!(value["containment"], "not-contained");
        assert_eq!(value["isolation_floor"], "off");
        assert_eq!(value["isolation_floor_source"], "configured");
        assert!(!value["file_access_enforced"].as_bool().unwrap());
        assert!(value["containment"].is_string());
        assert!(value["file_access_enforced"].is_boolean());

        let contained = sandbox_json_with(&cfg, Backend::Bwrap, IsolationClass::SharedKernel);
        assert_eq!(contained["containment"], "contained:shared-kernel");
        assert!(contained["file_access_enforced"].as_bool().unwrap());

        let defaults = Config::default();
        let value = sandbox_json_with(&defaults, Backend::Bwrap, IsolationClass::SharedKernel);
        assert_eq!(value["isolation_floor"], "shared-kernel");
        assert_eq!(value["isolation_floor_source"], "default");
        assert_eq!(value["on_floor_miss"], "fail");
    }

    #[test]
    fn sandbox_json_reports_network_rules_note() {
        let cfg = Config {
            sandbox: thegn_core::config::SandboxConfig {
                network: thegn_core::config::Network::Nat,
                network_allow: vec!["example.com".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let report = sandbox_json_with(&cfg, Backend::Bwrap, IsolationClass::SharedKernel);
        assert!(
            report["network_rules"]
                .as_str()
                .unwrap()
                .contains("are advisory")
        );

        let default_cfg = Config::default();
        let default_report =
            sandbox_json_with(&default_cfg, Backend::Bwrap, IsolationClass::SharedKernel);
        assert!(default_report["network_rules"].is_null());
    }

    #[test]
    fn isolation_report_json_has_requested_resolved_enforced() {
        let cfg = Config::default();
        let contained =
            sandbox_json_with(&cfg, Backend::Bwrap, IsolationClass::SharedKernel)["isolation"]
                .clone();
        assert_eq!(contained["requested"]["isolation_floor"], "shared-kernel");
        assert_eq!(contained["requested"]["isolation_floor_source"], "default");
        assert_eq!(contained["resolved"]["class"], "shared-kernel");
        assert_eq!(contained["requested"]["network"], "nat");
        assert_eq!(contained["resolved"]["network"], "nat");
        assert_eq!(contained["enforced"]["network"], "nat");
        assert_eq!(contained["enforced"]["floor"], "met");

        let uncontained =
            sandbox_json_with(&cfg, Backend::None, IsolationClass::HostProcess)["isolation"]
                .clone();
        assert_eq!(uncontained["enforced"]["floor"], "missed-refuse");
        assert_eq!(uncontained["enforced"]["containment"], "not-contained");
        assert_eq!(uncontained["enforced"]["network"], "host");

        let provider =
            sandbox_json_with(&cfg, Backend::None, IsolationClass::ProviderManaged)["isolation"]
                .clone();
        assert_eq!(
            provider["enforced"]["floor"],
            "provider-managed (unverified)"
        );
        assert_eq!(
            provider["enforced"]["network"],
            "provider-managed (unverified)"
        );
    }

    #[test]
    fn isolation_report_lines_name_each_layer() {
        let cfg = Config::default();
        let report = thegn_core::sandbox_floor::isolation_report(
            &cfg.sandbox,
            Backend::Bwrap,
            IsolationClass::SharedKernel,
            IsolationClass::SharedKernel,
        );
        let lines = isolation_lines(&report);
        assert!(lines[0].starts_with("  requested"));
        assert!(lines[0].contains("floor `shared-kernel` (default, on miss: fail)"));
        assert!(lines[1].starts_with("  resolved"));
        assert!(lines[1].contains("`bwrap` at `shared-kernel`"));
        assert!(lines[1].contains("network `nat`"));
        assert!(lines[2].starts_with("  enforced"));
        assert!(lines[2].contains("floor: met; containment: contained:shared-kernel"));
        assert!(lines[2].contains("network: nat"));

        let uncontained = thegn_core::sandbox_floor::isolation_report(
            &cfg.sandbox,
            Backend::None,
            IsolationClass::HostProcess,
            IsolationClass::HostProcess,
        );
        let uncontained_lines = isolation_lines(&uncontained);
        assert!(uncontained_lines[2].contains("floor: missed-refuse; containment: not-contained"));

        let provider = thegn_core::sandbox_floor::isolation_report(
            &cfg.sandbox,
            Backend::None,
            IsolationClass::ProviderManaged,
            IsolationClass::ProviderManaged,
        );
        let provider_lines = isolation_lines(&provider);
        assert!(provider_lines[2].contains("provider-managed (unverified)"));
    }

    #[test]
    fn doctor_shared_kernel_floor_miss_names_a_macos_remedy() {
        let cfg = Config::default();
        let thegn_core::sandbox_floor::FloorDecision::Fail(miss) =
            thegn_core::sandbox_floor::decide(
                thegn_core::sandbox_floor::floor_in_force(&cfg.sandbox, false),
                thegn_core::sandbox_floor::miss_policy_in_force(&cfg.sandbox),
                IsolationClass::HostProcess,
                IsolationClass::HostProcess,
            )
        else {
            panic!("expected a fail-closed sandbox-floor miss");
        };

        let row = floor_miss_line(&miss, true, true);
        assert!(row.contains("MISSED (would refuse to launch)"), "{row}");
        assert!(row.contains("Apple `container`"), "{row}");
        assert!(row.contains("brew install container"), "{row}");
        assert!(row.contains("podman machine start"), "{row}");
        assert!(row.contains("Docker Desktop"), "{row}");
        assert!(!row.contains("bwrap"), "{row}");
    }

    #[test]
    fn iroh_reach_json_reports_the_build() {
        let report = channel_json();
        let expected = if thegn_svc::iroh_reach::BUILT {
            "built"
        } else {
            "not built"
        };
        assert_eq!(report["iroh_reach"], expected);
    }

    #[test]
    fn iroh_reach_json_key_is_present() {
        assert!(channel_json().get("iroh_reach").is_some());
    }

    #[test]
    fn channel_json_lists_every_feature() {
        let report = channel_json();
        let features = report["features"].as_object().expect("features map");
        assert_eq!(features.len(), thegn_core::channel::Feature::ALL.len());
        for f in thegn_core::channel::Feature::ALL {
            assert!(features.contains_key(f.id()), "missing {}", f.id());
        }
    }

    #[test]
    fn programme_features_read_not_yet_implemented() {
        use thegn_core::channel::{Channel, Feature};
        for f in Feature::PROGRAMME {
            let stable = feature_state_line(f, Channel::Stable);
            assert!(
                stable.starts_with("disabled (dev-only); experimental, not yet implemented"),
                "{f}: {stable}"
            );
            assert!(feature_state_line(f, Channel::Dev).starts_with("enabled;"));
        }
        assert!(
            feature_state_line(Feature::SandboxBackends, Channel::Stable)
                .contains("built-in podman, docker, apple and bwrap backends are unaffected")
        );
        // Remote offload is stable (THE-2633).
        for f in [Feature::Remote, Feature::Providers, Feature::Placement] {
            assert_eq!(feature_state_line(f, Channel::Stable), "enabled", "{f}");
        }
        assert_eq!(
            feature_state_line(Feature::Lead, Channel::Stable),
            "disabled (dev-only)"
        );
        assert_eq!(
            feature_state_line(Feature::Providers, Channel::Dev),
            "enabled"
        );
    }

    #[test]
    fn headless_handoff_json_reports_support_and_reason() {
        let supported = thegn_core::agent_task::HeadlessCapability::new(None);
        assert_eq!(
            headless_handoff_json(&supported),
            serde_json::json!({
                "supported": true,
                "reason": null,
                "task_kinds": [
                    {
                        "kind": "merge_conflict",
                        "supported": true,
                        "reason_code": null,
                        "reason": null
                    },
                    {
                        "kind": "gate_failure",
                        "supported": true,
                        "reason_code": null,
                        "reason": null
                    },
                    {
                        "kind": "pr_ci_failure",
                        "supported": true,
                        "reason_code": null,
                        "reason": null
                    },
                    {
                        "kind": "pr_conflict",
                        "supported": true,
                        "reason_code": null,
                        "reason": null
                    },
                    {
                        "kind": "pr_review",
                        "supported": true,
                        "reason_code": null,
                        "reason": null
                    },
                    {
                        "kind": "issue",
                        "supported": true,
                        "reason_code": null,
                        "reason": null
                    }
                ]
            })
        );
        let _unsupported = crate::agent_run::force_headless_unsupported();
        let unsupported = headless_handoff_json(&crate::agent_run::headless_capability());
        assert!(!unsupported["supported"].as_bool().unwrap());
        assert_eq!(
            unsupported["reason"],
            concat!(
                "headless agent handoff is not supported on this platform (THE-235); ",
                "held, no attempt spent"
            )
        );
        let kinds = unsupported["task_kinds"].as_array().unwrap();
        assert_eq!(
            kinds.len(),
            thegn_core::agent_task::HEADLESS_TASK_KINDS.len()
        );
        for (row, expected_id) in kinds.iter().zip([
            "merge_conflict",
            "gate_failure",
            "pr_ci_failure",
            "pr_conflict",
            "pr_review",
            "issue",
        ]) {
            assert_eq!(row["kind"], expected_id);
            assert_eq!(row["supported"], false);
            assert_eq!(row["reason_code"], "unsupported_headless_platform");
            assert_eq!(row["reason"], unsupported["reason"]);
        }
    }

    #[test]
    fn doctor_json_carries_headless_agent_handoff() {
        let report = doctor_json(&Config::default());
        assert!(
            report["headless_agent_handoff"]["supported"]
                .as_bool()
                .is_some()
        );
    }

    #[test]
    fn admission_routes_json_lists_every_audit_route() {
        let value = sandbox_json_with(
            &Config::default(),
            Backend::None,
            IsolationClass::HostProcess,
        );
        let routes = value["admission_routes"]
            .as_array()
            .expect("admission_routes is an array");
        assert_eq!(routes.len(), 13);
        for route in routes {
            assert!(route["id"].as_str().is_some());
            assert!(route["route"].as_str().is_some());
            assert!(route["status"].as_str().is_some());
            assert!(route["path"].as_str().is_some());
        }
        assert_eq!(
            routes
                .iter()
                .map(|route| (
                    route["id"].as_str().expect("route id is a string"),
                    route["status"].as_str().expect("route status is a string"),
                ))
                .collect::<Vec<_>>(),
            crate::sandbox_admission::LAUNCH_ROUTES
                .iter()
                .map(|route| (route.id, route.status.as_str()))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn daemon_health_finds_a_daemon_registered_under_the_hashed_scope() {
        use thegn_core::store::ControlStore as _;

        let _state = thegn_core::testenv::IsolatedState::new();
        let db = Db::open().expect("create isolated db");
        let now = crate::daemon::now_ms();
        db.put_daemon(&thegn_core::store::DaemonRow {
            daemon_id: "doctor-hashed-scope".into(),
            pid: 1,
            scope: crate::daemon::scope_key(),
            endpoint: "/nonexistent/sock".into(),
            tcp_addr: None,
            control_origin: None,
            hostname: "h".into(),
            version: "9.9.9-hashed".into(),
            started_at: now,
            heartbeat_at: now,
        })
        .expect("write daemon row");
        drop(db);

        assert_eq!(
            daemon_health(&Config::default()),
            ("reachable", Some("9.9.9-hashed".to_string()))
        );
    }

    #[test]
    fn daemon_channel_line_covers_every_daemon_state() {
        use thegn_core::channel::Channel;
        assert_eq!(daemon_channel_line(Channel::Dev, None), "not running");
        assert_eq!(
            daemon_channel_line(Channel::Dev, Some(None)),
            "unknown (older daemon)"
        );
        assert_eq!(
            daemon_channel_line(Channel::Dev, Some(Some("dev"))),
            "dev (matches)"
        );
        assert_eq!(
            daemon_channel_line(Channel::Stable, Some(Some("stable"))),
            "stable (matches)"
        );
        assert_eq!(
            daemon_channel_line(Channel::Dev, Some(Some("stable"))),
            "stable — MISMATCH: this CLI is dev; restart the daemon from the dev instance (`thegn --instance dev daemon stop`, then rerun) or after setting channel = \"dev\" in the instance's config.toml"
        );
        assert_eq!(
            daemon_channel_line(Channel::Stable, Some(Some("dev"))),
            "dev (this CLI is stable)"
        );
    }

    #[test]
    fn doctor_db_sections_never_create_the_state_db() {
        let state = thegn_core::testenv::IsolatedState::new();

        assert_eq!(
            daemon_health(&Config::default()),
            ("no daemon registered", None)
        );
        assert_eq!(worktree_identity_json()["state_db"], "no database yet");
        assert!(lifecycle_hooks_json(&Config::default()).is_object());
        assert!(toolchain_json(&Config::default()).is_object());

        assert!(
            !state.state_home().join("thegn/thegn.db").exists()
                && !state.state_home().join("thegn").exists(),
            "doctor must not create the state DB"
        );
    }

    #[test]
    fn doctor_db_older_schema_is_reported_and_not_migrated() {
        let state = thegn_core::testenv::IsolatedState::new();
        drop(Db::open().expect("create isolated db"));
        let path = state.state_home().join("thegn/thegn.db");
        let conn = rusqlite::Connection::open(&path).expect("open isolated db");
        conn.pragma_update(None, "user_version", thegn_core::db::SCHEMA_VERSION - 1)
            .expect("lower isolated db schema version");
        drop(conn);

        let report = worktree_identity_json();
        let _health = daemon_health(&Config::default());

        assert_eq!(
            thegn_core::db::on_disk_schema_version(),
            Some(thegn_core::db::SCHEMA_VERSION - 1),
            "doctor must not migrate"
        );
        let state_db = report["state_db"].as_str().expect("state_db is a string");
        assert!(
            state_db.starts_with("not read: db v")
                && state_db.contains("migrates on the next thegn start"),
            "older schema must be reported as not read until the next thegn start: {state_db}"
        );
    }

    #[test]
    fn calendar_diagnostics_json_never_creates_the_state_db() {
        let state = thegn_core::testenv::IsolatedState::new();

        let report = calendar_diagnostics_json(&Config::default());

        assert_eq!(report["state_db"], "no database yet");
        assert_eq!(report["accounts"].as_array().unwrap().len(), 0);
        assert!(!state.state_home().join("thegn/thegn.db").exists());
        assert!(!state.state_home().join("thegn").exists());
    }

    #[test]
    fn calendar_diagnostics_json_reports_configured_accounts_only() {
        use thegn_core::store::{CalendarDiagnosticCounts, CalendarStore as _};

        let _state = thegn_core::testenv::IsolatedState::new();
        let db = Db::open().expect("create isolated db");
        db.put_calendar_diagnostics(
            "work",
            &CalendarDiagnosticCounts {
                quarantined_events: 2,
                ..Default::default()
            },
        )
        .unwrap();
        db.put_calendar_diagnostics(
            "gone",
            &CalendarDiagnosticCounts {
                other: 1,
                ..Default::default()
            },
        )
        .unwrap();
        drop(db);
        let mut cfg = Config::default();
        cfg.calendar
            .accounts
            .push(thegn_core::config_calendar::CalendarAccount {
                name: "work".into(),
                ..Default::default()
            });

        let report = calendar_diagnostics_json(&cfg);

        assert_eq!(report["state_db"], "ok");
        let accounts = report["accounts"].as_array().unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0]["account"], "work");
        assert_eq!(accounts[0]["quarantined_events"], 2);
    }

    // Keep the writer connection open so its committed row remains represented
    // by the WAL/SHM pair while doctor opens its separate read-only connection.
    #[test]
    fn doctor_db_reads_rows_still_in_the_wal() {
        use thegn_core::store::ControlStore as _;

        let state = thegn_core::testenv::IsolatedState::new();
        let db = Db::open().expect("create isolated db");
        db.put_daemon(&thegn_core::store::DaemonRow {
            daemon_id: "doctor-test".into(),
            pid: 1,
            scope: "elsewhere".into(),
            endpoint: "/nonexistent/sock".into(),
            tcp_addr: None,
            control_origin: None,
            hostname: "h".into(),
            version: "9.9.9-test".into(),
            started_at: 1,
            heartbeat_at: 1,
        })
        .expect("write daemon row");

        assert_eq!(
            daemon_health(&Config::default()).1,
            Some("9.9.9-test".to_string()),
            "doctor must see daemon rows committed only to the live WAL"
        );
        let wal = state.state_home().join("thegn/thegn.db-wal");
        assert!(
            std::fs::metadata(&wal).is_ok_and(|metadata| metadata.len() > 0),
            "the live WAL must remain present and nonempty while the writer DB is open"
        );
        drop(db);
    }

    #[test]
    fn vercel_doctor_rows_never_carry_token_text_and_json_matches_text() {
        use thegn_core::config::{EnvProviderConfig, ModelCredentials};
        // A JWT-shaped (OIDC) fixture token.
        let token = "eyJhbGciOiJSUzI1NiJ9.eyJleHAiOjQxMDI0NDQ4MDB9.c2lnLXNlY3JldC1ib2R5";
        let pc = EnvProviderConfig {
            provider: "vercel".into(),
            model_credentials: ModelCredentials::Upload,
            ..Default::default()
        };
        let row = vercel_row("vx", &pc, Some(token), 1_700_000_000);
        assert_eq!(row["model_credentials"], "upload");
        assert!(row["leaves_machine"].is_string());
        assert!(row["token_kind"].is_string());
        let report = serde_json::json!({ "envs": [row], "unpulled": 2 });
        let rendered = format!("{report}\n{}", vercel_lines(&report).join("\n"));
        assert!(!rendered.contains(token));
        assert!(!rendered.contains("c2lnLXNlY3JldC1ib2R5"));
        assert!(rendered.contains("model credentials upload"));
        assert!(rendered.contains("results not pulled: 2"));
        assert!(rendered.contains("thegn env pull --worktree <path>"));
        assert!(rendered.contains("thegn env down --worktree <path>"));
        // No token resolved: reported as such, still no failure.
        let none = vercel_row("vx", &pc, None, 0);
        assert!(none["token_kind"].is_null());
    }

    #[test]
    fn vercel_doctor_section_is_silent_without_a_vercel_env() {
        let report = vercel_json(&Config::default());
        assert_eq!(report["unpulled"], 0);
        assert!(vercel_lines(&report).is_empty());
    }

    #[test]
    fn doctor_flags_control_characters_in_path_settings() {
        let mut cfg = Config {
            worktrees_dir: "/tmp/$(touch marker)\nnext".into(),
            workspaces_dir: "/tmp/projects\r".into(),
            ..Config::default()
        };
        cfg.stats.disk_path = "/tmp/disk\u{001b}".into();
        cfg.repo_roots = vec!["/tmp/repo\troot".into(), "/tmp/clean".into()];

        let warnings = path_setting_warnings(&cfg);
        assert_eq!(warnings.len(), 4);
        assert!(warnings[0].contains("worktrees_dir"));
        assert!(warnings[0].contains("\\n"));
        assert!(warnings[0].contains("$(touch marker)"));
        assert!(warnings[0].contains("remove them from the path"));
        assert!(warnings[1].contains("projects_dir"));
        assert!(warnings[2].contains("stats.disk_path"));
        assert!(warnings[3].contains("repo_roots[0]"));
        let json_warnings = path_setting_warnings_json(&cfg);
        assert_eq!(json_warnings.as_array().unwrap().len(), 4);
        assert!(json_warnings[0].as_str().unwrap().contains("\\n"));
        assert_eq!(
            escape_path_display("/tmp/path\nwith\tcontrols"),
            "/tmp/path\\nwith\\tcontrols"
        );

        let clean = path_setting_warnings(&Config::default());
        assert!(clean.is_empty());
    }

    fn strict_fixture(name: &str) -> &'static str {
        match name {
            "healthy" => include_str!("fixtures/doctor-strict-healthy.json"),
            "no-backend" => include_str!("fixtures/doctor-strict-no-backend.json"),
            "update-available" => include_str!("fixtures/doctor-strict-update-available.json"),
            "ssh-no-persistence" => include_str!("fixtures/doctor-strict-ssh-no-persistence.json"),
            "daemon-mismatch" => include_str!("fixtures/doctor-strict-daemon-mismatch.json"),
            _ => unreachable!("fixture name is fixed by the test"),
        }
    }

    fn assert_strict_fixture(name: &str, report: serde_json::Value, exit_code: i32) {
        let fixture = strict_fixture(name).replace("__CLIENT_VERSION__", env!("CARGO_PKG_VERSION"));
        let expected: serde_json::Value =
            serde_json::from_str(&fixture).expect("strict fixture is valid JSON");
        assert_eq!(report, expected, "{name}");
        let strict = report.get("strict").unwrap_or(&report);
        assert_eq!(strict_exit_code(strict), exit_code, "{name}");
        assert_eq!(
            strict_exit_code(strict),
            if exit_code == 0 {
                crate::cmd::EXIT_OK
            } else {
                crate::cmd::EXIT_ERROR
            },
            "{name} command exit mapping"
        );
        assert_eq!(strict_result(strict).is_ok(), exit_code == 0, "{name}");
    }

    #[test]
    fn strict_healthy_snapshot_exits_zero() {
        let mut cfg = Config::default();
        cfg.sandbox.enabled = false;
        let violations = strict_violations(
            &cfg,
            false,
            IsolationClass::HostProcess,
            "no daemon registered",
            None,
            &serde_json::json!([]),
        );
        assert_strict_fixture("healthy", strict_json_from_violations(violations), 0);
    }

    #[test]
    fn strict_no_backend_and_floor_miss_snapshot_exits_one() {
        let mut cfg = Config::default();
        cfg.sandbox.enabled = true;
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::Auto;
        cfg.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::SharedKernel);
        let violations = strict_violations(
            &cfg,
            false,
            IsolationClass::HostProcess,
            "no daemon registered",
            None,
            &serde_json::json!([]),
        );
        assert_strict_fixture("no-backend", strict_json_from_violations(violations), 1);
    }

    #[test]
    fn strict_update_available_snapshot_stays_healthy() {
        let mut cfg = Config::default();
        cfg.sandbox.enabled = false;
        let violations = strict_violations(
            &cfg,
            false,
            IsolationClass::HostProcess,
            "no daemon registered",
            None,
            &serde_json::json!([]),
        );
        let report = serde_json::json!({
            "update": {
                "available": "thegn 9.9.9 is available",
                "version": "9.9.9",
                "upgrade": "thegn update",
            },
            "strict": strict_json_from_violations(violations),
        });
        assert_strict_fixture("update-available", report, 0);
    }

    #[test]
    fn strict_ssh_without_dtach_or_mosh_snapshot_exits_one() {
        let mut cfg = Config::default();
        cfg.sandbox.enabled = false;
        let violations = strict_violations(
            &cfg,
            false,
            IsolationClass::HostProcess,
            "no daemon registered",
            None,
            &serde_json::json!([{
                "source": "env",
                "name": "example",
                "transport": "ssh",
                "dtach": "absent",
                "mosh_server": "absent",
                "mosh_client": "absent",
                "reachable": true,
                "verified": true,
                "status": "not_persistent",
            }]),
        );
        assert_strict_fixture(
            "ssh-no-persistence",
            strict_json_from_violations(violations),
            1,
        );
    }

    #[test]
    fn strict_unreachable_ssh_is_unknown_and_does_not_fail() {
        let mut cfg = Config::default();
        cfg.sandbox.enabled = false;
        let violations = strict_violations(
            &cfg,
            false,
            IsolationClass::HostProcess,
            "no daemon registered",
            None,
            &serde_json::json!([{
                "source": "env",
                "name": "example-host",
                "transport": "ssh",
                "dtach": "unreachable (ssh transport failed)",
                "mosh_server": "unreachable (ssh transport failed)",
                "mosh_client": "absent",
                "reachable": false,
                "verified": false,
                "status": "unverified",
            }]),
        );
        assert_strict_fixture("healthy", strict_json_from_violations(violations), 0);
    }

    #[test]
    fn strict_daemon_version_mismatch_snapshot_exits_one() {
        let mut cfg = Config::default();
        cfg.sandbox.enabled = false;
        let violations = strict_violations(
            &cfg,
            false,
            IsolationClass::HostProcess,
            "reachable",
            Some("0.0.0"),
            &serde_json::json!([]),
        );
        assert_strict_fixture(
            "daemon-mismatch",
            strict_json_from_violations(violations),
            1,
        );
    }

    #[test]
    fn ssh_persistence_uses_transport_and_ssh_fallback() {
        assert_eq!(
            ssh_persistence_status(false, RuntimeProbe::Absent, false, RuntimeProbe::Present),
            "not_persistent",
            "a remote mosh-server cannot keep a plain SSH pane alive"
        );
        assert_eq!(
            ssh_persistence_status(true, RuntimeProbe::Absent, true, RuntimeProbe::Present),
            "persistent"
        );
        assert_eq!(
            ssh_persistence_status(true, RuntimeProbe::Absent, false, RuntimeProbe::Present),
            "not_persistent",
            "without the local mosh client the pane falls back to SSH, which needs dtach"
        );
    }

    #[test]
    fn unverified_ssh_and_schema_mismatch_are_explicit() {
        assert_eq!(
            ssh_persistence_status(
                true,
                RuntimeProbe::Unreachable,
                false,
                RuntimeProbe::Unreachable
            ),
            "unverified"
        );
        assert!(daemon_schema_mismatch_state(true).starts_with("unverified (live daemon endpoint"));
        assert!(
            daemon_schema_mismatch_state(false).starts_with("unverified (state DB schema differs")
        );
        let cfg = Config::default();
        let violations = strict_violations(
            &cfg,
            false,
            IsolationClass::HostProcess,
            daemon_schema_mismatch_state(true),
            None,
            &serde_json::json!([]),
        );
        assert!(
            violations
                .iter()
                .any(|violation| violation.check == "daemon_version")
        );
    }

    #[test]
    fn selected_backend_skips_floor_miss_and_degraded_oci_runtime() {
        use thegn_core::sandbox_support::{BackendState, BackendSupport};
        let mut cfg = Config::default();
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::Auto;
        cfg.sandbox.backend_chain = vec!["jobobject".into(), "podman".into()];
        cfg.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::SharedKernel);
        let report = vec![
            BackendSupport {
                backend: Backend::WinJobObject,
                name: "jobobject".into(),
                state: BackendState::Ready,
                isolation: Some(IsolationClass::HostProcess),
                remedy: None,
                caveat: None,
            },
            BackendSupport {
                backend: Backend::Podman,
                name: "podman".into(),
                state: BackendState::Ready,
                isolation: Some(IsolationClass::SharedKernel),
                remedy: None,
                caveat: None,
            },
        ];
        let (selected, _) = effective_first_ready_with(&cfg, &report, |_| false);
        assert_eq!(selected, Backend::Podman);

        cfg.sandbox.backend_chain =
            vec![thegn_core::config::SandboxBackend::Podman.as_str().into()];
        cfg.sandbox.oci_runtime = "krun".into();
        cfg.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::GuestKernel);
        let (selected, actual) = effective_first_ready_with(&cfg, &report[1..], |_| false);
        assert_eq!(selected, Backend::None);
        assert_eq!(actual, IsolationClass::HostProcess);
    }

    #[test]
    fn default_usage_gauge_is_local_only_without_network_consent() {
        let cfg = Config::default();
        assert_eq!(
            usage_gauge_json(&cfg),
            serde_json::json!({
                "enabled": true,
                "opted_in": false,
                "allow_network": false,
                "readiness": "local_only",
            })
        );
        let mut disabled = Config::default();
        disabled.usage.enabled = false;
        assert_eq!(
            usage_gauge_json(&disabled),
            serde_json::json!({
                "enabled": false,
                "opted_in": false,
                "allow_network": false,
                "readiness": "disabled",
            })
        );
        let mut opted_in = cfg;
        opted_in.usage.enabled = true;
        opted_in.usage.allow_network = true;
        assert_eq!(usage_gauge_json(&opted_in)["readiness"], "network_opted_in");
    }

    #[test]
    fn legacy_remote_placement_and_bridge_applicability_are_reported() {
        let mut cfg = Config::default();
        assert!(!bridge_required_for_launch(&cfg));
        assert!(bridge_violation(false, "absent").is_none());
        assert!(sandbox_remote_placement(&cfg).is_none());
        cfg.sandbox.remote.host = "build-host-1".into();
        let placement =
            sandbox_remote_placement(&cfg).expect("legacy remote is a launch placement");
        assert!(matches!(placement, Placement::Ssh(_)));
        assert!(bridge_required_for_launch(&cfg));
        let inherited = thegn_core::config::EnvConfig {
            placement: thegn_core::config::PlacementMode::Ssh,
            ..Default::default()
        };
        cfg.env.insert("inherited".into(), inherited);
        let inventory = ssh_persistence_unverified(&cfg);
        assert!(
            inventory
                .as_array()
                .unwrap()
                .iter()
                .any(|row| { row["source"] == "sandbox.remote" && row["name"] == "default" })
        );
        assert!(
            inventory
                .as_array()
                .unwrap()
                .iter()
                .any(|row| { row["source"] == "env" && row["name"] == "inherited" })
        );
        assert_eq!(
            bridge_violation(true, "absent").map(|v| v.check),
            Some("resident_bridge")
        );
        assert!(bridge_violation(true, "present").is_none());
    }

    #[test]
    fn invalid_env_ssh_destination_is_dropped_before_probe_construction() {
        let mut cfg = Config::default();
        let mut env = thegn_core::config::EnvConfig {
            placement: thegn_core::config::PlacementMode::Ssh,
            ..Default::default()
        };
        env.ssh.host = "-oProxyCommand=id".into();
        cfg.env.insert("bad-target".into(), env);
        assert!(ssh_env_placements(&cfg).is_empty());
    }

    #[test]
    fn invalid_named_host_env_ssh_destination_is_dropped_before_probe_construction() {
        // `host = "<undefined>"` falls back to the env's inline ssh table.
        let mut cfg = Config::default();
        let mut env = thegn_core::config::EnvConfig {
            placement: thegn_core::config::PlacementMode::Ssh,
            host: "undefined-host".into(),
            ..Default::default()
        };
        env.ssh.host = "-oProxyCommand=id".into();
        cfg.env.insert("bad-fallback".into(), env);
        assert!(ssh_env_placements(&cfg).is_empty());

        // A defined `[host.*]` whose destination is an ssh option is dropped too.
        let cfg: Config = toml::from_str(
            "[env.builder-env]\nplacement = \"ssh\"\nhost = \"builder\"\n\n\
             [host.builder]\nreach = \"ssh\"\n\n\
             [host.builder.ssh]\nhost = \"-oProxyCommand=id\"\ntransport = \"ssh\"\n",
        )
        .expect("named-host SSH config parses");
        assert!(ssh_env_placements(&cfg).is_empty());
    }

    #[test]
    fn paths_report_labels_projects_root_with_canonical_key() {
        let cfg = Config {
            workspaces_dir: "/srv/projects".into(),
            ..Config::default()
        };
        let rows = root_path_settings(&cfg);
        assert!(rows.iter().all(|(key, _)| *key != "workspaces_dir"));
        assert!(rows.contains(&("projects_dir", "/srv/projects")));
    }

    #[test]
    fn agent_sock_reachable_only_when_variable_passed_and_dir_mounted() {
        // `/run/user` mounted but SSH_AUTH_SOCK not passed: not reachable.
        let only_mount = agent_sock_exposure(false, false, true);
        assert!(!only_mount.starts_with("reachable"), "{only_mount}");
        assert!(only_mount.contains("not passed"), "{only_mount}");
        assert!(agent_sock_exposure(false, true, true).starts_with("reachable"));
        assert!(agent_sock_exposure(false, true, false).contains("not mounted"));
        assert_eq!(agent_sock_exposure(false, false, false), "not exposed");
        assert!(agent_sock_exposure(true, true, true).starts_with("sealed"));

        let mut cfg = Config::default();
        cfg.sandbox.mounts = vec!["/run/user/1000".into()];
        assert!(has_user_runtime_mount(&cfg.sandbox.mounts));
        cfg.sandbox.mounts = vec!["/run/user-cache".into()];
        assert!(!has_user_runtime_mount(&cfg.sandbox.mounts));
        cfg.sandbox.mounts = vec!["/run/user/1000:/runtime".into()];
        assert!(!has_user_runtime_mount(&cfg.sandbox.mounts));
        cfg.sandbox.mounts = vec!["/tmp/runtime:/run/user/1000".into()];
        assert!(!has_user_runtime_mount(&cfg.sandbox.mounts));
    }

    #[test]
    fn sandbox_report_first_usable_row_is_not_a_second_selected_row() {
        let some = first_usable_line(Some("bwrap"));
        assert!(some.trim_start().starts_with("first usable"), "{some}");
        assert!(some.contains("bwrap"));
        let none = first_usable_line(None);
        assert_eq!(none, "  first usable  (none usable)");
    }

    #[test]
    fn merge_driver_probe_is_bounded_and_timeout_means_no_drivers() {
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "printf 'merge.hung.driver cat\\n'; exec sleep 30"]);
        let started = std::time::Instant::now();
        let drivers = merge_drivers_from(command);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "probe was not bounded: {:?}",
            started.elapsed()
        );
        assert!(drivers.drivers.is_empty(), "{drivers:?}");
        assert!(!drivers.incomplete);
    }

    #[test]
    fn merge_driver_probe_parses_driver_names() {
        let mut command = std::process::Command::new("sh");
        command.args([
            "-c",
            "printf 'merge.ours.driver true\\nmerge.union-x.driver cat %%A\\n'",
        ]);
        assert_eq!(
            merge_drivers_from(command),
            MergeDriverProbe {
                drivers: vec!["ours".into(), "union-x".into()],
                incomplete: false,
            }
        );
    }

    #[test]
    fn merge_driver_probe_marks_capped_long_value_incomplete() {
        let mut command = std::process::Command::new("sh");
        command.args([
            "-c",
            r#"printf 'merge.long.driver '
head -c 5000 /dev/zero | tr '\0' x
printf '\nmerge.after.driver cat\n'"#,
        ]);
        assert_eq!(
            merge_drivers_from(command),
            MergeDriverProbe {
                drivers: Vec::new(),
                incomplete: true,
            }
        );
    }

    #[test]
    fn mcp_serve_scope_diagnostics_report_the_workspace_clamp() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("app");
        std::fs::create_dir_all(repo.join(".git/objects")).unwrap();
        std::fs::create_dir_all(repo.join(".git/refs")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let repo = std::fs::canonicalize(&repo).unwrap();

        let mut cfg = Config::default();
        cfg.mcp.serve.scopes = Some(vec!["read".into(), "write".into()]);
        cfg.workspace.insert(
            "app".into(),
            thegn_core::config::WorkspaceConfig {
                repo_path: Some(repo.to_string_lossy().into_owned()),
                mcp_serve: thegn_core::config::McpServeConfig {
                    scopes: Some(vec!["read".into()]),
                    ..Default::default()
                },
                ..Default::default()
            },
        );

        let lines = mcp_serve_scopes_lines_with_worktree(&cfg, &repo);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("[read] (clamped by: workspace overlay)")),
            "{lines:?}"
        );
        let json = mcp_serve_scopes_json_with_worktree(&cfg, &repo);
        assert_eq!(json["ceiling"], "read");
        assert_eq!(json["clamped_by"], "workspace overlay");
    }
}
