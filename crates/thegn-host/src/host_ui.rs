//! Pure UI helpers for the **hosts-as-resources** surfaces: the display
//! snapshot the panel/sidebar/wizard/tab-bar read (built off-loop from the
//! config + DB, live-merged on the loop from [`HostRuntime`]), the wizard
//! badge map, the tab-bar chip decoration, and the System ▸ Hosts panel
//! action keys. Everything except [`panel_key`] (which spawns provisioning
//! off-loop) is pure and unit-tested.

use std::collections::HashMap;

use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::host::HostId;
use thegn_core::host_config::{HostReach, InstallConsent};
use thegn_core::host_machine::HostState;
use thegn_core::host_probe::Headroom;
use thegn_core::store::HostStore;

use crate::handlers::host::HostRuntime;

/// One `[host.*]` entry's display state: the durable DB row flattened to
/// strings (cheap to clone, `Eq` for the frame diff) plus the loop-merged
/// live view. Carried on `PanelData` so the panel, sidebar, and wizard all
/// read one snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostSnapshot {
    /// The `[host.<name>]` config name.
    pub name: String,
    /// Canonical id (`host:<name>`) — the key into `HostRuntime.state`.
    pub id: String,
    /// Reach kind ("ssh"/"iroh"/"cloud"/"local").
    pub reach: String,
    /// Resolved reach target (for SSH, the configured host and optional port).
    pub target: String,
    /// Durable state tag ("unknown"/"runtime_ready"/"image_ready"/"ready"/
    /// "failed"); `""` when the host has no DB row yet (never provisioned).
    pub state: String,
    /// Probed runtime ("podman 5.0"); `""` before the first probe.
    pub runtime: String,
    /// Probed "arch os"; `""` before the first probe.
    pub arch_os: String,
    /// Resolved base-image reference (name:tag).
    pub image: String,
    /// Install-consent display ("granted"/"declined"/config policy).
    pub consent: String,
    /// Unix seconds of the last successful probe.
    pub last_probe: Option<i64>,
    /// Latest measured headroom, formatted for the panel.
    pub headroom: String,
    /// Unix seconds when the latest headroom sample was recorded.
    pub last_headroom: Option<i64>,
    /// Unix seconds of the latest host-driver heartbeat.
    pub heartbeat: Option<i64>,
    /// Mid-drive step persisted by the (possibly external) leader.
    pub active_step: Option<String>,
    /// `failure_reason` when the durable state is failed; `""` otherwise.
    pub error: String,
    /// Whether a failed state is worth an automatic background re-drive
    /// (from `HostFailure.retryable`) — the host-heal handler's gate.
    pub retryable: bool,
    /// Inventory lines: "kind digest-short ref".
    pub inventory: Vec<String>,
    /// Recent event lines (newest first, capped at 5): "step — detail".
    pub events: Vec<String>,
    /// The event history read failed; other host snapshot data remains usable.
    pub events_unavailable: bool,
    /// Live (loop-merged) provisioning flag — see [`merge_live`].
    pub provisioning: bool,
    /// Live one-line status while provisioning; `""` otherwise.
    pub live_status: String,
    /// This host was added at runtime (a DB `config_json` def) rather than
    /// declared in `config.toml` — only these can be removed from the UI
    /// (declarative config hosts are edited in the file). Set by hydration.
    pub is_db_def: bool,
    /// `ssh -J` bastion for an ssh host; `""` when none.
    pub jump: String,
    /// `[env.*]` names bound to this host (config order).
    pub envs: Vec<String>,
    /// This host backs the `[jobs] runner` env.
    pub job_runner: bool,
}

/// Format a measured host sample for the Hosts panel.
pub fn headroom_line(h: &Headroom) -> String {
    const GIB: f64 = (1024 * 1024 * 1024) as f64;
    format!(
        "{} cpu · load {} · mem {:.1}/{:.1} GiB · disk {:.0} GiB free · {} running",
        h.cpus,
        if h.load1_available {
            format!("{:.1}", f64::from(h.load1_milli) / 1000.0)
        } else {
            "unavailable".to_string()
        },
        h.mem_available_kb as f64 * 1024.0 / GIB,
        h.mem_total_kb as f64 * 1024.0 / GIB,
        h.disk_free_bytes as f64 / GIB,
        h.containers_running,
    )
}

impl HostSnapshot {
    /// One plain-words line on why the host is in its current state.
    pub fn reason(&self) -> String {
        if self.provisioning {
            return "provisioning is running now".into();
        }
        match self.state.as_str() {
            "ready" => "runtime, base image and warm volumes are in place".into(),
            "failed" if !self.error.is_empty() => self.error.clone(),
            "failed" => "the last provisioning attempt failed".into(),
            "runtime_ready" => "container runtime found; base image not delivered yet".into(),
            "image_ready" => "base image delivered; warm volumes not seeded yet".into(),
            _ if self.last_probe.is_none() => "never probed or provisioned".into(),
            _ => "probed, but not provisioned yet".into(),
        }
    }

    /// The next action key worth pressing, in plain words.
    pub fn next_action(&self) -> &'static str {
        if self.provisioning {
            return "wait for provisioning to finish";
        }
        match self.state.as_str() {
            "ready" => "none needed (r re-checks the host)",
            "failed" if self.retryable => "p retries provisioning (it also retries on its own)",
            "failed" => "fix the cause above, then p provisions again",
            _ if self.last_probe.is_none() => "r probes the host, or p provisions it",
            _ => "p provisions the host",
        }
    }

    /// The install-consent line spelled out. Consent decides whether thegn may
    /// install a container runtime on the host when it finds none.
    pub fn consent_plain(&self) -> String {
        match self.consent.as_str() {
            "granted" => "granted: thegn may install a container runtime here".into(),
            "declined" => "declined: thegn will not install a runtime here (c grants)".into(),
            "never (config)" => format!(
                "never: [host.{}] sets install_runtime = \"never\", so thegn will not install \
                 a container runtime here; install one yourself or set it to \"ask\"",
                self.name
            ),
            "auto (config)" => "auto: config lets thegn install a runtime if none is found".into(),
            c if c.starts_with("unset") => {
                "not decided: thegn asks before installing a runtime (c grants)".into()
            }
            other => other.to_string(),
        }
    }

    /// The state glyph shared by the panel, sidebar, and wizard badge:
    /// ● ready / ◐ provisioning / ✗ failed / ○ unprovisioned.
    pub fn glyph(&self) -> &'static str {
        if self.provisioning {
            "◐"
        } else {
            match self.state.as_str() {
                "ready" => "●",
                "failed" => "✗",
                _ => "○",
            }
        }
    }

    /// Terse status for row right-sides: the live step while provisioning,
    /// else the durable state.
    pub fn short_status(&self) -> String {
        if self.provisioning {
            return if self.live_status.is_empty() {
                "provisioning".into()
            } else {
                self.live_status.clone()
            };
        }
        match self.state.as_str() {
            "ready" => "ready".into(),
            "failed" => "failed".into(),
            "runtime_ready" => "runtime ready".into(),
            "image_ready" => "image ready".into(),
            "" => "unprovisioned".into(),
            other => other.to_string(),
        }
    }
}

/// The consent display tag, in the order provisioning applies it: a config
/// `never` beats any persisted answer (`host_flow::consent_answer`) and a config
/// `auto` skips the ask entirely, so only `ask` consults the per-host DB answer.
fn consent_label(policy: InstallConsent, persisted: Option<bool>) -> String {
    match (policy, persisted) {
        (InstallConsent::Never, _) => "never (config)".into(),
        (InstallConsent::Auto, _) => "auto (config)".into(),
        (InstallConsent::Ask, Some(true)) => "granted".into(),
        (InstallConsent::Ask, Some(false)) => "declined".into(),
        (InstallConsent::Ask, None) => "unset — will ask".into(),
    }
}

fn reach_kind(r: HostReach) -> &'static str {
    match r {
        HostReach::Ssh => "ssh",
        HostReach::Iroh => "iroh",
        HostReach::Cloud => "cloud",
        HostReach::Local => "local",
    }
}

/// Build the per-`[host.*]` display snapshots from the config + DB. Small DB
/// reads only — runs on the hydration thread, never the loop.
pub fn host_snapshots(cfg: &Config, db: &Db) -> Vec<HostSnapshot> {
    if cfg.host.is_empty() {
        return Vec::new();
    }
    let rows = db.hosts_all().unwrap_or_default();
    // Names carrying a DB `config_json` def (runtime-added, hence removable).
    let db_defs: std::collections::HashSet<String> = db
        .host_defs()
        .unwrap_or_default()
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    cfg.host
        .iter()
        .map(|(name, hc)| {
            let id = HostId::named(name);
            let row = rows.iter().find(|r| r.id == id);
            let image = if hc.image.trim().is_empty() {
                thegn_core::image::ImageRef::default_base().name_tag()
            } else {
                hc.image.clone()
            };
            let consent = consent_label(hc.install_runtime, row.and_then(|r| r.install_consent));
            let caps = row.and_then(|r| r.caps.as_ref());
            let mut snap = HostSnapshot {
                name: name.clone(),
                id: id.as_str().to_string(),
                reach: reach_kind(hc.reach).into(),
                target: if hc.ssh.host.trim().is_empty() {
                    reach_kind(hc.reach).into()
                } else if hc.ssh.port == 0 || hc.ssh.port == 22 {
                    hc.ssh.host.clone()
                } else {
                    format_ssh_target(&hc.ssh.host, hc.ssh.port)
                },
                state: row
                    .and_then(|r| r.state.durable_tag())
                    .unwrap_or_default()
                    .into(),
                runtime: caps
                    .and_then(|c| c.runtime.as_ref())
                    .map(|r| format!("{} {}", r.kind.as_str(), r.version))
                    .unwrap_or_default(),
                arch_os: caps
                    .map(|c| format!("{} {}", c.arch.oci_name(), c.os))
                    .or_else(|| row.and_then(|r| r.arch).map(|a| a.oci_name().to_string()))
                    .unwrap_or_default(),
                image,
                consent,
                last_probe: row.and_then(|r| r.last_probe),
                headroom: row
                    .and_then(|r| r.headroom.as_ref())
                    .map(headroom_line)
                    .unwrap_or_default(),
                last_headroom: row.and_then(|r| r.last_headroom),
                heartbeat: row.and_then(|r| r.heartbeat),
                active_step: row.and_then(|r| r.active_step.clone()),
                is_db_def: db_defs.contains(name),
                jump: hc.ssh.jump_host.trim().to_string(),
                envs: cfg
                    .env
                    .iter()
                    .filter(|(_, e)| e.host.trim() == name)
                    .map(|(n, _)| n.clone())
                    .collect(),
                ..HostSnapshot::default()
            };
            snap.job_runner = snap.envs.iter().any(|e| e == cfg.jobs.runner.trim());
            if let Some(HostState::Failed(f)) = row.map(|r| &r.state) {
                snap.error = crate::host_flow::failure_reason(f);
                snap.retryable = f.retryable;
            }
            snap.inventory = db
                .host_inventory(&id)
                .unwrap_or_default()
                .iter()
                .map(|e| {
                    format!(
                        "{} {} {}",
                        e.key.kind.as_str(),
                        e.key.digest.short(),
                        e.ref_name
                    )
                })
                .collect();
            match db.host_events_recent(&id, 5) {
                Ok(events) => {
                    snap.events = events
                        .into_iter()
                        .map(|(_, step, detail)| {
                            if detail.is_empty() {
                                step
                            } else {
                                format!("{step} — {detail}")
                            }
                        })
                        .collect();
                }
                Err(_) => snap.events_unavailable = true,
            }
            snap
        })
        .collect()
}

fn format_ssh_target(host: &str, port: u16) -> String {
    let (user, address) = host
        .rsplit_once('@')
        .map_or((None, host), |(user, address)| (Some(user), address));
    let address = if address.contains(':') && !(address.starts_with('[') && address.ends_with(']'))
    {
        format!("[{address}]")
    } else {
        address.to_string()
    };
    match user {
        Some(user) => format!("{user}@{address}:{port}"),
        None => format!("{address}:{port}"),
    }
}

/// Merge the loop's live per-host view onto the DB-built snapshots. Called on
/// the loop after a [`HostRuntime`] drain (I/O-free).
pub fn merge_live(hosts: &mut [HostSnapshot], rt: &HostRuntime) {
    for h in hosts.iter_mut() {
        let Some(v) = rt.state.get(&h.id) else {
            continue;
        };
        h.provisioning = v.provisioning;
        h.live_status = rt.status_line(&h.id).unwrap_or_default();
        if let Some(f) = &v.failed {
            h.state = "failed".into();
            h.error = crate::host_flow::failure_reason(f);
            h.retryable = f.retryable;
        } else if v.ready {
            h.state = "ready".into();
            h.error.clear();
            h.retryable = false;
        }
    }
}

/// Clip to `max` chars with an ellipsis (badge/status hygiene).
fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", cut.trim_end())
}

/// The wizard's per-env host-readiness badges: ENV KEY → a short dim string
/// (`✓ ready` / `◐ <step>` / `✗ failed` / `○ new`) for envs bound to a
/// `[host.*]` entry. Envs without a host binding get no badge.
pub fn wizard_host_badges(cfg: &Config, hosts: &[HostSnapshot]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for (key, envc) in &cfg.env {
        let host = envc.host.trim();
        if host.is_empty() {
            continue;
        }
        let badge = match hosts.iter().find(|h| h.name == host) {
            None => "○ unknown host".to_string(),
            Some(h) if h.provisioning => format!("◐ {}", clip(&h.short_status(), 18)),
            Some(h) => match h.state.as_str() {
                "ready" => "✓ ready".into(),
                "failed" => "✗ failed".into(),
                _ => "○ new".into(),
            },
        };
        out.insert(key.clone(), badge);
    }
    out
}

/// Decorate the tab-bar placement chip with the backing host's state:
/// ready (`None`) ⇒ unchanged; failed ⇒ `<kind> !`; otherwise `<kind> ~<s>`.
pub fn decorate_placement_kind(kind: &str, status: Option<&str>) -> String {
    match status {
        None => kind.to_string(),
        Some("failed") => format!("{kind} !"),
        Some(s) => format!("{kind} ~{}", clip(s, 14)),
    }
}

/// The chip status for an env's backing host: `None` when the env has no
/// host binding or the host is ready; `Some("failed")`; else a short
/// in-progress marker (the persisted mid-drive step, or "pending").
pub fn env_host_status(cfg: &Config, env_name: &str, hosts: &[HostSnapshot]) -> Option<String> {
    let host = cfg.env.get(env_name)?.host.trim().to_string();
    if host.is_empty() {
        return None;
    }
    let h = hosts.iter().find(|h| h.name == host)?;
    match h.state.as_str() {
        "ready" => None,
        "failed" => Some("failed".into()),
        _ => Some(
            h.active_step
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "pending".into()),
        ),
    }
}

/// Spawn an off-loop provision (or, when `reprobe`, a probe-TTL reset then
/// provision) for `name`, returning the status line to show. Shared by the
/// panel's `p`/`r` keys and the host-action menu's provision/re-probe items.
/// The outcome flows back through the [`HostUiEvent`](crate::host_flow::HostUiEvent)
/// channel like every other driver, so failures surface in the panel.
pub(crate) fn drive_host(
    name: &str,
    reprobe: bool,
    cfg: &Config,
    host_ui: &crate::host_flow::HostUiTx,
) -> String {
    if !crate::channel_state::allows(thegn_core::channel::Feature::Providers) {
        return format!("host {name}: hosts are dev-channel only (THEGN_CHANNEL=dev)");
    }
    let Some(binding) = cfg.host_binding(name) else {
        return format!("host {name}: invalid [host.{name}] config");
    };
    let status = if reprobe {
        format!("re-probing {name}…")
    } else {
        format!("provisioning {name}…")
    };
    let ui = host_ui.clone();
    tokio::task::spawn_blocking(move || {
        if reprobe && let Ok(db) = Db::open() {
            // best-effort: a failed reset just means the fast path may still
            // short-circuit; the drive below re-probes anyway.
            let _ = db.host_touch_probe(&binding.id, 0);
        }
        let _ = crate::host_flow::ensure_host_ready(
            // best-effort: interactive heal drive: step failures surface via host events; the outer result is consent/abort
            &binding,
            crate::host_flow::ConsentPolicy::Interactive,
            &mut |_| {},
            Some(&ui),
            &mut |reach| thegn_svc::host::runner_for(reach),
        );
    });
    status
}

/// Why `c` cannot record a useful install grant for this host: a config
/// `install_runtime = "never"` beats any persisted answer
/// (`host_flow::consent_answer`), so offering the grant would promise an
/// install that provisioning then refuses.
pub(crate) fn grant_refusal(cfg: &Config, host: &str) -> Option<String> {
    let name = host.strip_prefix("host:").unwrap_or(host);
    cfg.host
        .get(name)
        .is_some_and(|host| host.install_runtime == InstallConsent::Never)
        .then(|| {
            format!(
                "host {}: [host.{}] sets install_runtime = \"never\"; c cannot override it \
                 (install a runtime yourself or set it to \"ask\")",
                name, name
            )
        })
}

/// A `Section::Hosts` action key: `p` provision, `r` re-probe (reset the
/// probe TTL, then provision), `c` grant install consent (confirmed), `x`
/// forget the cached host state (confirmed). Returns whether the key was
/// claimed. Provisions run off-loop; their result comes back through the
/// same [`HostUiEvent`](crate::host_flow::HostUiEvent) channel as every
/// other driver, so failures surface in the panel — never swallowed.
pub(crate) fn panel_key(
    key: termwiz::input::KeyCode,
    cursor: usize,
    model: &mut crate::chrome::FrameModel,
    cfg: &Config,
    host_ui: Option<&crate::host_flow::HostUiTx>,
    active_menu: &mut Option<crate::menu::MenuOverlay>,
) -> bool {
    use termwiz::input::KeyCode::Char;
    let Some(h) = model.panel.hosts.get(cursor) else {
        return false;
    };
    let (name, id) = (h.name.clone(), h.id.clone());
    match key {
        Char(c @ ('p' | 'r')) => {
            if let Some(host_ui) = host_ui {
                model.status = drive_host(&name, c == 'r', cfg, host_ui);
            }
            true
        }
        Char('c') => {
            if let Some(refusal) = grant_refusal(cfg, &id) {
                model.status = refusal;
                return true;
            }
            *active_menu = Some(crate::menu::confirm_menu(
                format!("⚙ grant install on {name}?"),
                format!(
                    "Record install consent for {name}: thegn may bootstrap a \
                     container runtime there on the next provision. Persists until \
                     you remove the host's cached state."
                ),
                "host-grant",
                id,
                false,
            ));
            true
        }
        Char('x') => {
            *active_menu = Some(crate::menu::confirm_menu(
                format!("✕ forget cached state for {name}?"),
                format!(
                    "Removes {name}'s cached row, inventory, and event trail from the \
                     local DB. Nothing on the machine itself is touched; the next use \
                     re-probes and re-provisions from scratch."
                ),
                "host-rm",
                id,
                true,
            ));
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{ProvisionState, ProvisionStepView};
    use crate::host_flow::HostUiEvent;
    use thegn_core::host::{HostCaps, HostFailure, HostStep};

    fn cfg_with_host(name: &str) -> Config {
        let mut cfg = Config::default();
        cfg.host.insert(
            name.into(),
            thegn_core::host_config::HostConfig {
                reach: HostReach::Local,
                ..Default::default()
            },
        );
        cfg
    }

    fn seeded_db(name: &str, state: &HostState, caps: Option<&HostCaps>) -> Db {
        let db = Db::open_memory().unwrap();
        let id = HostId::named(name);
        db.host_checkpoint(&id, name, "local", state, caps, 100)
            .unwrap();
        db
    }

    #[test]
    fn snapshots_cover_every_config_host_even_without_db_rows() {
        let cfg = cfg_with_host("box");
        let db = Db::open_memory().unwrap();
        let snaps = host_snapshots(&cfg, &db);
        assert_eq!(snaps.len(), 1);
        let s = &snaps[0];
        assert_eq!(s.name, "box");
        assert_eq!(s.id, "host:box");
        assert_eq!(s.reach, "local");
        assert_eq!(s.target, "local");
        assert_eq!(s.state, "");
        assert_eq!(s.glyph(), "○");
        assert_eq!(s.short_status(), "unprovisioned");
        assert!(s.image.contains("thegn-sandbox"), "{}", s.image);
        assert!(s.consent.contains("will ask"), "{}", s.consent);
        // No [host.*] entries ⇒ no snapshots (and no DB reads worth making).
        assert!(host_snapshots(&Config::default(), &db).is_empty());
    }

    #[test]
    fn job_runner_indicator_trims_the_configured_runner() {
        // `[jobs] runner = " sp "` passes validation and resolves (both
        // trim), so the host UI indicator must trim too.
        let mut cfg = cfg_with_host("box");
        cfg.env.insert(
            "sp".into(),
            thegn_core::config::EnvConfig {
                host: "box".into(),
                ..Default::default()
            },
        );
        cfg.jobs.runner = " sp ".into();
        let db = Db::open_memory().unwrap();
        let s = &host_snapshots(&cfg, &db)[0];
        assert_eq!(s.envs, vec!["sp".to_string()]);
        assert!(s.job_runner, "trimmed runner should mark the host");
    }

    #[test]
    fn snapshots_include_the_configured_ssh_reach_target() {
        let mut cfg = cfg_with_host("box");
        let host = cfg.host.get_mut("box").unwrap();
        host.reach = HostReach::Ssh;
        host.ssh.host = "builder.example".into();
        host.ssh.port = 2222;
        let db = Db::open_memory().unwrap();
        assert_eq!(host_snapshots(&cfg, &db)[0].target, "builder.example:2222");
    }

    #[test]
    fn snapshots_bracket_ipv6_ssh_targets_when_adding_a_port() {
        let mut cfg = cfg_with_host("box");
        let host = cfg.host.get_mut("box").unwrap();
        host.reach = HostReach::Ssh;
        host.ssh.host = "::1".into();
        host.ssh.port = 2222;
        let db = Db::open_memory().unwrap();
        assert_eq!(host_snapshots(&cfg, &db)[0].target, "[::1]:2222");
    }

    #[test]
    fn snapshots_join_db_state_caps_inventory_and_events() {
        let cfg = cfg_with_host("box");
        let caps =
            HostCaps::parse_probe("ARCH=x86_64\nOS=linux\nPODMAN=5.0\nPKGMGR=apt\n").unwrap();
        let db = seeded_db("box", &HostState::Ready, Some(&caps));
        let id = HostId::named("box");
        db.host_touch_probe(&id, 90).unwrap();
        db.host_set_consent(&id, true, 91).unwrap();
        db.host_event(&id, "deliver", "delivered 11111111 via oci", 92)
            .unwrap();
        let digest = thegn_core::image::Digest::from_hex(&"1".repeat(64)).unwrap();
        db.host_inventory_put(&thegn_core::inventory::InventoryEntry {
            key: thegn_core::inventory::InventoryKey {
                host: id.clone(),
                kind: thegn_core::inventory::ArtifactKind::Image,
                digest,
                arch: thegn_core::host::Arch::Amd64,
            },
            ref_name: "ghcr.io/x/base:v1".into(),
            present_at: 93,
            verified_at: None,
            size_bytes: None,
        })
        .unwrap();

        let s = &host_snapshots(&cfg, &db)[0];
        assert_eq!(s.state, "ready");
        assert_eq!(s.glyph(), "●");
        assert_eq!(s.runtime, "podman 5.0");
        assert!(s.arch_os.contains("linux"), "{}", s.arch_os);
        assert_eq!(s.consent, "granted");
        assert_eq!(s.last_probe, Some(90));
        assert_eq!(s.inventory.len(), 1);
        assert!(s.inventory[0].starts_with("image "), "{}", s.inventory[0]);
        assert!(s.inventory[0].contains("ghcr.io/x/base:v1"));
        assert_eq!(s.events.len(), 1);
        assert!(s.events[0].contains("deliver — delivered"));
        assert!(s.error.is_empty());
    }

    #[test]
    fn failed_snapshot_carries_the_failure_reason() {
        let cfg = cfg_with_host("box");
        let db = seeded_db(
            "box",
            &HostState::Failed(HostFailure {
                step: HostStep::Deliver,
                error: "registry unreachable".into(),
                retryable: true,
            }),
            None,
        );
        let s = &host_snapshots(&cfg, &db)[0];
        assert_eq!(s.state, "failed");
        assert_eq!(s.glyph(), "✗");
        assert!(s.error.contains("registry unreachable"), "{}", s.error);
    }

    fn runtime_with(events: Vec<HostUiEvent>) -> HostRuntime {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        for e in events {
            tx.send(e).unwrap();
        }
        let mut rt = HostRuntime::new(rx);
        rt.drain_all(false);
        rt
    }

    #[test]
    fn merge_live_overlays_progress_ready_and_failure() {
        let rt = runtime_with(vec![
            HostUiEvent::Progress {
                host: "host:a".into(),
                steps: vec![ProvisionStepView {
                    label: "transfer image".into(),
                    state: ProvisionState::Active,
                    detail: Some("42 MiB".into()),
                }],
            },
            HostUiEvent::Done {
                host: "host:b".into(),
                result: Ok(()),
            },
            HostUiEvent::Done {
                host: "host:c".into(),
                result: Err(HostFailure {
                    step: HostStep::Connect,
                    error: "timeout".into(),
                    retryable: true,
                }),
            },
        ]);
        let mk = |name: &str| HostSnapshot {
            name: name.into(),
            id: format!("host:{name}"),
            ..Default::default()
        };
        let mut hosts = vec![mk("a"), mk("b"), mk("c"), mk("d")];
        merge_live(&mut hosts, &rt);
        assert!(hosts[0].provisioning);
        assert_eq!(hosts[0].glyph(), "◐");
        assert!(hosts[0].live_status.contains("transfer image"));
        assert_eq!(hosts[1].state, "ready");
        assert!(!hosts[1].provisioning);
        assert_eq!(hosts[2].state, "failed");
        assert!(hosts[2].error.contains("timeout"));
        // Untouched host stays at its DB-built defaults.
        assert_eq!(hosts[3], mk("d"));
    }

    fn env_on_host(cfg: &mut Config, env: &str, host: &str) {
        cfg.env.insert(
            env.into(),
            thegn_core::config::EnvConfig {
                host: host.into(),
                ..Default::default()
            },
        );
    }

    #[test]
    fn wizard_badges_map_env_keys_to_host_states() {
        let mut cfg = cfg_with_host("box");
        env_on_host(&mut cfg, "prod", "box");
        env_on_host(&mut cfg, "ghost", "nowhere");
        env_on_host(&mut cfg, "plain", "");
        let hosts = vec![HostSnapshot {
            name: "box".into(),
            id: "host:box".into(),
            state: "ready".into(),
            ..Default::default()
        }];
        let badges = wizard_host_badges(&cfg, &hosts);
        assert_eq!(badges.get("prod").map(String::as_str), Some("✓ ready"));
        assert_eq!(
            badges.get("ghost").map(String::as_str),
            Some("○ unknown host")
        );
        assert!(!badges.contains_key("plain"), "no host binding ⇒ no badge");

        // Failed / provisioning / new variants.
        let variants = [
            ("failed", false, "✗ failed"),
            ("", false, "○ new"),
            ("image_ready", false, "○ new"),
        ];
        for (state, prov, want) in variants {
            let hosts = vec![HostSnapshot {
                name: "box".into(),
                state: state.into(),
                provisioning: prov,
                ..Default::default()
            }];
            assert_eq!(
                wizard_host_badges(&cfg, &hosts)
                    .get("prod")
                    .map(String::as_str),
                Some(want),
                "state={state}"
            );
        }
        let hosts = vec![HostSnapshot {
            name: "box".into(),
            provisioning: true,
            live_status: "transfer image — 42 MiB / 1 GiB of things".into(),
            ..Default::default()
        }];
        let b = wizard_host_badges(&cfg, &hosts);
        let badge = b.get("prod").unwrap();
        assert!(badge.starts_with("◐ "), "{badge}");
        assert!(badge.chars().count() <= 20, "clipped: {badge}");
    }

    #[test]
    fn decorate_placement_kind_marks_failed_and_in_progress() {
        assert_eq!(decorate_placement_kind("ssh", None), "ssh");
        assert_eq!(decorate_placement_kind("ssh", Some("failed")), "ssh !");
        assert_eq!(
            decorate_placement_kind("ssh", Some("deliver")),
            "ssh ~deliver"
        );
        // Long statuses are clipped so the chip can't eat the tab bar:
        // "ssh" + " ~" + at most 14 status chars.
        let d = decorate_placement_kind("ssh", Some("a very very long step name"));
        assert!(d.chars().count() <= 3 + 2 + 14, "{d}");
    }

    #[test]
    fn env_host_status_resolves_the_bound_hosts_state() {
        let mut cfg = cfg_with_host("box");
        env_on_host(&mut cfg, "prod", "box");
        env_on_host(&mut cfg, "plain", "");
        let host = |state: &str, step: Option<&str>| HostSnapshot {
            name: "box".into(),
            state: state.into(),
            active_step: step.map(String::from),
            ..Default::default()
        };
        assert_eq!(env_host_status(&cfg, "prod", &[host("ready", None)]), None);
        assert_eq!(
            env_host_status(&cfg, "prod", &[host("failed", None)]).as_deref(),
            Some("failed")
        );
        assert_eq!(
            env_host_status(&cfg, "prod", &[host("", Some("deliver"))]).as_deref(),
            Some("deliver")
        );
        assert_eq!(
            env_host_status(&cfg, "prod", &[host("image_ready", None)]).as_deref(),
            Some("pending")
        );
        // No binding / unknown env / no snapshot ⇒ no decoration.
        assert_eq!(
            env_host_status(&cfg, "plain", &[host("failed", None)]),
            None
        );
        assert_eq!(env_host_status(&cfg, "nope", &[host("failed", None)]), None);
        assert_eq!(env_host_status(&cfg, "prod", &[]), None);
    }

    #[test]
    fn short_status_prefers_the_live_step_while_provisioning() {
        let mut h = HostSnapshot {
            state: "image_ready".into(),
            ..Default::default()
        };
        assert_eq!(h.short_status(), "image ready");
        h.provisioning = true;
        assert_eq!(h.short_status(), "provisioning");
        h.live_status = "seed cargo".into();
        assert_eq!(h.short_status(), "seed cargo");
    }

    #[test]
    fn consent_label_follows_provisioning_precedence() {
        // Config `never` beats a persisted grant (consent_answer refuses first),
        // and config `auto` skips the ask, so a stored decline is moot.
        assert_eq!(
            consent_label(InstallConsent::Never, Some(true)),
            "never (config)"
        );
        assert_eq!(
            consent_label(InstallConsent::Auto, Some(false)),
            "auto (config)"
        );
        assert_eq!(consent_label(InstallConsent::Ask, Some(true)), "granted");
        assert_eq!(consent_label(InstallConsent::Ask, Some(false)), "declined");
        assert_eq!(consent_label(InstallConsent::Ask, None), "unset — will ask");
        let h = HostSnapshot {
            name: "ws".into(),
            consent: "never (config)".into(),
            ..Default::default()
        };
        let plain = h.consent_plain();
        assert!(
            plain.contains("[host.ws]") && plain.contains("will not install"),
            "{plain}"
        );
        assert!(
            !plain.contains("c grants"),
            "c cannot override config never: {plain}"
        );
    }

    #[test]
    fn hosts_panel_grant_key_refuses_never_without_opening_confirmation() {
        let mut cfg = Config::default();
        cfg.host.insert(
            "ws".into(),
            thegn_core::host_config::HostConfig {
                install_runtime: InstallConsent::Never,
                ..Default::default()
            },
        );
        let mut model = crate::chrome::FrameModel::default();
        model.panel.hosts.push(HostSnapshot {
            name: "ws".into(),
            id: "host:ws".into(),
            consent: consent_label(InstallConsent::Never, None),
            ..Default::default()
        });
        let mut menu = None;

        assert!(panel_key(
            termwiz::input::KeyCode::Char('c'),
            0,
            &mut model,
            &cfg,
            None,
            &mut menu,
        ));
        let refusal = model.status.as_str();
        assert!(
            refusal.contains("[host.ws]") && refusal.contains("cannot override"),
            "{refusal}"
        );
        assert!(menu.is_none(), "never policy must not open a confirmation");
    }

    #[test]
    fn headroom_line_formats_capacity_and_load() {
        let sample = Headroom {
            cpus: 8,
            mem_total_kb: 32 * 1024 * 1024,
            mem_available_kb: 16 * 1024 * 1024,
            load1_milli: 2500,
            load1_available: true,
            disk_free_bytes: 40 * 1024 * 1024 * 1024,
            disk_free_available: true,
            containers_running: 3,
        };
        assert_eq!(
            headroom_line(&sample),
            "8 cpu · load 2.5 · mem 16.0/32.0 GiB · disk 40 GiB free · 3 running"
        );
    }

    #[test]
    fn headroom_line_keeps_missing_load_distinct_from_measured_zero() {
        let mut sample = Headroom {
            cpus: 4,
            mem_total_kb: 8 * 1024 * 1024,
            mem_available_kb: 4 * 1024 * 1024,
            load1_milli: 0,
            load1_available: false,
            disk_free_bytes: 0,
            disk_free_available: false,
            containers_running: 0,
        };
        assert!(headroom_line(&sample).contains("load unavailable"));

        sample.load1_available = true;
        assert!(headroom_line(&sample).contains("load 0.0"));
    }
}
