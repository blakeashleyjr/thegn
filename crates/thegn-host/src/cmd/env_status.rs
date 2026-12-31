//! `thegn env status [--watch] [--json]` — the live health of the current
//! worktree's remote sandbox, on any exec-capable provider (OpenSpec
//! `remote-sandbox-visibility`, slice 2).
//!
//! One report joins the provider's inventory row (state, created, size,
//! region), the lifetime left before `max_lifetime_secs`, the fleet price of
//! that one row, and the one-shot health probe from
//! `thegn_core::remote_health`. A sandbox the provider reports asleep is not
//! probed: a probe would wake and bill it. The same report is served read-only
//! over the control API (`env.status`, `GET /v1/env/status`) and MCP.
//!
//! Blocking: callers on an async runtime run [`control_report`] on a blocking
//! worker.

use anyhow::{Result, anyhow, bail};
use thegn_core::config::Config;
use thegn_core::outln;
use thegn_core::placement::fleet_cost::{self, FleetRow, FleetView};
use thegn_core::remote_health::{self, HealthSample};
use thegn_svc::provider::{InventoryReport, SandboxInfo};

use super::fleet_inspect::{HealthReport, health_lines};

/// Default `--watch` refresh period.
const DEFAULT_INTERVAL_SECS: u64 = 5;

#[derive(Debug, Clone, clap::Args)]
pub struct StatusArgs {
    /// Re-probe every `--interval` seconds and print restart / OOM events as
    /// they are classified (Ctrl-C to stop).
    #[arg(long)]
    pub watch: bool,
    /// Seconds between `--watch` refreshes.
    #[arg(long, value_name = "SECS", default_value_t = DEFAULT_INTERVAL_SECS, requires = "watch")]
    pub interval: u64,
    /// One JSON object per report (one line per refresh with `--watch`).
    #[arg(long)]
    pub json: bool,
    #[command(flatten)]
    pub target: super::target::WorktreeTarget,
}

/// One sandbox's cost at "now" from the bundled price table, `[placement.price]`,
/// or Sprites' per-sprite usage API.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct CostView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub burn_usd_per_hour: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accrued_usd: Option<f64>,
}

/// The `env status` report (also the `env.status` control payload).
#[derive(Debug, serde::Serialize)]
pub struct EnvStatusReport {
    pub generated_ms: i64,
    pub worktree: String,
    pub env: String,
    pub provider: String,
    pub sandbox_id: String,
    /// Provider state (`running`, `warm`, `cold`, `stopped`, …); `None` when
    /// the inventory could not be read or has no row for the sandbox.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<CostView>,
    /// Why the inventory row is missing (read failed, partial listing).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inventory_note: Option<String>,
    /// Set while the last copy of local commits and edits into the sandbox
    /// failed; absent once a copy succeeds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_changes: Option<String>,
    pub health: HealthReport,
    /// SSH placement facts; provider sandbox fields are empty for this report.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh: Option<crate::ssh_probe::SshStatus>,
}

/// Provider states that mean "not running": probing would wake (and bill) it.
pub(crate) fn is_asleep(state: &str) -> bool {
    matches!(
        state.trim().to_ascii_lowercase().as_str(),
        "cold" | "stopped" | "suspended" | "paused" | "exited" | "hibernating" | "sleeping"
    )
}

/// The fleet price of one inventory row at `now_ms`.
fn row_cost(cfg: &Config, row: FleetRow, now_ms: i64) -> Option<CostView> {
    let id = row.id.clone();
    let view = FleetView {
        rows: vec![row],
        ..FleetView::default()
    };
    let cost = fleet_cost::fleet_cost(
        &view,
        fleet_cost::BUNDLED_PRICES,
        &cfg.placement.price,
        now_ms,
    );
    cost.per_row
        .into_iter()
        .find(|r| r.id == id)
        .map(|r| CostView {
            burn_usd_per_hour: r.burn_usd_per_hour,
            accrued_usd: r.accrued_usd,
        })
}

fn sprites_usage_cost(
    reading: &thegn_svc::sprites::usage::UsageReading,
    created_ms: Option<i64>,
    now_ms: i64,
) -> Option<CostView> {
    if !reading.reported {
        return None;
    }
    let created_ms = created_ms?;
    let elapsed_hours = now_ms.saturating_sub(created_ms).max(1) as f64 / 3_600_000.0;
    let accrued_usd = fleet_cost::sprites_usd(
        reading.usage.cpu_seconds / 3600.0,
        reading.usage.reserved_gb_hours,
    );
    Some(CostView {
        burn_usd_per_hour: Some(accrued_usd / elapsed_hours),
        accrued_usd: Some(accrued_usd),
    })
}

fn sprites_usage_cost_or_listed(
    reading: Option<&thegn_svc::sprites::usage::UsageReading>,
    listed: Option<CostView>,
    created_ms: Option<i64>,
    now_ms: i64,
) -> Option<CostView> {
    reading
        .and_then(|reading| sprites_usage_cost(reading, created_ms, now_ms))
        .or(listed)
}

/// The Sprites usage API is addressed by the sprite name, which inventory
/// carries in `id`; `name` is the provider's optional API id.
fn sprites_usage_name(row: &SandboxInfo) -> &str {
    &row.id
}

/// Build the report for `worktree` (or the resolved current one). Reads the
/// provider inventory and runs one probe unless the sandbox is asleep.
pub(crate) fn build_report(cfg: &Config, worktree: Option<String>) -> Result<EnvStatusReport> {
    // Resolve the worktree once: with no `--worktree` each resolution spawns
    // `git rev-parse`, and `--watch` builds a report every interval.
    let wt = super::resolve_worktree(worktree)
        .to_string_lossy()
        .into_owned();
    let env = super::env::resolve_for_resolved(cfg, &wt)?;
    if let thegn_core::placement::Placement::Ssh(ssh) = &env.placement {
        let location =
            thegn_core::remote::GitLoc::for_worktree_op(std::path::Path::new(&wt), "env status")
                .map_err(anyhow::Error::msg)?;
        let remote_path = match location {
            thegn_core::remote::GitLoc::Remote { path, .. } => Some(path),
            thegn_core::remote::GitLoc::Local(_) | thegn_core::remote::GitLoc::Provider { .. } => {
                None
            }
        };
        let ssh_status = crate::ssh_probe::probe(ssh, remote_path.as_deref());
        return Ok(ssh_report(env.name, wt, ssh_status));
    }
    let id = match &env.placement {
        thegn_core::placement::Placement::Provider(p) => p.id.trim().to_string(),
        thegn_core::placement::Placement::Local
        | thegn_core::placement::Placement::Ssh(_)
        | thegn_core::placement::Placement::K8s(_)
        | thegn_core::placement::Placement::AgentOnly { .. } => String::new(),
    };
    if id.is_empty() {
        bail!(
            "env {} has no remote sandbox for this worktree (placement {})",
            env.name,
            env.placement.label()
        );
    }
    let pc = &cfg
        .env
        .get(&env.name)
        .ok_or_else(|| anyhow!("env {} has no provider config", env.name))?
        .provider;
    let provider = crate::provider_factory::provider_for_inventory(pc)
        .map_err(|reason| anyhow!("env {}: {reason}", env.name))?;
    let provider_name = pc.provider.trim().to_string();
    let now_ms = thegn_core::util::now_ms();

    let (info, inventory_note) =
        match crate::agent::block_on_provider(|| async { provider.inventory().await }) {
            Ok(InventoryReport::Complete(rows)) => match find_row(rows, &id) {
                Some(row) => (Some(row), None),
                None => (
                    None,
                    Some("the provider does not list this sandbox".to_string()),
                ),
            },
            Ok(InventoryReport::Partial { rows, reason }) => match find_row(rows, &id) {
                Some(row) => (Some(row), None),
                None => (
                    None,
                    Some(format!("not in the (partial) listing: {reason}")),
                ),
            },
            Err(error) => (None, Some(format!("inventory read failed: {error:#}"))),
        };
    let lifetime_left =
        status_lifetime_left(&provider, &id, info.as_ref(), pc.max_lifetime_secs, now_ms);
    let state = info.as_ref().and_then(|i| i.state.clone());
    let health = match state.as_deref() {
        Some(s) if is_asleep(s) => super::fleet_inspect::unprobed_report(
            format!("not probed: the sandbox is {s} (a probe would wake and bill it)"),
            lifetime_left,
        ),
        _ => super::fleet_inspect::probe_provider(&provider, &id, lifetime_left, "sandbox"),
    };
    let cost = info.as_ref().and_then(|i| {
        let listed = row_cost(
            cfg,
            FleetRow {
                provider: provider_name.clone(),
                env: env.name.clone(),
                id: id.clone(),
                name: i.name.clone(),
                state: i.state.clone(),
                size: i.size.clone(),
                region: i.region.clone(),
                created_ms: i.created_at_ms,
                worktree: Some(wt.clone()),
                unrecorded: false,
            },
            now_ms,
        );
        if listed
            .as_ref()
            .is_some_and(|cost| cost.burn_usd_per_hour.is_some())
        {
            return listed;
        }
        let thegn_svc::provider::Provider::Sprites(sprites) = &provider else {
            return listed;
        };
        let Some(created_ms) = i.created_at_ms else {
            return listed;
        };
        let start = thegn_svc::sprites::usage::usage_window_start(created_ms / 1000);
        let since = chrono::DateTime::<chrono::Utc>::from_timestamp(start, 0)
            .unwrap_or_default()
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let reading = crate::agent::block_on_provider(|| async {
            sprites
                .usage_reading_since(sprites_usage_name(i), &since)
                .await
        });
        let reading = reading.unwrap_or_default();
        sprites_usage_cost_or_listed(reading.as_ref(), listed, i.created_at_ms, now_ms)
    });
    let local_changes = crate::parity::current_uncopied_message(&wt);
    Ok(EnvStatusReport {
        generated_ms: now_ms,
        worktree: wt,
        env: env.name.clone(),
        provider: provider_name,
        sandbox_id: id,
        state,
        created_at_ms: info.as_ref().and_then(|i| i.created_at_ms),
        size: info.as_ref().and_then(|i| i.size.clone()),
        region: info.as_ref().and_then(|i| i.region.clone()),
        cost,
        inventory_note,
        local_changes,
        health,
        ssh: None,
    })
}

/// When a sprite's lifetime started: the later of the API `created_at` and
/// the `created_at` of this scope's ledger record for `name`; either alone
/// when the other is unknown. A record of another scope or provider, a
/// disowned record, or an unreadable one is ignored.
fn sprite_lifetime_start_ms(
    scope: &thegn_svc::sprites::ledger::OwnerScope,
    name: &str,
    api_ms: Option<i64>,
) -> Option<i64> {
    let record_ms = thegn_svc::sprites::ledger::scoped_record(scope, name)
        .ok()
        .flatten()
        .filter(|record| record.created_at > 0)
        .and_then(|record| record.created_at.checked_mul(1000));
    match (api_ms, record_ms) {
        (Some(api), Some(record)) => Some(api.max(record)),
        (api, record) => api.or(record),
    }
}

/// Lifetime shown by status. The resolved placement ID is the provider's
/// sandbox name and ledger key, even when an API row exposes a separate ID.
fn status_lifetime_left(
    provider: &thegn_svc::provider::Provider,
    id: &str,
    info: Option<&SandboxInfo>,
    max_lifetime_secs: u64,
    now_ms: i64,
) -> Option<i64> {
    let api_created_ms = info.and_then(|row| row.created_at_ms);
    let lifetime_start_ms = match provider {
        thegn_svc::provider::Provider::Sprites(sprites) => match sprites.scope() {
            Some(scope) => sprite_lifetime_start_ms(scope, id, api_created_ms),
            None => api_created_ms,
        },
        _ => api_created_ms,
    };
    super::fleet_inspect::lifetime_left_from_ms(lifetime_start_ms, max_lifetime_secs, now_ms)
}

fn ssh_report(env: String, worktree: String, ssh: crate::ssh_probe::SshStatus) -> EnvStatusReport {
    EnvStatusReport {
        generated_ms: thegn_core::util::now_ms(),
        worktree,
        env,
        provider: "ssh".into(),
        sandbox_id: String::new(),
        state: Some(if ssh.reachable {
            "reachable".into()
        } else {
            "unreachable".into()
        }),
        created_at_ms: None,
        size: None,
        region: None,
        cost: None,
        inventory_note: None,
        local_changes: None,
        health: super::fleet_inspect::unprobed_report(
            "SSH worktree; provider health sampling does not apply".into(),
            None,
        ),
        ssh: Some(ssh),
    }
}

fn find_row(rows: Vec<SandboxInfo>, id: &str) -> Option<SandboxInfo> {
    rows.into_iter().find(|row| row.id == id)
}

/// The control-API / MCP payload: the report as sanitized JSON.
pub(crate) fn control_report(cfg: &Config, worktree: &str) -> Result<serde_json::Value> {
    let report = build_report(cfg, Some(worktree.to_string()))?;
    let mut value = serde_json::to_value(report)?;
    super::fleet::sanitize_json(&mut value);
    Ok(value)
}

/// The human lines of one report.
pub(crate) fn report_lines(report: &EnvStatusReport) -> Vec<String> {
    let clean = |s: &str| super::fleet::sanitize_text(s, 128);
    let mut head = format!(
        "sandbox {}  env {}  provider {}  state {}",
        clean(&report.sandbox_id),
        clean(&report.env),
        clean(&report.provider),
        report
            .state
            .as_deref()
            .map(clean)
            .unwrap_or_else(|| "-".into()),
    );
    if let Some(size) = &report.size {
        head.push_str(&format!("  size {}", clean(size)));
    }
    if let Some(region) = &report.region {
        head.push_str(&format!("  region {}", clean(region)));
    }
    let mut lines = vec![head];
    if let Some(ssh) = &report.ssh {
        lines.push(format!(
            "ssh host {}  {}  worktree {}",
            super::fleet::sanitize_text(&ssh.host, 128),
            if ssh.reachable {
                "reachable"
            } else {
                "unreachable"
            },
            ssh.worktree_path
                .as_deref()
                .map(|path| super::fleet::sanitize_text(path, 256))
                .unwrap_or_else(|| "unknown".into()),
        ));
        lines.push(format!(
            "dtach {}  mosh-server {}",
            probe_word(ssh.dtach),
            probe_word(ssh.mosh_server),
        ));
    }
    if let Some(cost) = &report.cost {
        let burn = cost
            .burn_usd_per_hour
            .map(|v| format!("${v:.4}/h"))
            .unwrap_or_else(|| "unpriced".into());
        let accrued = cost
            .accrued_usd
            .map(|v| format!("  accrued ${v:.2}"))
            .unwrap_or_default();
        lines.push(format!("cost {burn}{accrued}"));
    }
    if let Some(note) = &report.inventory_note {
        lines.push(format!(
            "! inventory: {}",
            super::fleet::sanitize_text(note, 256)
        ));
    }
    if let Some(note) = &report.local_changes {
        lines.push(format!("! {}", super::fleet::sanitize_text(note, 256)));
    }
    lines.extend(health_lines(&report.health));
    lines
}

fn probe_word(present: Option<bool>) -> &'static str {
    match present {
        Some(true) => "present",
        Some(false) => "absent",
        None => "unknown",
    }
}

/// New restart, OOM and disk-pressure events between the previous sample and this report's,
/// as warning lines; updates `prev` to this report's sample.
pub(crate) fn watch_events(
    prev: &mut Option<HealthSample>,
    report: &EnvStatusReport,
) -> Vec<String> {
    let Some(cur) = &report.health.sample else {
        return Vec::new();
    };
    let lines = remote_health::classify(prev.as_ref(), cur)
        .iter()
        .map(|event| remote_health::warning("sandbox", event))
        .collect();
    let mut cur = cur.clone();
    cur.carry_disk_pressure(prev.as_ref());
    *prev = Some(cur);
    lines
}

pub fn run(cfg: &Config, args: StatusArgs) -> Result<()> {
    let worktree = args.target.get();
    if !args.watch {
        let report = build_report(cfg, worktree)?;
        return print_report(&report, args.json);
    }
    let interval = std::time::Duration::from_secs(args.interval.max(1));
    let mut prev: Option<HealthSample> = None;
    loop {
        let report = build_report(cfg, worktree.clone())?;
        print_report(&report, args.json)?;
        if !args.json {
            for line in watch_events(&mut prev, &report) {
                outln!("! event: {}", super::fleet::sanitize_text(&line, 256));
            }
            outln!("");
        } else {
            // JSON mode: advance `prev` only; the events are carried in the report.
            drop(watch_events(&mut prev, &report));
        }
        std::thread::sleep(interval);
    }
}

fn print_report(report: &EnvStatusReport, json: bool) -> Result<()> {
    if json {
        return super::emit_json(report);
    }
    outln!("{}", report_lines(report).join("\n"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(probe: &str) -> EnvStatusReport {
        let health = super::super::fleet_inspect::health_report_for_tests(probe);
        EnvStatusReport {
            generated_ms: 1,
            worktree: "/w".into(),
            env: "vx".into(),
            provider: "vercel".into(),
            sandbox_id: "sb1".into(),
            state: Some("running".into()),
            created_at_ms: Some(0),
            size: None,
            region: None,
            cost: Some(CostView {
                burn_usd_per_hour: Some(0.128),
                accrued_usd: Some(1.5),
            }),
            inventory_note: None,
            local_changes: None,
            health,
            ssh: None,
        }
    }

    #[test]
    fn asleep_states_are_never_probed() {
        for s in ["cold", "Stopped", " suspended "] {
            assert!(is_asleep(s), "{s}");
        }
        for s in ["running", "warm", "started", ""] {
            assert!(!is_asleep(s), "{s}");
        }
    }

    #[test]
    fn report_lines_show_cost_state_and_health() {
        let r = report("thegn-health v1\nboot_id b1\nuptime 120\n");
        let lines = report_lines(&r);
        assert_eq!(
            lines[0],
            "sandbox sb1  env vx  provider vercel  state running"
        );
        assert_eq!(lines[1], "cost $0.1280/h  accrued $1.50");
        assert_eq!(lines[2], "health ok  uptime 2m  boot b1");
    }

    #[test]
    fn sprites_usage_prices_a_warm_sprite_from_published_rates() {
        let reading = thegn_svc::sprites::usage::UsageReading {
            usage: thegn_svc::sprites::usage::SpriteUsage {
                cpu_seconds: 3600.0,
                reserved_gb_hours: 2.0,
                partial: false,
            },
            reported: true,
            ..thegn_svc::sprites::usage::UsageReading::default()
        };
        let cost = sprites_usage_cost(&reading, Some(0), 3_600_000).unwrap();
        let expected = fleet_cost::sprites_usd(1.0, 2.0);
        assert!((cost.burn_usd_per_hour.unwrap() - expected).abs() < 1e-9);
        assert!((cost.accrued_usd.unwrap() - expected).abs() < 1e-9);
    }

    #[test]
    fn missing_sprites_usage_keeps_the_listed_cost() {
        let listed = CostView {
            burn_usd_per_hour: None,
            accrued_usd: None,
        };
        assert_eq!(
            sprites_usage_cost_or_listed(None, Some(listed.clone()), Some(0), 3_600_000),
            Some(listed)
        );
    }

    #[test]
    fn report_lines_show_ssh_host_path_and_tool_availability() {
        let mut r = report("");
        r.ssh = Some(crate::ssh_probe::SshStatus {
            host: "test-host".into(),
            reachable: true,
            worktree_path: Some("/srv/worktree".into()),
            dtach: Some(true),
            mosh_server: Some(false),
            probe_result: crate::ssh_probe::SshProbeResult::Reachable,
        });
        let text = report_lines(&r).join("\n");
        assert!(
            text.contains("ssh host test-host  reachable  worktree /srv/worktree"),
            "{text}"
        );
        assert!(text.contains("dtach present  mosh-server absent"), "{text}");
    }

    #[test]
    fn fake_ssh_probe_facts_reach_env_status_report() {
        let ssh = thegn_core::placement::SshPlacement::plain(
            "test-host".into(),
            22,
            false,
            thegn_core::placement::TransportKind::Ssh,
        );
        let status = crate::ssh_probe::probe_with(&ssh, Some("/srv/worktree"), |_, timeout| {
            assert_eq!(timeout, std::time::Duration::from_secs(6));
            Some((
                crate::ssh_probe::SshProbeResult::Reachable,
                "THEGN_SSH_PROBE DTACH=1 MOSH=0".into(),
            ))
        });
        let report = ssh_report("dev".into(), "/host/worktree".into(), status);
        assert_eq!(report.state.as_deref(), Some("reachable"));
        assert_eq!(report.ssh.as_ref().and_then(|s| s.dtach), Some(true));
        let text = report_lines(&report).join("\n");
        assert!(
            text.contains("ssh host test-host  reachable  worktree /srv/worktree"),
            "{text}"
        );
        assert!(text.contains("dtach present  mosh-server absent"), "{text}");
    }

    #[test]
    fn watch_reports_a_restart_once() {
        let mut prev = None;
        let first = report("thegn-health v1\nboot_id b1\nuptime 500\n");
        assert!(watch_events(&mut prev, &first).is_empty());
        assert!(watch_events(&mut prev, &first).is_empty(), "same boot");
        let second = report("thegn-health v1\nboot_id b2\nuptime 5\n");
        let events = watch_events(&mut prev, &second);
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(events[0].contains("restarted"), "{events:?}");
        assert!(watch_events(&mut prev, &second).is_empty(), "reported once");
    }

    #[test]
    fn unprobed_reports_yield_no_watch_events() {
        let mut prev = Some(HealthSample::default());
        let mut r = report("thegn-health v1\n");
        r.health = super::super::fleet_inspect::unprobed_report("asleep".into(), None);
        assert!(watch_events(&mut prev, &r).is_empty());
        assert!(prev.is_some(), "the last real sample is kept");
    }

    #[test]
    fn adopted_sprite_lifetime_counts_from_its_ledger_record() {
        use thegn_svc::sprites::ledger::{LEDGER_PROVIDER, OwnerScope};
        use thegn_svc::vps::registry::{self, VpsRecord};
        let _state = crate::testenv::IsolatedState::new();
        let scope = OwnerScope {
            owner: "ctl-status".into(),
            account: "acct-status".into(),
        };
        let write = |name: &str, owner: &str, created_secs: i64| {
            registry::write(&VpsRecord {
                name: name.into(),
                provider: LEDGER_PROVIDER.into(),
                state: "ready".into(),
                instance_id: String::new(),
                ip: String::new(),
                created_at: created_secs,
                intent_id: None,
                owner: owner.into(),
                account: "acct-status".into(),
                worktree: String::new(),
            })
            .unwrap();
        };
        let api_ms = Some(1_000_000_000_000);
        // Adopted long after creation: lifetime starts at adoption.
        write("sx-adopted", "ctl-status", 1_700_000_000);
        assert_eq!(
            sprite_lifetime_start_ms(&scope, "sx-adopted", api_ms),
            Some(1_700_000_000_000)
        );
        let left = super::super::fleet_inspect::lifetime_left_from_ms(
            sprite_lifetime_start_ms(&scope, "sx-adopted", api_ms),
            3600,
            1_700_000_600_000,
        );
        assert_eq!(left, Some(3000));
        // Another controller's record and no record keep the API time.
        write("sx-foreign", "ctl-other", 1_700_000_000);
        assert_eq!(
            sprite_lifetime_start_ms(&scope, "sx-foreign", api_ms),
            api_ms
        );
        assert_eq!(sprite_lifetime_start_ms(&scope, "sx-none", api_ms), api_ms);
        // An older record never extends past the API time.
        write("sx-old", "ctl-status", 900_000_000);
        assert_eq!(sprite_lifetime_start_ms(&scope, "sx-old", api_ms), api_ms);
        assert_eq!(
            sprite_lifetime_start_ms(&scope, "sx-adopted", None),
            Some(1_700_000_000_000)
        );
    }

    #[test]
    fn status_lifetime_uses_resolved_sprite_name_and_ledger_when_inventory_is_missing() {
        use thegn_svc::sprites::ledger::{LEDGER_PROVIDER, OwnerScope};
        use thegn_svc::vps::registry::{self, VpsRecord};

        let _state = crate::testenv::IsolatedState::new();
        let scope = OwnerScope {
            owner: "ctl-status-report".into(),
            account: "acct-status-report".into(),
        };
        let provider = thegn_svc::provider::Provider::Sprites(
            thegn_svc::provider::SpritesProvider::new("", "", "").with_scope(scope.clone()),
        );
        let write = |name: &str, created_at: i64| {
            registry::write(&VpsRecord {
                name: name.into(),
                provider: LEDGER_PROVIDER.into(),
                state: "ready".into(),
                instance_id: name.into(),
                ip: String::new(),
                created_at,
                intent_id: None,
                owner: scope.owner.clone(),
                account: scope.account.clone(),
                worktree: String::new(),
            })
            .unwrap();
        };

        // Sprites inventory puts the actual sprite name in `id` and a
        // distinct API ID in `name`; status must use the resolved placement ID.
        write("sx-status-name", 1_700_000_000);
        let row = SandboxInfo {
            id: "sx-status-name".into(),
            name: Some("api-id-differs".into()),
            state: Some("warm".into()),
            size: None,
            region: None,
            created_at_ms: Some(1_600_000_000_000),
        };
        let lifetime = status_lifetime_left(
            &provider,
            "sx-status-name",
            Some(&row),
            3600,
            1_700_000_600_000,
        );
        let report = super::super::fleet_inspect::unprobed_report("warm".into(), lifetime);
        assert_eq!(
            serde_json::to_value(report).unwrap()["lifetime_left_secs"],
            3000
        );

        // A complete inventory without this sprite's row still preserves the
        // ledger based lifetime while the inventory note explains its absence.
        write("sx-status-gone", 1_700_000_000);
        let complete_inventory = InventoryReport::Complete(Vec::new());
        let missing_row = match complete_inventory {
            InventoryReport::Complete(rows) => find_row(rows, "sx-status-gone"),
            InventoryReport::Partial { .. } => unreachable!("fixture is complete"),
        };
        let missing_row_lifetime = status_lifetime_left(
            &provider,
            "sx-status-gone",
            missing_row.as_ref(),
            3600,
            1_700_000_600_000,
        );
        let missing_row_report = super::super::fleet_inspect::unprobed_report(
            "missing inventory row".into(),
            missing_row_lifetime,
        );
        assert_eq!(
            serde_json::to_value(missing_row_report).unwrap()["lifetime_left_secs"],
            3000
        );
    }

    /// `env status --watch` rebuilds a report every interval, so resolving
    /// the worktree (one top-level `git rev-parse`) must happen once per
    /// report rather than once for the report and again for the env lookup.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "fixture Git subprocesses run only in this unit test"
    )]
    fn build_report_resolves_the_worktree_once() {
        let _state = crate::testenv::IsolatedState::new();
        let temp = tempfile::tempdir().expect("temporary fixture directory");
        let root = std::fs::canonicalize(temp.path())
            .expect("canonical fixture directory")
            .join("repo");
        std::fs::create_dir_all(&root).expect("create repository directory");
        let status = thegn_core::util::git_cmd(&root)
            .args(["init", "-q"])
            .status()
            .expect("git init");
        assert!(status.success(), "git init failed");
        let root_s = root.to_string_lossy().into_owned();
        let (result, rev_parses) = std::thread::Builder::new()
            .name("envstatusprobe".into())
            .spawn(move || {
                drop(thegn_core::git_spawn_stats::take_window());
                let result = build_report(&Config::default(), Some(root_s));
                let window = thegn_core::git_spawn_stats::take_window();
                let rev_parses: u64 = window
                    .iter()
                    .filter(|(site, thread, sub, _)| {
                        site.starts_with("repo.rs:")
                            && thread == "envstatusprobe"
                            && sub == "rev-parse"
                    })
                    .map(|(_, _, _, count)| *count)
                    .sum();
                (
                    result.map(|_| ()).map_err(|error| format!("{error:#}")),
                    rev_parses,
                )
            })
            .expect("spawn probe thread")
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        let error = result.expect_err("local checkout has no remote sandbox");
        assert!(
            error.contains("has no remote sandbox") && error.contains("placement local"),
            "unexpected error: {error}"
        );
        assert_eq!(
            rev_parses, 1,
            "build_report must resolve the worktree once per report"
        );
    }

    #[test]
    fn sprites_usage_is_looked_up_by_the_sprite_name_not_the_api_id() {
        let row = SandboxInfo {
            id: "sx-status-name".into(),
            name: Some("api-id-differs".into()),
            ..SandboxInfo::default()
        };
        assert_eq!(sprites_usage_name(&row), "sx-status-name");
    }

    #[test]
    fn disowned_sprite_record_is_not_used_for_lifetime() {
        use thegn_svc::sprites::ledger::{LEDGER_PROVIDER, OwnerScope};
        use thegn_svc::vps::registry::{self, VpsRecord};
        let _state = crate::testenv::IsolatedState::new();
        let scope = OwnerScope {
            owner: "ctl-status".into(),
            account: "acct-status".into(),
        };
        registry::write(&VpsRecord {
            name: "sx-status-disowned".into(),
            provider: LEDGER_PROVIDER.into(),
            state: "ready".into(),
            instance_id: "sx-status-disowned".into(),
            ip: String::new(),
            created_at: 1_700_000_000,
            intent_id: None,
            owner: scope.owner.clone(),
            account: scope.account.clone(),
            worktree: String::new(),
        })
        .unwrap();
        thegn_svc::sprites::ledger::disown("sx-status-disowned", &scope.owner).unwrap();
        let provider = thegn_svc::provider::Provider::Sprites(
            thegn_svc::provider::SpritesProvider::new("", "", "").with_scope(scope),
        );
        let row = SandboxInfo {
            id: "sx-status-disowned".into(),
            name: Some("api-id-differs".into()),
            state: Some("warm".into()),
            size: None,
            region: None,
            created_at_ms: Some(1_600_000_000_000),
        };
        let lifetime = status_lifetime_left(
            &provider,
            "sx-status-disowned",
            Some(&row),
            3600,
            1_700_000_600_000,
        );
        // The disowned record's later timestamp must not age this sprite.
        assert!(
            lifetime.is_some_and(|left| left < 0),
            "expected API creation only, got {lifetime:?}"
        );
    }

    #[test]
    fn clap_parses_status_flags() {
        use clap::Parser;
        let parsed = crate::Cli::try_parse_from([
            "thegn",
            "env",
            "status",
            "--watch",
            "--interval",
            "2",
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            parsed.command,
            Some(crate::Command::Env {
                action: crate::cmd::env::Action::Status(StatusArgs {
                    watch: true,
                    interval: 2,
                    json: true,
                    ..
                })
            })
        ));
        assert!(crate::Cli::try_parse_from(["thegn", "env", "status", "--interval", "2"]).is_err());
    }

    #[test]
    fn a_failed_local_copy_is_reported_after_a_restart() {
        // Every call opens the state database anew, as a restarted process does.
        let _state = thegn_core::testenv::IsolatedState::new();
        crate::parity::record_outcome("/w", &Err(anyhow!("boom")));

        let mut r = report("");
        r.local_changes = crate::parity::current_uncopied_message("/w");
        let text = report_lines(&r).join("\n");
        assert!(
            text.contains("! local changes were not copied: parity capture or upload failed"),
            "{text}"
        );
        assert!(
            serde_json::to_value(&r).unwrap()["local_changes"]
                .as_str()
                .unwrap()
                .contains("not copied")
        );

        r.local_changes = crate::parity::current_uncopied_message("/other");
        assert_eq!(r.local_changes, None);
        assert!(!report_lines(&r).join("\n").contains("local changes"));
    }
}
