//! Host-neutral posture checks for a headless `thegn serve` deployment.

use thegn_core::config::{Config, EnvProviderKind, ModelCredentials, PlacementMode};
use thegn_core::control::{Scope, ScopeSet};
use thegn_core::sandbox::Backend;
use thegn_core::sandbox_backend::HostOs;
use thegn_core::sandbox_cpucap::{CapFacts, CpuCap, mem_bytes};
use thegn_core::sandbox_matrix::CeilingStrength;
use thegn_core::secretref::SecretRef;
use thegn_core::store::{ControlStore, PairingRow};

fn keyring_only_refs(cfg: &Config) -> Vec<String> {
    thegn_core::secret_scan::secret_refs(cfg)
        .into_iter()
        .filter(|field| {
            field.reference.is_configured() && matches!(&field.reference, SecretRef::Keyring { .. })
        })
        .map(|field| field.path)
        .collect()
}

fn file_ref_details(
    field: &str,
    candidates: &[std::path::PathBuf],
) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    file_ref_details_with(field, candidates, thegn_core::fsperm::full_mode_bits)
}

fn file_ref_details_with(
    field: &str,
    candidates: &[std::path::PathBuf],
    inspect: impl Fn(&std::path::Path) -> std::io::Result<Option<u32>>,
) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    let mut findings = Vec::new();
    let mut unknown = Vec::new();
    for candidate in candidates {
        match inspect(candidate) {
            Ok(Some(mode)) if mode != 0o600 => findings.push(serde_json::json!({
                "field": field,
                "path": candidate,
                "mode": format!("{:04o}", mode),
            })),
            Ok(Some(_)) => {}
            Ok(None) => unknown.push(serde_json::json!({
                "field": field,
                "path": candidate,
                "reason": "permission mode unavailable",
            })),
            Err(error) => unknown.push(serde_json::json!({
                "field": field,
                "path": candidate,
                "reason": if error.kind() == std::io::ErrorKind::NotFound {
                    "file missing"
                } else {
                    "metadata unavailable"
                },
            })),
        }
    }
    (findings, unknown)
}

fn file_ref_candidates(path: &str) -> Vec<std::path::PathBuf> {
    crate::secret::file_ref_candidates(
        path,
        crate::platform::account_home().as_deref(),
        &thegn_core::util::home(),
    )
    .into_iter()
    .map(std::path::PathBuf::from)
    .collect()
}

fn file_posture(cfg: &Config) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    let mut findings = Vec::new();
    let mut unknown = Vec::new();
    for field in thegn_core::secret_scan::secret_refs(cfg) {
        if let SecretRef::File { path } = field.reference {
            let (mut found, mut uninspected) =
                file_ref_details(&field.path, &file_ref_candidates(&path));
            findings.append(&mut found);
            unknown.append(&mut uninspected);
        }
    }
    (findings, unknown)
}

fn unset_sprites_model_credentials(cfg: &Config) -> Vec<String> {
    cfg.env
        .iter()
        .filter(|(_, env)| {
            EnvProviderKind::of(env.provider.provider.trim()) == EnvProviderKind::Sprites
                && !env.provider.model_credentials_is_explicit()
                && env.provider.model_credentials == ModelCredentials::None
        })
        .map(|(name, _)| name.clone())
        .collect()
}

fn live_admin_pairings(rows: &[PairingRow], now_ms: i64) -> Vec<String> {
    rows.iter()
        .filter(|row| {
            row.kind == "token"
                && row.approved_at.is_some()
                && row.revoked_at.is_none()
                && row.expires_at.is_none_or(|expires_at| expires_at > now_ms)
                && ScopeSet::parse(&row.scope).contains(Scope::Admin)
        })
        .map(|row| row.label.clone())
        .collect()
}

fn non_loopback_bind(cfg: &Config) -> Option<String> {
    cfg.serve
        .bind
        .parse::<std::net::SocketAddr>()
        .ok()
        .filter(|address| !address.ip().is_loopback())
        .map(|address| address.to_string())
}

fn pairing_rows_from_db(
    db: crate::cmd::doctor::DoctorDb,
) -> (Option<Vec<PairingRow>>, &'static str) {
    match db {
        crate::cmd::doctor::DoctorDb::Ready(db) => match db.pairings() {
            Ok(rows) => (Some(rows), "available"),
            Err(_) => (None, "unavailable"),
        },
        crate::cmd::doctor::DoctorDb::Absent => (Some(Vec::new()), "absent"),
        crate::cmd::doctor::DoctorDb::OtherSchema { .. }
        | crate::cmd::doctor::DoctorDb::Unavailable(_) => (None, "unavailable"),
    }
}

fn pairing_rows() -> (Option<Vec<PairingRow>>, &'static str) {
    pairing_rows_from_db(super::doctor::doctor_db())
}

/// The lowest soft open-file limit a server is reported healthy with.
// mechanism: a doctor reporting threshold; nothing is limited to this value.
const LOW_FD_SOFT_LIMIT: u64 = 4096;

/// The backend a local launch would enter on this host.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LocalBackend {
    Usable(Backend),
    /// The config asks for unsandboxed host launches, so none is needed.
    HostByChoice,
    Missing,
    /// A backend is installed but its probe gave no verdict.
    Unknown(String),
}

/// Host facts behind the launch-target and resource findings, gathered once so
/// the findings themselves stay pure.
#[derive(Debug, Clone)]
struct HostProbes {
    os: HostOs,
    backend: LocalBackend,
    caps: CapFacts,
    /// Live `MemoryHigh` of the shared slice; the outer `None` means the user
    /// manager could not be read.
    slice_memory: Option<Option<String>>,
    /// Whether the cgroup v2 `memory` controller is available, when readable.
    memory_controller: Option<bool>,
    /// `(soft, hard)` open-file limits, when readable.
    fds: Option<(u64, u64)>,
}

impl HostProbes {
    fn detect(cfg: &Config) -> Self {
        let os = thegn_core::sandbox_backend::host_os();
        let linux = os == HostOs::Linux;
        Self {
            os,
            backend: local_backend(cfg),
            caps: thegn_core::sandbox_cpucap::detect_cap_facts(),
            slice_memory: linux
                .then(super::doctor::live_slice_caps)
                .flatten()
                .map(|live| live.memory_high),
            memory_controller: linux
                .then(super::doctor_placement::memory_controller)
                .flatten(),
            fds: Some(crate::fd_limit::current()).filter(|limits| *limits != (0, 0)),
        }
    }
}

fn local_backend(cfg: &Config) -> LocalBackend {
    let report = super::doctor::local_backend_report(cfg);
    let (selected, _) = super::doctor::effective_first_ready(cfg, &report);
    local_backend_with(cfg, selected, &report, thegn_core::sandbox_userns::status)
}

fn local_backend_with(
    cfg: &Config,
    selected: Backend,
    report: &[thegn_core::sandbox_support::BackendSupport],
    bwrap_status: impl Fn() -> thegn_core::sandbox_userns::UsernsStatus,
) -> LocalBackend {
    use thegn_core::sandbox_support::BackendState;
    use thegn_core::sandbox_userns::UsernsStatus;
    if !cfg.sandbox.enabled || Backend::from_config(cfg.sandbox.backend) == Some(Backend::None) {
        return LocalBackend::HostByChoice;
    }
    if selected != Backend::None {
        return LocalBackend::Usable(selected);
    }
    // Launch selection folds an inconclusive bwrap probe into "absent"; keep
    // the distinction here so it is not reported as a verified miss.
    if report
        .iter()
        .any(|row| row.backend == Backend::Bwrap && row.state == BackendState::NotRunning)
        && let UsernsStatus::Unknown(reason) = bwrap_status()
    {
        return LocalBackend::Unknown(reason);
    }
    LocalBackend::Missing
}

/// The result of one launch-target or resource check.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Check {
    Clear(String),
    Finding { detail: String, fix: String },
    Unknown { detail: String, fix: String },
}

impl Check {
    fn finding(detail: impl Into<String>, fix: impl Into<String>) -> Self {
        Self::Finding {
            detail: detail.into(),
            fix: fix.into(),
        }
    }

    fn unknown(detail: impl Into<String>, fix: impl Into<String>) -> Self {
        Self::Unknown {
            detail: detail.into(),
            fix: fix.into(),
        }
    }

    fn json(&self) -> serde_json::Value {
        let (state, detail, fix) = match self {
            Self::Clear(detail) => ("clear", detail, None),
            Self::Finding { detail, fix } => ("review", detail, Some(fix)),
            Self::Unknown { detail, fix } => ("unknown", detail, Some(fix)),
        };
        serde_json::json!({ "state": state, "detail": detail, "fix": fix })
    }
}

const FIX_USER_MANAGER: &str = "start this login's systemd user manager, then rerun `thegn doctor`";

/// Whether launches have somewhere to run: a usable local backend, or a
/// `[sandbox] default_env` that is defined.
fn launch_target(cfg: &Config, backend: &LocalBackend) -> Check {
    let unknown = match backend {
        LocalBackend::Usable(backend) => {
            return Check::Clear(format!("local backend {}", backend.label()));
        }
        LocalBackend::HostByChoice => {
            return Check::Clear("the host, by configuration".into());
        }
        LocalBackend::Missing => None,
        LocalBackend::Unknown(reason) => Some(reason),
    };
    let name = cfg.sandbox.default_env.trim();
    let env = cfg.env.get(name);
    if let Some(env) = env
        && env.placement != PlacementMode::Local
    {
        return Check::Clear(format!("default environment {name}"));
    }
    if let Some(reason) = unknown {
        return Check::unknown(
            format!("the bwrap probe gave no verdict ({reason})"),
            "run `bwrap --unshare-user --ro-bind / / true` to see why the probe fails",
        );
    }
    if env.is_some() {
        return Check::unknown(
            format!("default environment {name} is local and its own backend is not probed"),
            format!("run `thegn env test {name}`"),
        );
    }
    // `default` names the implicit environment, which is `[sandbox]` itself.
    if !name.is_empty() && name != "default" {
        return Check::finding(
            format!("no usable local backend, and default environment {name} is not defined"),
            format!("define `[env.{name}]`"),
        );
    }
    Check::finding(
        "no usable local backend and no `sandbox.default_env`",
        "install or start a backend from `[sandbox] backend_chain`",
    )
}

/// The backend whose ceilings apply to a local launch. Without a usable one,
/// that is the plain host process; bwrap uses the same cap mechanism, so an
/// inconclusive bwrap probe does not change the answer.
fn capped_backend(backend: &LocalBackend) -> Backend {
    match backend {
        LocalBackend::Usable(backend) => *backend,
        _ => Backend::None,
    }
}

/// Why local launches cannot get an enforced cap, or `None` when they can.
fn hard_cap_gap(probes: &HostProbes) -> Option<String> {
    let backend = capped_backend(&probes.backend);
    match thegn_core::sandbox_matrix::row(backend, probes.os).ceiling {
        CeilingStrength::Hard => None,
        CeilingStrength::HostProbed if probes.os == HostOs::Linux => {
            (probes.caps.cap() != CpuCap::ScopeHard).then(|| probes.caps.hard_cap_gaps().join(", "))
        }
        _ => Some(format!(
            "{} launches have no enforced cap on {}",
            backend.label(),
            probes.os.as_str()
        )),
    }
}

/// The one prerequisite to fix first, in the order the cap ladder tests them.
fn hard_cap_fix(probes: &HostProbes) -> &'static str {
    if probes.os != HostOs::Linux {
        "use a container backend, which enforces its own caps"
    } else if !probes.caps.systemd_run {
        "install systemd's `systemd-run`"
    } else if !probes.caps.cgroup_cpu_delegated {
        "delegate the cgroup v2 cpu controller to the user manager (`Delegate=cpu memory` on `user@.service`)"
    } else {
        FIX_USER_MANAGER
    }
}

fn hard_caps(probes: &HostProbes) -> Check {
    if let Some(reason) = hard_cap_gap(probes) {
        return Check::finding(reason, hard_cap_fix(probes));
    }
    let backend = capped_backend(&probes.backend);
    // The scope prerequisites are inferred from files and sockets. A manager
    // that then fails to answer leaves the cap unproven.
    if matches!(backend, Backend::Bwrap | Backend::None) && probes.slice_memory.is_none() {
        return Check::unknown("the systemd user manager did not answer", FIX_USER_MANAGER);
    }
    Check::Clear("enforced".into())
}

fn sized(value: Option<&str>) -> Option<&str> {
    value
        .map(str::trim)
        .filter(|value| mem_bytes(value).is_some_and(|bytes| bytes > 0))
}

fn memory_ceiling(cfg: &Config, probes: &HostProbes) -> Check {
    const FIX_SET: &str = "set `[sandbox.limits] memory`";
    let limits = &cfg.sandbox.limits;
    let backend = capped_backend(&probes.backend);
    let per_launch = sized(limits.memory.as_deref());
    let own_cgroup = matches!(backend, Backend::Bwrap | Backend::None | Backend::Systemd);
    if !own_cgroup {
        // Container engines take the per-launch limit and never join the slice.
        return match per_launch {
            Some(_) if backend == Backend::WinJobObject => Check::finding(
                "the configured memory limit is not enforced for job objects",
                hard_cap_fix(probes),
            ),
            Some(memory) => Check::Clear(format!("{memory} per launch")),
            None => Check::finding("no per-launch memory limit is configured", FIX_SET),
        };
    }
    // `memory_total` only reaches launches that join the shared slice.
    let joins_slice = thegn_core::sandbox_cpucap::resolve_cpu_total(
        limits.cpu_total.as_deref().unwrap_or("auto"),
        thegn_core::sandbox_cpucap::physical_ncpu(),
    )
    .is_some();
    let total = limits
        .memory_total
        .as_deref()
        .and_then(thegn_core::sandbox_cpucap::resolve_memory_total);
    if let Some(gap) = hard_cap_gap(probes) {
        return if per_launch.is_some() || total.is_some() {
            Check::finding(
                format!("the configured memory limit is not enforced: {gap}"),
                hard_cap_fix(probes),
            )
        } else {
            Check::finding("no memory limit is configured", FIX_SET)
        };
    }
    let ceiling = match (per_launch, joins_slice, &probes.slice_memory) {
        (Some(memory), _, _) => format!("{memory} per launch"),
        (None, true, Some(Some(memory))) => format!("{memory} across all launches"),
        (None, true, None) => {
            return Check::unknown(
                "the shared slice's memory limit could not be read",
                FIX_USER_MANAGER,
            );
        }
        (None, _, _) if total.is_some() => {
            return Check::finding(
                "`[sandbox.limits] memory_total` is configured but not applied to the shared slice",
                FIX_SET,
            );
        }
        (None, _, _) => return Check::finding("no memory limit is configured", FIX_SET),
    };
    match probes.memory_controller {
        Some(true) => Check::Clear(ceiling),
        Some(false) => Check::finding(
            format!("{ceiling} is set, but the cgroup v2 memory controller is not delegated"),
            "delegate the memory controller to the user manager (`Delegate=cpu memory` on `user@.service`)",
        ),
        None => Check::unknown(
            format!("{ceiling} is set, but the cgroup controllers could not be read"),
            "mount cgroup v2 at `/sys/fs/cgroup`",
        ),
    }
}

fn fd_soft_limit(probes: &HostProbes) -> Check {
    match probes.fds {
        // Windows has no per-process descriptor limit to read.
        None if probes.os == HostOs::Windows => Check::Clear("no limit on this platform".into()),
        None => Check::unknown(
            "the open-file limit could not be read",
            "check it with `ulimit -n`",
        ),
        Some((soft, hard)) if soft < LOW_FD_SOFT_LIMIT => Check::finding(
            format!("soft limit {soft} is below {LOW_FD_SOFT_LIMIT}"),
            if hard < LOW_FD_SOFT_LIMIT {
                format!(
                    "raise the hard limit (now {hard}), with `LimitNOFILE={LOW_FD_SOFT_LIMIT}` in a systemd unit"
                )
            } else {
                format!("run `ulimit -n {LOW_FD_SOFT_LIMIT}` before starting the server")
            },
        ),
        Some((soft, _)) if soft >= crate::platform::rlim_infinity() => {
            Check::Clear("unlimited".into())
        }
        Some((soft, _)) => Check::Clear(format!("soft limit {soft}")),
    }
}

/// The launch-target and resource checks, keyed by finding name.
fn host_checks(cfg: &Config, probes: &HostProbes) -> [(&'static str, Check); 4] {
    [
        ("no_launch_target", launch_target(cfg, &probes.backend)),
        ("no_memory_ceiling", memory_ceiling(cfg, probes)),
        ("hard_caps_unavailable", hard_caps(probes)),
        ("low_fd_soft_limit", fd_soft_limit(probes)),
    ]
}

fn json_with_pairings(
    cfg: &Config,
    probes: &HostProbes,
    pairings: Option<Vec<PairingRow>>,
    pairing_state: &str,
) -> serde_json::Value {
    let keyring = keyring_only_refs(cfg);
    let (loose_files, unknown_files) = file_posture(cfg);
    let sprites = unset_sprites_model_credentials(cfg);
    let admin_pairings =
        pairings.map(|rows| live_admin_pairings(&rows, thegn_core::util::now_ms()));
    let bind = non_loopback_bind(cfg);
    let mut findings = Vec::new();
    if !keyring.is_empty() {
        findings.push("keyring_only_secret_refs");
    }
    if !loose_files.is_empty() {
        findings.push("secret_files_not_0600");
    }
    if !sprites.is_empty() {
        findings.push("sprites_model_credentials_unset");
    }
    if admin_pairings.as_ref().is_some_and(|rows| !rows.is_empty()) {
        findings.push("admin_remote_pairings");
    }
    if bind.is_some() {
        findings.push("non_loopback_tcp_bind");
    }
    let checks = host_checks(cfg, probes);
    for (key, check) in &checks {
        if matches!(check, Check::Finding { .. }) {
            findings.push(key);
        }
    }
    let host_unknown = checks
        .iter()
        .any(|(_, check)| matches!(check, Check::Unknown { .. }));
    let status = if !findings.is_empty() {
        "findings"
    } else if admin_pairings.is_none() || !unknown_files.is_empty() || host_unknown {
        "incomplete"
    } else {
        "clean"
    };
    let mut report = serde_json::json!({
        "status": status,
        "findings": findings,
        "keyring_only_secret_refs": keyring,
        "secret_files_not_0600": loose_files,
        "secret_files_unknown": unknown_files,
        "sprites_model_credentials_unset": sprites,
        "admin_remote_pairings": admin_pairings,
        "pairing_state": pairing_state,
        "non_loopback_tcp_bind": bind,
    });
    for (key, check) in &checks {
        report[*key] = check.json();
    }
    report
}

pub(crate) fn json(cfg: &Config) -> serde_json::Value {
    let (pairings, state) = pairing_rows();
    json_with_pairings(cfg, &HostProbes::detect(cfg), pairings, state)
}

pub(crate) fn report(cfg: &Config) {
    outln!("{}", text(cfg));
}

fn escaped(value: &str) -> String {
    value.chars().flat_map(char::escape_default).collect()
}

/// Escape only control characters, so prose keeps its quotes.
fn printable(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

fn text(cfg: &Config) -> String {
    let report = json(cfg);
    text_from_report(&report)
}

fn text_from_report(report: &serde_json::Value) -> String {
    let mut lines = vec![format!(
        "Headless server posture ({})",
        report["status"].as_str().unwrap_or("unknown")
    )];
    for (key, label, fix) in [
        (
            "keyring_only_secret_refs",
            "keyring-only SecretRefs",
            "point each field at a `file:` or `env:` reference",
        ),
        (
            "secret_files_not_0600",
            "secret files not 0600",
            "run `chmod 600` on each file",
        ),
        (
            "sprites_model_credentials_unset",
            "Sprites model_credentials unset",
            "set `model_credentials` in each environment's provider table",
        ),
        (
            "admin_remote_pairings",
            "live admin-scoped remote pairings",
            "revoke each pairing that no longer needs admin scope",
        ),
        (
            "non_loopback_tcp_bind",
            "non-loopback TCP bind",
            "set `[serve] bind` to a loopback address",
        ),
    ] {
        let value = &report[key];
        let found = if key == "non_loopback_tcp_bind" {
            !value.is_null()
        } else {
            value.as_array().is_some_and(|rows| !rows.is_empty())
        };
        let state = if key == "admin_remote_pairings" && value.is_null() {
            "unknown"
        } else if found {
            "review"
        } else {
            "clear"
        };
        lines.push(format!("  {:<39} {state}", label));
        if let Some(rows) = value.as_array() {
            for row in rows {
                let field = row
                    .as_str()
                    .or_else(|| row["field"].as_str())
                    .unwrap_or("unknown field");
                if let Some(mode) = row["mode"].as_str() {
                    let path = row["path"].as_str().unwrap_or("unknown path");
                    lines.push(format!(
                        "    {} mode {mode} ({})",
                        escaped(field),
                        escaped(path)
                    ));
                } else if key == "admin_remote_pairings" {
                    let label = row.as_str().unwrap_or("unknown pairing");
                    lines.push(format!("    pairing {} scope admin", escaped(label)));
                } else if key == "keyring_only_secret_refs" {
                    lines.push(format!("    field {}", escaped(field)));
                } else {
                    lines.push(format!("    environment {}", escaped(field)));
                }
            }
        } else if key == "non_loopback_tcp_bind" && found {
            lines.push(format!(
                "    address {}",
                escaped(value.as_str().unwrap_or("unknown"))
            ));
        }
        if found {
            lines.push(format!("    fix: {fix}"));
        }
    }
    for (key, label) in [
        ("no_launch_target", "launch target"),
        ("no_memory_ceiling", "memory ceiling"),
        ("hard_caps_unavailable", "hard resource caps"),
        ("low_fd_soft_limit", "open-file soft limit"),
    ] {
        let check = &report[key];
        lines.push(format!(
            "  {label:<39} {}",
            check["state"].as_str().unwrap_or("unknown")
        ));
        if let Some(detail) = check["detail"].as_str() {
            lines.push(format!("    {}", printable(detail)));
        }
        if let Some(fix) = check["fix"].as_str() {
            lines.push(format!("    fix: {}", printable(fix)));
        }
    }
    if let Some(rows) = report["secret_files_unknown"].as_array() {
        for row in rows {
            lines.push(format!(
                "  unknown secret file {} ({}, {})",
                escaped(row["field"].as_str().unwrap_or("unknown field")),
                escaped(row["path"].as_str().unwrap_or("unknown path")),
                row["reason"].as_str().unwrap_or("unknown reason"),
            ));
            lines
                .push("    fix: make the file exist and readable, or correct its path".to_string());
        }
    }
    if report["pairing_state"] == "absent" {
        lines.push("  pairing data                            no state database yet".to_string());
    } else if report["pairing_state"] == "unavailable" {
        lines.push(
            "  pairing data                            unknown (state database unavailable)"
                .to_string(),
        );
        lines.push(
            "    fix: run `thegn doctor` as the server's user, on the server's thegn version"
                .to_string(),
        );
    }
    lines.join("\n")
}

use thegn_core::outln;

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::config::{EnvConfig, EnvProviderConfig};

    fn pairing(
        scope: &str,
        kind: &str,
        approved: bool,
        revoked: bool,
        expiry: Option<i64>,
    ) -> PairingRow {
        PairingRow {
            pairing_id: "pair-1".into(),
            kind: kind.into(),
            token_hash: "hash".into(),
            scope: scope.into(),
            allow_topics: Vec::new(),
            label: "build-host-1".into(),
            parent_id: None,
            created_at: 0,
            expires_at: expiry,
            redeemed_at: None,
            approved_at: approved.then_some(1),
            revoked_at: revoked.then_some(1),
            device_kind: None,
            device_policy: None,
            bound_peer: None,
        }
    }

    /// A Linux server on bwrap with an enforced shared memory ceiling.
    fn healthy_host() -> HostProbes {
        HostProbes {
            os: HostOs::Linux,
            backend: LocalBackend::Usable(Backend::Bwrap),
            caps: CapFacts {
                systemd_run: true,
                cgroup_cpu_delegated: true,
                user_manager: true,
                nice: true,
            },
            slice_memory: Some(Some("8G".into())),
            memory_controller: Some(true),
            fds: Some((65_536, 524_288)),
        }
    }

    fn posture(cfg: &Config, probes: &HostProbes) -> serde_json::Value {
        json_with_pairings(cfg, probes, Some(Vec::new()), "available")
    }

    /// Assert one check's state and that the overall status and finding list
    /// agree with it, with every other check clear.
    fn assert_check(cfg: &Config, probes: &HostProbes, key: &str, state: &str) -> String {
        let report = posture(cfg, probes);
        assert_eq!(report[key]["state"], state, "{report}");
        let (status, findings) = match state {
            "clear" => ("clean", serde_json::json!([])),
            "unknown" => ("incomplete", serde_json::json!([])),
            _ => ("findings", serde_json::json!([key])),
        };
        assert_eq!(report["status"], status, "{report}");
        assert_eq!(report["findings"], findings, "{report}");
        assert_eq!(report[key]["fix"].is_null(), state == "clear", "{report}");
        report[key]["detail"].as_str().unwrap().to_string()
    }

    fn env_with(placement: PlacementMode) -> EnvConfig {
        EnvConfig {
            placement,
            ..Default::default()
        }
    }

    #[test]
    fn launch_target_is_clear_missing_or_unknown() {
        let key = "no_launch_target";
        let mut cfg = Config::default();
        let mut host = healthy_host();
        assert_check(&cfg, &host, key, "clear");

        host.backend = LocalBackend::HostByChoice;
        assert_check(&cfg, &host, key, "clear");

        host.backend = LocalBackend::Missing;
        assert_check(&cfg, &host, key, "review");
        // An undefined name resolves to no environment at launch.
        cfg.sandbox.default_env = "remote".into();
        assert!(assert_check(&cfg, &host, key, "review").contains("remote is not defined"));
        cfg.env
            .insert("remote".into(), env_with(PlacementMode::Ssh));
        assert_check(&cfg, &host, key, "clear");
        // A local environment still needs a backend on this host.
        cfg.env
            .insert("remote".into(), env_with(PlacementMode::Local));
        assert_check(&cfg, &host, key, "unknown");

        host.backend = LocalBackend::Unknown("timed out".into());
        cfg.sandbox.default_env.clear();
        assert!(assert_check(&cfg, &host, key, "unknown").contains("timed out"));
        cfg.sandbox.default_env = "remote".into();
        cfg.env
            .insert("remote".into(), env_with(PlacementMode::Ssh));
        assert_check(&cfg, &host, key, "clear");
    }

    #[test]
    fn local_backend_separates_missing_from_an_inconclusive_probe() {
        use thegn_core::sandbox_support::{BackendState, BackendSupport};
        use thegn_core::sandbox_userns::{BwrapFailure, UsernsStatus};
        let row = |state| BackendSupport {
            backend: Backend::Bwrap,
            name: "bwrap".into(),
            state,
            isolation: None,
            remedy: None,
            caveat: None,
        };
        let inconclusive = || UsernsStatus::Unknown("timed out".into());
        let denied = || UsernsStatus::Denied(BwrapFailure::UidMapDenied);
        let mut cfg = Config::default();
        cfg.sandbox.enabled = true;
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::Auto;
        let installed = [row(BackendState::NotRunning)];
        let absent = [row(BackendState::NotInstalled)];

        let resolve = |cfg: &Config, selected, rows: &[BackendSupport]| {
            local_backend_with(cfg, selected, rows, inconclusive)
        };
        assert_eq!(
            resolve(&cfg, Backend::Podman, &installed),
            LocalBackend::Usable(Backend::Podman)
        );
        assert_eq!(
            resolve(&cfg, Backend::None, &installed),
            LocalBackend::Unknown("timed out".into())
        );
        assert_eq!(resolve(&cfg, Backend::None, &absent), LocalBackend::Missing);
        assert_eq!(
            local_backend_with(&cfg, Backend::None, &installed, denied),
            LocalBackend::Missing
        );
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::None;
        assert_eq!(
            resolve(&cfg, Backend::None, &absent),
            LocalBackend::HostByChoice
        );
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::Auto;
        cfg.sandbox.enabled = false;
        assert_eq!(
            resolve(&cfg, Backend::None, &[]),
            LocalBackend::HostByChoice
        );
    }

    #[test]
    fn memory_ceiling_is_clear_missing_or_unknown() {
        let key = "no_memory_ceiling";
        let mut cfg = Config::default();
        let mut host = healthy_host();
        assert!(assert_check(&cfg, &host, key, "clear").contains("8G across all launches"));

        // Launches that do not join the slice are not bound by its ceiling.
        cfg.sandbox.limits.cpu_total = Some("off".into());
        assert_check(&cfg, &host, key, "review");
        cfg.sandbox.limits.cpu_total = None;

        host.slice_memory = Some(None);
        assert!(assert_check(&cfg, &host, key, "review").contains("no memory limit"));
        cfg.sandbox.limits.memory_total = Some("16G".into());
        assert!(assert_check(&cfg, &host, key, "review").contains("not applied"));
        cfg.sandbox.limits.memory = Some("4g".into());
        assert!(assert_check(&cfg, &host, key, "clear").contains("4g per launch"));

        host.memory_controller = Some(false);
        assert_check(&cfg, &host, key, "review");
        host.memory_controller = None;
        assert_check(&cfg, &host, key, "unknown");

        // Both checks depend on a manager that did not answer.
        cfg.sandbox.limits = Default::default();
        host = healthy_host();
        host.slice_memory = None;
        let report = posture(&cfg, &host);
        assert_eq!(report[key]["state"], "unknown");
        assert_eq!(report["status"], "incomplete");
    }

    #[test]
    fn container_memory_ceiling_needs_a_per_launch_limit() {
        let key = "no_memory_ceiling";
        let mut cfg = Config::default();
        let mut host = healthy_host();
        host.backend = LocalBackend::Usable(Backend::Podman);
        // The live slice limit does not bind containers.
        assert_check(&cfg, &host, key, "review");
        for (value, state) in [("0", "review"), ("junk", "review"), ("4g", "clear")] {
            cfg.sandbox.limits.memory = Some(value.into());
            assert_check(&cfg, &host, key, state);
        }
    }

    #[test]
    fn hard_caps_are_enforced_unavailable_with_a_reason_or_unknown() {
        let key = "hard_caps_unavailable";
        let mut cfg = Config::default();
        cfg.sandbox.limits.memory = Some("4g".into());
        let mut host = healthy_host();
        assert_check(&cfg, &host, key, "clear");

        host.slice_memory = None;
        assert_check(&cfg, &host, key, "unknown");

        // Without the caps the configured memory limit is not enforced either.
        host.caps.cgroup_cpu_delegated = false;
        host.caps.user_manager = false;
        let report = posture(&cfg, &host);
        assert_eq!(
            report["findings"],
            serde_json::json!(["no_memory_ceiling", key])
        );
        assert_eq!(
            report[key]["detail"],
            "no cgroup v2 cpu delegation, no reachable systemd user manager"
        );
        assert!(
            report[key]["fix"]
                .as_str()
                .unwrap()
                .contains("Delegate=cpu")
        );

        // A container engine enforces its own caps.
        host.backend = LocalBackend::Usable(Backend::Podman);
        assert_check(&cfg, &host, key, "clear");

        host.os = HostOs::MacOs;
        host.backend = LocalBackend::HostByChoice;
        assert_eq!(posture(&cfg, &host)[key]["state"], "review");
    }

    #[test]
    fn soft_fd_limit_is_clear_low_or_unknown() {
        let key = "low_fd_soft_limit";
        let cfg = Config::default();
        let mut host = healthy_host();
        for (fds, state) in [
            (Some((4096, 4096)), "clear"),
            (Some((4095, 524_288)), "review"),
            (Some((1024, 1024)), "review"),
            (None, "unknown"),
        ] {
            host.fds = fds;
            assert_check(&cfg, &host, key, state);
        }
        // Raising the soft limit cannot work past a low hard limit.
        host.fds = Some((1024, 524_288));
        let fix = |host: &HostProbes| posture(&cfg, host)[key]["fix"].to_string();
        assert!(fix(&host).contains("ulimit -n 4096"));
        host.fds = Some((1024, 1024));
        assert!(fix(&host).contains("LimitNOFILE=4096"));
    }

    #[test]
    fn every_reviewed_or_unknown_text_row_gives_one_fix() {
        let mut cfg = Config::default();
        cfg.serve.bind = "0.0.0.0:5380".into();
        let mut host = healthy_host();
        host.backend = LocalBackend::Missing;
        host.slice_memory = Some(None);
        host.caps.systemd_run = false;
        host.fds = None;
        let text = text_from_report(&posture(&cfg, &host));
        let rows: Vec<&str> = text
            .lines()
            .filter(|line| line.ends_with(" review") || line.ends_with(" unknown"))
            .collect();
        assert_eq!(rows.len(), 5, "{text}");
        assert_eq!(text.matches("fix: ").count(), rows.len(), "{text}");

        let clean = text_from_report(&posture(&Config::default(), &healthy_host()));
        assert!(!clean.contains("fix: "), "{clean}");
        assert!(clean.contains("(clean)"), "{clean}");
    }

    #[test]
    fn json_keeps_existing_keys_and_adds_the_host_checks() {
        let report = posture(&Config::default(), &healthy_host());
        let mut keys: Vec<_> = report.as_object().unwrap().keys().collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "admin_remote_pairings",
                "findings",
                "hard_caps_unavailable",
                "keyring_only_secret_refs",
                "low_fd_soft_limit",
                "no_launch_target",
                "no_memory_ceiling",
                "non_loopback_tcp_bind",
                "pairing_state",
                "secret_files_not_0600",
                "secret_files_unknown",
                "sprites_model_credentials_unset",
                "status",
            ]
        );
    }

    #[test]
    fn flags_keyring_secret_refs_for_headless_hosts() {
        let mut cfg = Config::default();
        cfg.issues
            .issue_accounts
            .push(thegn_core::config::IssueAccount {
                name: "linear".into(),
                token: "keyring:work-token".into(),
                ..Default::default()
            });
        cfg.inbox.slack_socket.enabled = true;
        cfg.inbox.slack_socket.app_token = "keyring:slack-app".into();
        assert!(keyring_only_refs(&cfg).contains(&"inbox.slack_socket.app_token".to_string()));
        assert_eq!(keyring_only_refs(&cfg).len(), 2);
    }

    #[test]
    fn flags_secret_files_whose_mode_is_not_exactly_0600() {
        let temp = tempfile::tempdir().unwrap();
        let secret = temp.path().join("token");
        std::fs::write(&secret, "secret").unwrap();
        match thegn_core::fsperm::set_mode_for_test(&secret, 0o640) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return,
            Err(error) => panic!("could not set fixture mode: {error}"),
        }
        let mut cfg = Config::default();
        cfg.model_proxy
            .providers
            .push(thegn_core::config_model_proxy::ProviderEntry {
                name: "upstream".into(),
                api_key: format!("file:{}", secret.display()),
                ..Default::default()
            });
        let (findings, unknown) = file_posture(&cfg);
        assert_eq!(findings.len(), 1);
        assert!(unknown.is_empty());
    }

    #[test]
    fn missing_and_unavailable_secret_file_metadata_are_unknown() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing-secret");
        let (_, missing_unknown) = file_ref_details("issues.token", &[missing]);
        assert_eq!(missing_unknown[0]["reason"], "file missing");

        let mut cfg = Config::default();
        cfg.issues
            .issue_accounts
            .push(thegn_core::config::IssueAccount {
                name: "linear".into(),
                token: format!(
                    "file:{}",
                    temp.path().join("missing-config-secret").display()
                ),
                ..Default::default()
            });
        let report = json_with_pairings(&cfg, &healthy_host(), Some(Vec::new()), "available");
        assert_eq!(report["status"], "incomplete");
        assert_eq!(report["secret_files_unknown"][0]["reason"], "file missing");

        let path = std::path::PathBuf::from("/opaque/secret");
        let (_, unavailable) = file_ref_details_with("issues.token", &[path], |_| {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        });
        assert_eq!(unavailable[0]["reason"], "metadata unavailable");
    }

    #[test]
    fn exact_owner_only_mode_is_clean_and_special_bits_are_reported() {
        let temp = tempfile::tempdir().unwrap();
        let secret = temp.path().join("token");
        std::fs::write(&secret, "").unwrap();
        match thegn_core::fsperm::set_mode_for_test(&secret, 0o600) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return,
            Err(error) => panic!("could not set fixture mode: {error}"),
        }
        assert!(
            file_ref_details("issues.token", std::slice::from_ref(&secret))
                .0
                .is_empty()
        );

        match thegn_core::fsperm::set_mode_for_test(&secret, 0o4600) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return,
            Err(error) => panic!("could not set fixture mode: {error}"),
        }
        let (findings, _) = file_ref_details("issues.token", &[secret]);
        assert_eq!(findings[0]["mode"], "4600");
    }

    #[test]
    fn inspects_fallback_candidate_even_when_first_candidate_is_empty_and_private() {
        let temp = tempfile::tempdir().unwrap();
        let account_home = temp.path().join("account");
        let env_home = temp.path().join("environment");
        std::fs::create_dir_all(&account_home).unwrap();
        std::fs::create_dir_all(&env_home).unwrap();
        let first = account_home.join("token");
        let fallback = env_home.join("token");
        std::fs::write(&first, "").unwrap();
        std::fs::write(&fallback, "fallback").unwrap();
        for (path, mode) in [(&first, 0o600), (&fallback, 0o640)] {
            match thegn_core::fsperm::set_mode_for_test(path, mode) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return,
                Err(error) => panic!("could not set fixture mode: {error}"),
            }
        }
        let candidates =
            crate::secret::file_ref_candidates("~/token", Some(&account_home), &env_home)
                .into_iter()
                .map(std::path::PathBuf::from)
                .collect::<Vec<_>>();
        let (findings, _) = file_ref_details("issues.token", &candidates);
        assert_eq!(findings.len(), 1);
        let fallback_path = fallback.to_string_lossy().into_owned();
        assert_eq!(findings[0]["path"].as_str(), Some(fallback_path.as_str()));
    }

    #[test]
    fn flags_unset_model_credentials_for_sprites_envs() {
        let mut cfg = Config::default();
        let env = EnvConfig {
            placement: PlacementMode::Provider,
            provider: EnvProviderConfig {
                provider: "sprites".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        cfg.env.insert("remote".into(), env);
        assert_eq!(
            unset_sprites_model_credentials(&cfg),
            vec!["remote".to_string()]
        );
    }

    #[test]
    fn flags_only_live_approved_admin_pairings() {
        let rows = [
            pairing("read,admin", "token", true, false, Some(200)),
            pairing("read", "token", true, false, Some(200)),
            pairing("admin", "token", false, false, Some(200)),
            pairing("admin", "token", true, true, Some(200)),
            pairing("admin", "code", true, false, Some(200)),
            pairing("admin", "token", true, false, Some(99)),
        ];
        assert_eq!(
            live_admin_pairings(&rows, 100),
            vec!["build-host-1".to_string()]
        );
    }

    #[test]
    fn flags_a_non_loopback_serve_tcp_bind() {
        let mut cfg = Config::default();
        cfg.serve.bind = "0.0.0.0:5380".into();
        assert_eq!(non_loopback_bind(&cfg).as_deref(), Some("0.0.0.0:5380"));
    }

    #[test]
    fn clean_reference_posture_includes_explicit_none_model_credentials() {
        let temp = tempfile::tempdir().unwrap();
        let secret = temp.path().join("issue-token");
        std::fs::write(&secret, "owner-only").unwrap();
        match thegn_core::fsperm::set_mode_for_test(&secret, 0o600) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return,
            Err(error) => panic!("could not set fixture mode: {error}"),
        }

        let mut cfg = Config::default();
        cfg.issues
            .issue_accounts
            .push(thegn_core::config::IssueAccount {
                name: "linear".into(),
                token: format!("file:{}", secret.display()),
                ..Default::default()
            });
        let mut provider = EnvProviderConfig {
            provider: "sprites".into(),
            api_key_env: "env:SPRITES_TOKEN".into(),
            ..Default::default()
        };
        provider.mark_model_credentials_explicit();
        cfg.env.insert(
            "remote".into(),
            EnvConfig {
                placement: PlacementMode::Provider,
                provider,
                ..Default::default()
            },
        );
        cfg.serve.bind = "127.0.0.1:5380".into();
        let report = json_with_pairings(
            &cfg,
            &healthy_host(),
            Some(vec![pairing("read", "token", true, false, Some(i64::MAX))]),
            "available",
        );
        assert_eq!(report["status"], "clean");
        assert_eq!(report["findings"], serde_json::json!([]));
        assert_eq!(report["secret_files_unknown"], serde_json::json!([]));
        assert_eq!(report["admin_remote_pairings"], serde_json::json!([]));
        assert_eq!(report["secret_files_not_0600"], serde_json::json!([]));
        assert_eq!(report["non_loopback_tcp_bind"], serde_json::Value::Null);
    }

    #[test]
    fn text_and_json_show_actionable_posture_details_and_unknown_pairings() {
        let report = serde_json::json!({
            "status": "incomplete",
            "keyring_only_secret_refs": ["inbox.slack_socket.app_token"],
            "secret_files_not_0600": [{
                "field": "model_proxy.providers[api].api_key",
                "path": "/secrets/token",
                "mode": "0640"
            }],
            "secret_files_unknown": [],
            "sprites_model_credentials_unset": ["remote"],
            "admin_remote_pairings": null,
            "pairing_state": "unavailable",
            "non_loopback_tcp_bind": "0.0.0.0:5380"
        });
        let text = text_from_report(&report);
        assert!(text.contains("inbox.slack_socket.app_token"));
        assert!(text.contains("mode 0640 (/secrets/token)"));
        assert!(text.contains("environment remote"));
        assert!(text.contains("unknown (state database unavailable)"));
        assert!(text.contains("address 0.0.0.0:5380"));
        assert_eq!(report["status"], "incomplete");
        assert!(report["admin_remote_pairings"].is_null());

        let unsafe_label = serde_json::json!({
            "status": "findings",
            "keyring_only_secret_refs": [],
            "secret_files_not_0600": [],
            "secret_files_unknown": [],
            "sprites_model_credentials_unset": [],
            "admin_remote_pairings": ["build\n\u{1b}[31m"],
            "pairing_state": "available",
            "non_loopback_tcp_bind": null
        });
        assert!(text_from_report(&unsafe_label).contains("build\\n\\u{1b}[31m"));
    }

    #[test]
    fn absent_pairing_database_is_empty_but_unavailable_database_is_unknown() {
        let (absent, absent_state) = pairing_rows_from_db(crate::cmd::doctor::DoctorDb::Absent);
        assert!(absent.is_some_and(|rows| rows.is_empty()));
        assert_eq!(absent_state, "absent");

        let (unavailable, unavailable_state) = pairing_rows_from_db(
            crate::cmd::doctor::DoctorDb::Unavailable("read failed".into()),
        );
        assert!(unavailable.is_none());
        assert_eq!(unavailable_state, "unavailable");
    }
}
