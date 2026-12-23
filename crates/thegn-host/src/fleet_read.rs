//! The fleet read shared by `thegn fleet list|cost` and the masthead `fleet`
//! widget: every provider sandbox across the configured `[env.<name>]`
//! entries, joined to the worktree that owns it, then priced.
//!
//! Each env with an API provider is inventoried once (20 s budget per env,
//! all envs concurrently, through `crate::agent::block_on_provider`). An env
//! whose provider cannot be built (its token does not resolve) or whose read
//! fails is reported as unavailable, not as an error. Two envs sharing one
//! account may list the same sandbox; it is shown once, under the first env.
//!
//! Blocking: callers on the event loop must run `read` off it (the widget
//! poll rides `tokio::task::spawn_blocking`, see `hydrate_fleet`).
//!
//! `admit_new_sandbox` is the `[placement.fleet_budget] max_hourly` gate
//! provisioning calls (off-loop) before it creates a sandbox. It reads the
//! network only when that env's provider has a cap set, and fails closed:
//! a fleet it cannot read is a new sandbox it refuses.

use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;
use thegn_core::config::Config;
use thegn_core::placement::fleet_cost::{
    self, Completeness, EnvInventory, FleetCost, FleetView, RecordedSandbox, SandboxRow,
};
use thegn_svc::provider::{InventoryReport, Provider, SandboxInfo};

/// Per-env inventory budget.
const INVENTORY_TIMEOUT: Duration = Duration::from_secs(20);

/// One priced fleet read, as the widget and its popup hold it.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct FleetSnapshot {
    /// Epoch ms of the estimate.
    pub(crate) generated_ms: i64,
    pub(crate) view: FleetView,
    pub(crate) cost: FleetCost,
    /// Metered AI spend from the model proxy's audit rows. Default (all zero)
    /// when the proxy has recorded nothing or its database cannot be read.
    pub(crate) ai: thegn_core::proxy::stats::AiSpend,
    /// Cloud-worker spend recorded today from provider cost reports
    /// (THE-2879). Already folded into `cost.today`.
    pub(crate) workers: thegn_core::worker_budget::WorkerSpend,
}

/// Inventory every provider env and price the result at "now".
pub(crate) fn read(cfg: &Config) -> Result<FleetSnapshot> {
    let view = gather(cfg, None)?;
    let generated_ms = thegn_core::util::now_ms();
    let mut cost = priced_with_sprites(cfg, &view, generated_ms);
    let ai = ai_spend_now(generated_ms);
    let workers = worker_spend_now(generated_ms);
    cost.today += workers.today_usd;
    Ok(FleetSnapshot {
        generated_ms,
        view,
        cost,
        ai,
        workers,
    })
}

/// Window for the Sprites burn estimate: usage since the start of the UTC
/// hour containing `now - 2h`. Flooring to the hour makes the window 2 to 3
/// hours long (exactly 2h only on the hour); the burn divides by that real
/// length, not by this constant.
const SPRITES_RECENT_BACK_SECS: i64 = 2 * 3600;

/// Price a view at `now_ms` with each configured Sprites account's usage
/// (today, month to date, and a recent window) folded in, then record the
/// `[placement.fleet_budget]` breaches, so a Sprites budget sees the usage
/// burn. Account-wide, so sprites another host created on the same account
/// are billed here too. An account whose read fails adds nothing (logged at
/// debug) and marks the spend partial. Blocking; off-loop only.
pub(crate) fn priced_with_sprites(cfg: &Config, view: &FleetView, now_ms: i64) -> FleetCost {
    let (usage, _failed) = sprites_account_usage(cfg, now_ms / 1000);
    priced_with_usage(cfg, view, now_ms, &usage)
}

/// Read every configured Sprites account's usage. Returns the readings and
/// how many accounts' recent usage could not be read (each logged at debug).
fn sprites_account_usage(
    cfg: &Config,
    now_secs: i64,
) -> (Vec<fleet_cost::SpritesAccountUsage>, usize) {
    let channel = crate::channel_state::current();
    let rfc = |secs: i64| {
        chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0)
            .unwrap_or_default()
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    };
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let mut failed = 0;
    for (name, envc) in &cfg.env {
        if envc.provider.provider.trim() != "sprites"
            || !fleet_provider_allowed(channel, &envc.provider.provider)
        {
            continue;
        }
        let Ok(Provider::Sprites(provider)) =
            crate::provider_factory::provider_for_inventory(&envc.provider)
        else {
            continue;
        };
        let account = crate::provider_factory::token_ref(&envc.provider)
            .and_then(|reference| {
                crate::secret::resolve_for(&reference, "provider:sprites")
                    .and_then(|token| sprites_usage_account_key(&provider, &reference, &token).ok())
            })
            .unwrap_or_else(|| format!("env:{name}"));
        if !seen.insert(account) {
            continue;
        }
        let (usage, recent_failed) = sprites_account_usage_from_reads(now_secs, name, |since| {
            let start = rfc(since);
            crate::agent::block_on_provider(|| async {
                tokio::time::timeout(INVENTORY_TIMEOUT, provider.account_usage_since(&start))
                    .await
                    .map_err(|_| anyhow::anyhow!("timed out"))?
            })
        });
        if recent_failed {
            failed += 1;
        }
        out.push(usage);
    }
    (out, failed)
}

/// Shape one Sprites account's day, month and recent usage read through
/// `read` (start epoch seconds -> `UsageReading`). A failed day or month read
/// contributes a zero partial reading; a failed recent read does too and is
/// reported as `recent_failed` so capped provisioning refuses it. Returns the
/// shaped usage and whether the recent read failed.
fn sprites_account_usage_from_reads(
    now_secs: i64,
    env_name: &str,
    mut read: impl FnMut(i64) -> Result<thegn_svc::sprites::usage::UsageReading>,
) -> (fleet_cost::SpritesAccountUsage, bool) {
    use thegn_svc::sprites::usage::{month_start_utc, usage_window_start};
    let day_start = now_secs - now_secs.rem_euclid(86_400);
    let recent_start = usage_window_start(now_secs - SPRITES_RECENT_BACK_SECS);
    let window_hours = (now_secs - recent_start) as f64 / 3600.0;
    let day_usage = match read(day_start) {
        Ok(day) => day.usage,
        Err(error) => {
            tracing::debug!(
                target: "thegn::fleet",
                env = %env_name,
                error = %format!("{error:#}"),
                "sprites daily reporting usage read failed"
            );
            unread_usage()
        }
    };
    let month_usage = match read(month_start_utc(now_secs)) {
        Ok(month) => month.usage,
        Err(error) => {
            tracing::debug!(
                target: "thegn::fleet",
                env = %env_name,
                error = %format!("{error:#}"),
                "sprites monthly reporting usage read failed"
            );
            unread_usage()
        }
    };
    let (recent_usage, recent_failed) = match read(recent_start) {
        Ok(recent) => (recent.usage, false),
        Err(error) => {
            tracing::debug!(
                target: "thegn::fleet",
                env = %env_name,
                error = %format!("{error:#}"),
                "sprites recent usage read failed"
            );
            (unread_usage(), true)
        }
    };
    (
        usage_from_readings(&day_usage, &month_usage, &recent_usage, window_hours),
        recent_failed,
    )
}

/// The stand-in for a usage reading that failed: zero, but marked `partial`
/// so the priced spend is shown as a lower bound rather than a complete $0.
fn unread_usage() -> thegn_svc::sprites::usage::SpriteUsage {
    thegn_svc::sprites::usage::SpriteUsage {
        partial: true,
        ..Default::default()
    }
}

/// Identify usage by resolved token and API authority, not its secret-ref
/// label. Two aliases for one credential represent one account usage total.
fn sprites_usage_account_key(
    provider: &thegn_svc::provider::SpritesProvider,
    _credential_ref: &str,
    token: &str,
) -> Result<String> {
    provider.account(token)
}

/// Shape three usage readings (today, month to date, recent window) into the
/// cost input. Any reading marked `partial` (including a failed read folded in
/// as zero) makes the whole input partial (its numbers are a lower bound). Pure.
pub(crate) fn usage_from_readings(
    day: &thegn_svc::sprites::usage::SpriteUsage,
    month: &thegn_svc::sprites::usage::SpriteUsage,
    recent: &thegn_svc::sprites::usage::SpriteUsage,
    window_hours: f64,
) -> fleet_cost::SpritesAccountUsage {
    let hours = |seconds: f64| {
        if seconds.is_finite() && seconds > 0.0 {
            seconds / 3600.0
        } else {
            0.0
        }
    };
    fleet_cost::SpritesAccountUsage {
        today_cpu_hours: hours(day.cpu_seconds),
        today_gb_hours: day.reserved_gb_hours,
        mtd_cpu_hours: hours(month.cpu_seconds),
        mtd_gb_hours: month.reserved_gb_hours,
        recent_cpu_hours: hours(recent.cpu_seconds),
        recent_gb_hours: recent.reserved_gb_hours,
        recent_window_hours: if recent.partial { 0.0 } else { window_hours },
        partial: day.partial || month.partial || recent.partial,
    }
}

/// Metered AI spend (model-proxy audit rows, month to date) at `now_ms`. A
/// database that cannot be read is no spend: the widget then shows VM burn only.
/// Blocking; runs inside the off-loop fleet read.
fn ai_spend_now(now_ms: i64) -> thegn_core::proxy::stats::AiSpend {
    use thegn_core::store::ModelProxyStore;
    let month = fleet_cost::utc_month_start_ms(now_ms);
    let day = fleet_cost::utc_day_start_ms(now_ms);
    let db = match thegn_core::db::Db::open_read_only_current() {
        Ok(Some(db)) => db,
        Ok(None) | Err(_) => return thegn_core::proxy::stats::AiSpend::default(),
    };
    let mut builder = thegn_core::proxy::stats::AiSpendBuilder::new(now_ms, day, month);
    match db.for_each_model_proxy_request_since(month, &mut |r| builder.push(r)) {
        Ok(()) => builder.finish(),
        Err(_) => thegn_core::proxy::stats::AiSpend::default(),
    }
}

/// Today's cloud-worker spend from the worker ledger. Zero when the database
/// is missing or unreadable.
fn worker_spend_now(now_ms: i64) -> thegn_core::worker_budget::WorkerSpend {
    thegn_core::db::Db::open_read_only_current()
        .and_then(|db| match db {
            Some(db) => db.cloud_worker_spend_today(now_ms),
            None => Ok(Default::default()),
        })
        .unwrap_or_default()
}

/// Price a view at `now_ms` (no Sprites usage) and record its
/// `[placement.fleet_budget]` breaches.
pub(crate) fn priced(cfg: &Config, view: &FleetView, now_ms: i64) -> FleetCost {
    priced_with_usage(cfg, view, now_ms, &[])
}

/// Price a view at `now_ms`, fold in Sprites account `usage`, and only then
/// record the `[placement.fleet_budget]` breaches, so the Sprites usage burn
/// counts toward `[placement.fleet_budget.sprites]`. Pure.
fn priced_with_usage(
    cfg: &Config,
    view: &FleetView,
    now_ms: i64,
    usage: &[fleet_cost::SpritesAccountUsage],
) -> FleetCost {
    let mut cost = fleet_cost::fleet_cost(
        view,
        fleet_cost::BUNDLED_PRICES,
        &cfg.placement.price,
        now_ms,
    );
    fleet_cost::apply_sprites_usage(&mut cost, view, usage);
    fleet_cost::apply_budgets(&mut cost, &cfg.placement.fleet_budget);
    cost
}

/// The `max_hourly` gate for a NEW provider sandbox `sandbox_id` in env
/// `env_name`. `Ok` without any network read when the env's provider has no
/// `max_hourly`; `Ok` when the provider already lists `sandbox_id` (resume
/// and reuse are never refused); otherwise the provider's burn across every
/// env using it must be under the cap. An inventory that cannot be read, or
/// is incomplete, refuses ("cannot verify fleet budget"). For `sprites` the
/// burn includes the account usage estimate (Sprites rows carry no bundled
/// rate), and an account whose recent usage cannot be read also refuses. Blocking.
pub(crate) fn admit_new_sandbox(
    cfg: &Config,
    env_name: &str,
    sandbox_id: &str,
) -> std::result::Result<(), String> {
    admit_with(
        cfg,
        env_name,
        sandbox_id,
        |provider| gather_where(cfg, |_, envc| envc.provider.provider == provider),
        || match sprites_account_usage(cfg, thegn_core::util::now_ms() / 1000) {
            (usage, 0) => Ok(usage),
            (_, failed) => Err(anyhow::anyhow!("{failed} sprites account(s) unreadable")),
        },
    )
}

/// `admit_new_sandbox` over an injected inventory read and Sprites usage
/// read (the test seams; `sprites_usage` runs only for the `sprites` provider).
fn admit_with(
    cfg: &Config,
    env_name: &str,
    sandbox_id: &str,
    inventory: impl FnOnce(&str) -> Result<FleetView>,
    sprites_usage: impl FnOnce() -> Result<Vec<fleet_cost::SpritesAccountUsage>>,
) -> std::result::Result<(), String> {
    let Some(envc) = cfg.env.get(env_name) else {
        return Ok(());
    };
    let provider = envc.provider.provider.as_str();
    let budgets = &cfg.placement.fleet_budget;
    let capped = budgets
        .get(provider)
        .is_some_and(|b| b.max_hourly.is_finite() && b.max_hourly > 0.0);
    if !capped {
        return Ok(());
    }
    let refuse = |why: &str| {
        format!(
            "cannot verify fleet budget for {provider}: {why}; a new sandbox is refused while \
             [placement.fleet_budget.{provider}] max_hourly is set"
        )
    };
    let view = match inventory(provider) {
        Ok(view) => view,
        Err(error) => {
            tracing::debug!(target: "thegn::fleet", provider, error = %format!("{error:#}"), "budget inventory read failed");
            return Err(refuse("the fleet inventory read failed"));
        }
    };
    if view.rows.iter().any(|row| {
        row.provider == provider
            && (row.id == sandbox_id || row.name.as_deref() == Some(sandbox_id))
    }) {
        return Ok(());
    }
    if let Some(partial) = view.partial.first() {
        return Err(refuse(&format!(
            "env {} could not be fully listed",
            partial.env
        )));
    }
    let base_cost = fleet_cost::fleet_cost(
        &view,
        fleet_cost::BUNDLED_PRICES,
        &cfg.placement.price,
        thegn_core::util::now_ms(),
    );
    let sprites_rate_configured = base_cost
        .per_row
        .iter()
        .any(|row| row.provider == "sprites" && row.rate.is_some());
    let usage = if provider == "sprites" && !sprites_rate_configured {
        match sprites_usage() {
            Ok(usage) => usage,
            Err(error) => {
                tracing::debug!(target: "thegn::fleet", provider, error = %format!("{error:#}"), "budget sprites usage read failed");
                return Err(refuse("the Sprites account usage read failed"));
            }
        }
    } else {
        Vec::new()
    };
    if provider == "sprites"
        && !sprites_rate_configured
        && (usage.is_empty()
            || usage.iter().any(|reading| {
                !reading.recent_window_hours.is_finite() || reading.recent_window_hours <= 0.0
            }))
    {
        return Err(refuse("the recent Sprites usage window is incomplete"));
    }
    let cost = priced_with_usage(cfg, &view, thegn_core::util::now_ms(), &usage);
    fleet_cost::admit_new(&cost, provider, budgets)
}

/// One env to inventory, in config order.
struct Slot {
    env: String,
    provider_name: String,
    provider: Result<Provider, String>,
}

pub(crate) fn gather(cfg: &Config, only_env: Option<&str>) -> Result<FleetView> {
    gather_where(cfg, |name, _| only_env.is_none_or(|only| only == name))
}

/// Whether `thegn fleet` (and the masthead widget) may read an env whose
/// `provider` is named `provider` in `channel`: every provider on dev, only the
/// stable ones (Sprites and Vercel) on stable. The config clamp already drops
/// the other envs from a stable config; this is the read path's own guard.
pub(crate) fn fleet_provider_allowed(
    channel: thegn_core::channel::Channel,
    provider: &str,
) -> bool {
    channel == thegn_core::channel::Channel::Dev
        || thegn_core::config::EnvProviderKind::of(provider).stable_channel()
}

fn fleet_provider_has_inventory(provider: &str) -> bool {
    !matches!(
        thegn_core::config::EnvProviderKind::of(provider),
        thegn_core::config::EnvProviderKind::Custom
            | thegn_core::config::EnvProviderKind::ClaudeManaged
    )
}

/// `gather` over the API-provider envs `keep` selects.
fn gather_where(
    cfg: &Config,
    keep: impl Fn(&str, &thegn_core::config::EnvConfig) -> bool,
) -> Result<FleetView> {
    let channel = crate::channel_state::current();
    let slots: Vec<Slot> = cfg
        .env
        .iter()
        .filter(|(name, envc)| keep(name.as_str(), envc))
        .filter(|(_, envc)| fleet_provider_allowed(channel, &envc.provider.provider))
        .filter(|(_, envc)| fleet_provider_has_inventory(&envc.provider.provider))
        .map(|(name, envc)| Slot {
            env: name.clone(),
            provider_name: envc.provider.provider.clone(),
            provider: crate::provider_factory::provider_for_inventory(&envc.provider),
        })
        .collect();
    let reads = crate::agent::block_on_provider(|| async {
        let reads = slots.iter().map(|slot| async move {
            match &slot.provider {
                Ok(provider) => tokio::time::timeout(INVENTORY_TIMEOUT, provider.inventory())
                    .await
                    .map_err(|_| format!("timed out after {}s", INVENTORY_TIMEOUT.as_secs()))
                    .and_then(|read| read.map_err(|error| format!("{error:#}"))),
                Err(reason) => Err(reason.clone()),
            }
        });
        Ok(futures::future::join_all(reads).await)
    })?;
    let inventories = slots
        .iter()
        .zip(reads)
        .map(|(slot, read)| env_inventory(&slot.env, &slot.provider_name, read))
        .collect();
    let mut view = fleet_cost::join(inventories, recorded_sandboxes(cfg));
    fleet_cost::split_down(&mut view, |record| {
        crate::provider_workdir::is_provisioned_locally(&record.id)
    });

    let mut sprites_names = BTreeMap::<String, Option<BTreeSet<String>>>::new();
    for slot in &slots {
        let Ok(Provider::Sprites(provider)) = &slot.provider else {
            continue;
        };
        let names = provider.scope().map(|scope| {
            thegn_svc::sprites::ledger::owned(scope)
                .map(|owned| {
                    owned
                        .recorded
                        .into_iter()
                        .map(|record| record.name)
                        .chain(owned.unreadable)
                        .collect()
                })
                .map_err(|error| {
                    tracing::debug!(
                        target: "thegn::fleet",
                        env = %slot.env,
                        error = %format!("{error:#}"),
                        "sprites ownership ledger read failed"
                    );
                })
                .ok()
        });
        sprites_names.insert(slot.env.clone(), names.flatten());
    }
    fleet_cost::mark_unrecorded(&mut view, |row| {
        sprites_ours(
            sprites_names.get(&row.env).and_then(|names| names.as_ref()),
            row,
        )
    });
    Ok(view)
}

fn sprites_ours(names: Option<&BTreeSet<String>>, row: &fleet_cost::FleetRow) -> Option<bool> {
    if row.provider != "sprites" {
        return None;
    }
    names.map(|names| names.contains(&row.id))
}

/// Shape one env's read. `Err` carries the reason (build or read failure).
pub(crate) fn env_inventory(
    env: &str,
    provider: &str,
    read: std::result::Result<InventoryReport, String>,
) -> EnvInventory {
    let to_rows = |rows: Vec<SandboxInfo>| -> Vec<SandboxRow> {
        rows.into_iter()
            .map(|info| SandboxRow {
                provider: provider.to_string(),
                env: env.to_string(),
                id: info.id,
                name: info.name,
                state: info.state,
                size: info.size,
                region: info.region,
                created_ms: info.created_at_ms,
            })
            .collect()
    };
    let (completeness, rows) = match read {
        Err(reason) => (
            Completeness::Unavailable(format!("unavailable: {reason}")),
            Vec::new(),
        ),
        Ok(InventoryReport::Complete(rows)) => (Completeness::Complete, to_rows(rows)),
        Ok(InventoryReport::Partial { rows, reason }) => (
            Completeness::Partial(format!("partial: {reason}")),
            to_rows(rows),
        ),
    };
    EnvInventory {
        env: env.to_string(),
        provider: provider.to_string(),
        completeness,
        rows,
    }
}

/// Every recorded worktree whose resolved env is a provider placement, with
/// its bound sandbox id. Unreadable rows are skipped (logged at debug).
fn recorded_sandboxes(cfg: &Config) -> Vec<RecordedSandbox> {
    use thegn_core::store::WorkspaceStore;
    let db = match thegn_core::db::Db::open_read_only_current() {
        Ok(Some(db)) => db,
        Ok(None) => return Vec::new(),
        Err(error) => {
            tracing::warn!(target: "thegn::fleet", error = %format!("{error:#}"), "worktree rows unreadable; no sandbox is joined");
            return Vec::new();
        }
    };
    let rows = match db.worktrees() {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(target: "thegn::fleet", error = %format!("{error:#}"), "worktree rows unreadable; no sandbox is joined");
            return Vec::new();
        }
    };
    rows.into_iter()
        .filter(|row| Path::new(&row.worktree).is_dir())
        .filter_map(|row| recorded_for(cfg, &row.worktree, &db))
        .collect()
}

fn recorded_for(cfg: &Config, worktree: &str, db: &thegn_core::db::Db) -> Option<RecordedSandbox> {
    let env = match crate::cmd::env::resolve_for_with_db(cfg, worktree, Some(db)) {
        Ok(env) => env,
        Err(error) => {
            tracing::debug!(target: "thegn::fleet", worktree, error = %format!("{error:#}"), "env unresolved");
            return None;
        }
    };
    let thegn_core::placement::Placement::Provider(placement) = &env.placement else {
        return None;
    };
    let id = match crate::provider_factory::provider_sandbox_name_checked(cfg, worktree, &env.name)
    {
        Ok(Some(id)) => id,
        Ok(None) => placement.id.clone(),
        Err(error) => {
            tracing::debug!(target: "thegn::fleet", worktree, error = %format!("{error:#}"), "sandbox binding unreadable");
            return None;
        }
    };
    Some(RecordedSandbox {
        worktree: worktree.to_string(),
        provider: placement.provider.clone(),
        env: env.name.clone(),
        id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn sprites_usage_readings_price_from_fake_responses() {
        use thegn_svc::sprites::usage::parse_usage;
        let body = |cpu: f64, mem: f64| serde_json::json!({"usage": [{"cpu_time_sec": cpu, "reserved_memory_byte_sec": mem}]});
        let gib_hour = (1u64 << 30) as f64 * 3600.0;
        let day = parse_usage(&body(7200.0, 4.0 * gib_hour)).unwrap();
        let month = parse_usage(&body(36_000.0, 20.0 * gib_hour)).unwrap();
        let recent = parse_usage(&body(3600.0, 2.0 * gib_hour)).unwrap();
        let usage = usage_from_readings(&day, &month, &recent, 2.0);
        assert!((usage.today_cpu_hours - 2.0).abs() < 1e-9);
        assert!((usage.mtd_gb_hours - 20.0).abs() < 1e-6);
        let view = FleetView::default();
        let mut cost =
            fleet_cost::fleet_cost(&view, fleet_cost::BUNDLED_PRICES, &BTreeMap::new(), 0);
        fleet_cost::apply_sprites_usage(&mut cost, &view, &[usage]);
        let burn = (fleet_cost::SPRITES_CPU_USD_PER_HOUR
            + 2.0 * fleet_cost::SPRITES_GB_USD_PER_HOUR)
            / 2.0;
        assert!((cost.total_hourly - burn).abs() < 1e-6);
        assert!(cost.today > 0.0 && cost.mtd > cost.today);
        assert!(!usage.partial);
    }

    /// THE-3460: a `partial` usage window from the Sprites API must reach the
    /// priced spend, so the estimate can be shown as a lower bound.
    #[test]
    fn sprites_partial_usage_window_carries_into_the_spend() {
        use thegn_svc::sprites::usage::parse_usage;
        let body = |partial: bool| {
            serde_json::json!({
                "usage": [{"cpu_time_sec": 3600.0, "reserved_memory_byte_sec": 0.0}],
                "partial": partial,
            })
        };
        let complete = parse_usage(&body(false)).unwrap();
        let partial = parse_usage(&body(true)).unwrap();
        for (day, month, recent) in [
            (&partial, &complete, &complete),
            (&complete, &partial, &complete),
            (&complete, &complete, &partial),
        ] {
            let usage = usage_from_readings(day, month, recent, 2.0);
            assert!(usage.partial);
            let view = FleetView::default();
            let mut cost =
                fleet_cost::fleet_cost(&view, fleet_cost::BUNDLED_PRICES, &BTreeMap::new(), 0);
            fleet_cost::apply_sprites_usage(&mut cost, &view, &[usage]);
            assert!(cost.sprites.is_some_and(|spend| spend.partial));
        }
    }

    fn sprites_usage_reading(
        cpu_seconds: f64,
        reserved_gb_hours: f64,
    ) -> thegn_svc::sprites::usage::UsageReading {
        thegn_svc::sprites::usage::UsageReading {
            usage: thegn_svc::sprites::usage::SpriteUsage {
                cpu_seconds,
                reserved_gb_hours,
                partial: false,
            },
            reported: true,
            ..thegn_svc::sprites::usage::UsageReading::default()
        }
    }

    /// Run the three-window read with `fail` (0 day, 1 month, 2 recent)
    /// returning an error.
    fn sprites_usage_with_failed_read(
        fail: Option<usize>,
        day: &thegn_svc::sprites::usage::UsageReading,
        month: &thegn_svc::sprites::usage::UsageReading,
        recent: &thegn_svc::sprites::usage::UsageReading,
    ) -> (fleet_cost::SpritesAccountUsage, bool) {
        let mut call = 0usize;
        sprites_account_usage_from_reads(1_700_000_000, "s", |_| {
            let index = call;
            call += 1;
            if fail == Some(index) {
                return Err(anyhow::anyhow!("simulated usage read failure"));
            }
            Ok(match index {
                0 => (*day).clone(),
                1 => (*month).clone(),
                2 => (*recent).clone(),
                _ => panic!("unexpected usage window {index}"),
            })
        })
    }

    fn sprites_cost_for(usage: &fleet_cost::SpritesAccountUsage) -> FleetCost {
        let view = FleetView::default();
        let mut cost =
            fleet_cost::fleet_cost(&view, fleet_cost::BUNDLED_PRICES, &BTreeMap::new(), 0);
        fleet_cost::apply_sprites_usage(&mut cost, &view, &[*usage]);
        cost
    }

    /// Regression: a failed day, month or recent Sprites read was folded in
    /// as a complete zero reading, so the widget showed $0 with no lower-bound
    /// mark. Failed reads now contribute zero but mark the spend partial;
    /// day/month failures keep the complete recent burn for admission, while a
    /// recent failure still makes capped provisioning refuse.
    #[test]
    fn failed_sprites_usage_read_marks_the_spend_partial() {
        let day = sprites_usage_reading(3_600.0, 2.0);
        let month = sprites_usage_reading(7_200.0, 5.0);
        let recent = sprites_usage_reading(1_000_000.0, 1.0);
        let recent_cpu_hours = 1_000_000.0 / 3600.0;

        let (complete, recent_failed) =
            sprites_usage_with_failed_read(None, &day, &month, &recent);
        assert!(!recent_failed);
        assert!(!complete.partial);
        assert!((complete.today_cpu_hours - 1.0).abs() < 1e-9);
        assert!((complete.today_gb_hours - 2.0).abs() < 1e-9);
        assert!((complete.mtd_cpu_hours - 2.0).abs() < 1e-9);
        assert!((complete.mtd_gb_hours - 5.0).abs() < 1e-9);
        assert!((complete.recent_cpu_hours - recent_cpu_hours).abs() < 1e-9);
        assert!((complete.recent_gb_hours - 1.0).abs() < 1e-9);
        assert!(complete.recent_window_hours > 0.0);

        let cases = [
            // fail window, today cpu, today gb, mtd cpu, mtd gb, recent kept
            (0usize, 0.0, 0.0, 2.0, 5.0, true),
            (1, 1.0, 2.0, 0.0, 0.0, true),
            (2, 1.0, 2.0, 2.0, 5.0, false),
        ];
        for (fail, today_cpu, today_gb, mtd_cpu, mtd_gb, recent_kept) in cases {
            let (usage, recent_failed) =
                sprites_usage_with_failed_read(Some(fail), &day, &month, &recent);
            assert!(usage.partial, "window {fail} failure is a lower bound");
            assert!((usage.today_cpu_hours - today_cpu).abs() < 1e-9, "{fail}");
            assert!((usage.today_gb_hours - today_gb).abs() < 1e-9, "{fail}");
            assert!((usage.mtd_cpu_hours - mtd_cpu).abs() < 1e-9, "{fail}");
            assert!((usage.mtd_gb_hours - mtd_gb).abs() < 1e-9, "{fail}");
            if recent_kept {
                assert!((usage.recent_cpu_hours - recent_cpu_hours).abs() < 1e-9);
                assert!((usage.recent_gb_hours - 1.0).abs() < 1e-9);
                assert!(usage.recent_window_hours > 0.0);
            } else {
                assert_eq!(usage.recent_window_hours, 0.0);
                assert_eq!(usage.recent_cpu_hours, 0.0);
                assert_eq!(usage.recent_gb_hours, 0.0);
            }
            assert_eq!(recent_failed, !recent_kept);
            let cost = sprites_cost_for(&usage);
            let spend = cost.sprites.expect("sprites spend is priced");
            assert!(spend.partial);
            if recent_kept {
                assert!(spend.burn_usd_per_hour > 0.0);
            } else {
                assert_eq!(spend.burn_usd_per_hour, 0.0);
            }
        }

        // Day/month failures keep the complete recent burn, so capped
        // provisioning still evaluates (and here refuses at) max_hourly.
        let cfg = sprites_budget_cfg();
        for fail in [0usize, 1] {
            let (usage, recent_failed) =
                sprites_usage_with_failed_read(Some(fail), &day, &month, &recent);
            assert!(!recent_failed);
            let err = admit_with(
                &cfg,
                "s",
                "new",
                |_| Ok(running_sprites(&["a"])),
                || Ok(vec![usage]),
            )
            .unwrap_err();
            assert!(err.contains("max_hourly $1.00/h"), "window {fail}: {err}");
        }
        // A failed recent read is incomplete for capped provisioning.
        let (usage, recent_failed) =
            sprites_usage_with_failed_read(Some(2), &day, &month, &recent);
        assert!(recent_failed);
        let err = admit_with(
            &cfg,
            "s",
            "new",
            |_| Ok(running_sprites(&["a"])),
            || Ok(vec![usage]),
        )
        .unwrap_err();
        assert!(
            err.contains("recent Sprites usage window is incomplete"),
            "{err}"
        );
    }

    #[test]
    fn stable_fleet_reads_only_sprites_and_vercel() {
        use thegn_core::channel::Channel;
        for stable in ["sprites", "vercel"] {
            assert!(fleet_provider_allowed(Channel::Stable, stable), "{stable}");
        }
        for dev_only in [
            "fly",
            "digitalocean",
            "hetzner",
            "daytona",
            "machine0",
            "custom",
        ] {
            assert!(
                !fleet_provider_allowed(Channel::Stable, dev_only),
                "{dev_only}"
            );
            assert!(fleet_provider_allowed(Channel::Dev, dev_only), "{dev_only}");
        }
    }

    #[test]
    fn claude_managed_dev_env_is_not_sandbox_fleet_eligible() {
        use thegn_core::channel::Channel;
        let cfg = thegn_core::config::Config {
            env: [(
                "cloud-dev".to_string(),
                thegn_core::config::EnvConfig {
                    placement: thegn_core::config::PlacementMode::AgentOnly,
                    provider: thegn_core::config::EnvProviderConfig {
                        api_version: None,
                        provider: "claude-managed".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        assert!(fleet_provider_allowed(Channel::Dev, "claude-managed"));
        assert!(!fleet_provider_has_inventory(
            &cfg.env["cloud-dev"].provider.provider
        ));
    }

    #[test]
    fn env_inventory_shapes_each_read() {
        let info = SandboxInfo {
            id: "a".into(),
            size: Some("s".into()),
            ..SandboxInfo::default()
        };
        let complete = env_inventory(
            "e",
            "fly",
            Ok(InventoryReport::Complete(vec![info.clone()])),
        );
        assert_eq!(complete.completeness, Completeness::Complete);
        assert_eq!(complete.rows[0].provider, "fly");
        assert_eq!(complete.rows[0].env, "e");
        assert_eq!(complete.rows[0].size.as_deref(), Some("s"));
        let partial = env_inventory(
            "e",
            "fly",
            Ok(InventoryReport::Partial {
                rows: vec![info],
                reason: "x".into(),
            }),
        );
        assert_eq!(
            partial.completeness,
            Completeness::Partial("partial: x".into())
        );
        assert_eq!(partial.rows.len(), 1);
        let failed = env_inventory("e", "fly", Err("boom".into()));
        assert_eq!(
            failed.completeness,
            Completeness::Unavailable("unavailable: boom".into())
        );
        let unbuilt = env_inventory(
            "e",
            "fly",
            Err("API token FLY_X could not be resolved".into()),
        );
        assert_eq!(
            unbuilt.completeness,
            Completeness::Unavailable("unavailable: API token FLY_X could not be resolved".into())
        );
    }

    #[test]
    fn sprites_ours_table() {
        let names = BTreeSet::from(["owned".to_string()]);
        let sprite = |id: &str| fleet_cost::FleetRow {
            provider: "sprites".into(),
            id: id.into(),
            ..fleet_cost::FleetRow::default()
        };
        assert_eq!(sprites_ours(None, &sprite("owned")), None);
        assert_eq!(sprites_ours(Some(&names), &sprite("owned")), Some(true));
        assert_eq!(sprites_ours(Some(&names), &sprite("foreign")), Some(false));
        assert_eq!(
            sprites_ours(
                Some(&names),
                &fleet_cost::FleetRow {
                    provider: "vercel".into(),
                    id: "owned".into(),
                    ..fleet_cost::FleetRow::default()
                }
            ),
            None
        );
    }

    fn budget_cfg(max_hourly: f64) -> Config {
        toml::from_str(&format!(
            r#"
            [env.e]
            placement = "provider"
            [env.e.provider]
            provider = "fly"
            [env.other]
            placement = "provider"
            [env.other.provider]
            provider = "digitalocean"
            [placement.price]
            fly = 1.0
            [placement.fleet_budget.fly]
            warn_hourly = 1.0
            max_hourly = {max_hourly:.1}
            "#
        ))
        .expect("budget config parses")
    }

    fn running(ids: &[&str]) -> FleetView {
        FleetView {
            rows: ids
                .iter()
                .map(|id| fleet_cost::FleetRow {
                    provider: "fly".into(),
                    env: "e".into(),
                    id: (*id).to_string(),
                    state: Some("started".into()),
                    ..fleet_cost::FleetRow::default()
                })
                .collect(),
            ..FleetView::default()
        }
    }

    /// `admit_with` for a non-Sprites provider: the usage seam must not run.
    fn admit(
        cfg: &Config,
        env_name: &str,
        sandbox_id: &str,
        inventory: impl FnOnce(&str) -> Result<FleetView>,
    ) -> std::result::Result<(), String> {
        admit_with(cfg, env_name, sandbox_id, inventory, || {
            panic!("sprites usage is read only for the sprites provider")
        })
    }

    #[test]
    fn admit_skips_the_read_without_a_cap() {
        let no_read = |_: &str| -> Result<FleetView> { panic!("no network without a cap") };
        assert_eq!(admit(&budget_cfg(0.0), "e", "new", no_read), Ok(()));
        assert_eq!(
            admit(&budget_cfg(2.0), "other", "new", no_read),
            Ok(()),
            "a provider without a budget is never read"
        );
        assert_eq!(admit(&budget_cfg(2.0), "nope", "new", no_read), Ok(()));
    }

    #[test]
    fn admit_reads_only_the_capped_provider() {
        let mut asked = None;
        let got = admit(&budget_cfg(2.0), "e", "new", |provider| {
            asked = Some(provider.to_string());
            Ok(running(&["a"]))
        });
        assert_eq!(got, Ok(()), "1.0/h is under a 2.0/h cap");
        assert_eq!(asked.as_deref(), Some("fly"));
    }

    #[test]
    fn admit_refuses_a_new_id_at_max_but_admits_an_existing_one() {
        let cfg = budget_cfg(2.0);
        let err = admit(&cfg, "e", "new", |_| Ok(running(&["a", "b"]))).unwrap_err();
        assert!(err.contains("max_hourly $2.00/h"), "{err}");
        assert_eq!(
            admit(&cfg, "e", "b", |_| Ok(running(&["a", "b"]))),
            Ok(()),
            "resume of a listed sandbox is never refused"
        );
        let mut by_name = running(&["a", "machine-id"]);
        by_name.rows[1].name = Some("named".into());
        assert_eq!(admit(&cfg, "e", "named", |_| Ok(by_name)), Ok(()));
        let mut stopped = running(&["a", "b"]);
        stopped.rows[1].state = Some("stopped".into());
        assert_eq!(
            admit(&cfg, "e", "new", |_| Ok(stopped)),
            Ok(()),
            "a stopped sandbox does not burn"
        );
    }

    #[test]
    fn admit_counts_unrecorded_rows_toward_the_budget() {
        let cfg = budget_cfg(2.0);
        let mut view = running(&["a", "unrecorded"]);
        view.rows[1].unrecorded = true;
        view.unrecorded = 1;
        let error = admit(&cfg, "e", "new", |_| Ok(view)).unwrap_err();
        assert!(error.contains("max_hourly $2.00/h"), "{error}");
    }

    #[test]
    fn admit_fails_closed_on_an_unreadable_fleet() {
        let cfg = budget_cfg(2.0);
        let err = admit(&cfg, "e", "new", |_| {
            Err(anyhow::anyhow!("401 body: token=hunter2"))
        })
        .unwrap_err();
        assert!(err.contains("cannot verify fleet budget"), "{err}");
        assert!(
            !err.contains("hunter2"),
            "no response body in the error: {err}"
        );
        let mut partial = running(&[]);
        partial.partial.push(fleet_cost::PartialEnv {
            env: "e".into(),
            reason: "unavailable: secret body".into(),
        });
        let err = admit(&cfg, "e", "new", |_| Ok(partial)).unwrap_err();
        assert!(err.contains("cannot verify fleet budget"), "{err}");
        assert!(!err.contains("secret body"), "{err}");
    }

    #[test]
    fn priced_applies_budgets() {
        let cost = priced(&budget_cfg(5.0), &running(&["a", "b"]), 0);
        assert_eq!(cost.budget.len(), 1);
        assert_eq!(cost.budget[0].level, fleet_cost::BudgetLevel::Warn);
        assert!((cost.budget[0].hourly - 2.0).abs() < 1e-9);
    }

    fn sprites_budget_cfg() -> Config {
        toml::from_str(
            r#"
            [env.s]
            placement = "provider"
            [env.s.provider]
            provider = "sprites"
            [placement.fleet_budget.sprites]
            warn_hourly = 0.5
            max_hourly = 1.0
            "#,
        )
        .expect("sprites budget config parses")
    }

    fn running_sprites(ids: &[&str]) -> FleetView {
        let mut view = running(ids);
        for row in &mut view.rows {
            row.provider = "sprites".into();
            row.env = "s".into();
        }
        view
    }

    /// Recent usage burning `cpu_per_hour` CPU-hours an hour (2 h window).
    fn sprites_usage_burning(cpu_per_hour: f64) -> fleet_cost::SpritesAccountUsage {
        fleet_cost::SpritesAccountUsage {
            recent_cpu_hours: cpu_per_hour * 2.0,
            recent_window_hours: 2.0,
            ..fleet_cost::SpritesAccountUsage::default()
        }
    }

    #[test]
    fn sprites_usage_burn_counts_toward_the_sprites_budget() {
        // 40 CPU-h/h at $0.0385 = $1.54/h, over the $1.00/h max.
        let usage = [sprites_usage_burning(40.0)];
        let cost = priced_with_usage(&sprites_budget_cfg(), &running_sprites(&["a"]), 0, &usage);
        assert_eq!(cost.budget.len(), 1, "{:?}", cost.budget);
        assert_eq!(cost.budget[0].level, fleet_cost::BudgetLevel::Max);
        assert!((cost.budget[0].hourly - 40.0 * fleet_cost::SPRITES_CPU_USD_PER_HOUR).abs() < 1e-9);
    }

    #[test]
    fn admit_refuses_a_new_sprite_when_usage_burn_is_at_max() {
        let cfg = sprites_budget_cfg();
        let err = admit_with(
            &cfg,
            "s",
            "new",
            |_| Ok(running_sprites(&["a"])),
            || Ok(vec![sprites_usage_burning(40.0)]),
        )
        .unwrap_err();
        assert!(err.contains("max_hourly $1.00/h"), "{err}");
        assert_eq!(
            admit_with(
                &cfg,
                "s",
                "new",
                |_| Ok(running_sprites(&["a"])),
                || Ok(vec![sprites_usage_burning(1.0)]),
            ),
            Ok(()),
            "$0.04/h is under the cap"
        );
        assert_eq!(
            admit_with(
                &cfg,
                "s",
                "a",
                |_| Ok(running_sprites(&["a"])),
                || panic!("a listed sprite is admitted without a usage read"),
            ),
            Ok(())
        );
    }

    #[test]
    fn admit_fails_closed_on_unreadable_sprites_usage() {
        let err = admit_with(
            &sprites_budget_cfg(),
            "s",
            "new",
            |_| Ok(running_sprites(&["a"])),
            || Err(anyhow::anyhow!("401 body: token=hunter2")),
        )
        .unwrap_err();
        assert!(err.contains("cannot verify fleet budget"), "{err}");
        assert!(!err.contains("hunter2"), "{err}");
    }

    #[test]
    fn admit_uses_configured_sprites_rate_without_reading_usage() {
        let mut cfg = sprites_budget_cfg();
        cfg.placement.price.insert("sprites".into(), 0.25);
        let got = admit_with(
            &cfg,
            "s",
            "new",
            |_| Ok(running_sprites(&["a"])),
            || panic!("configured Sprites price takes precedence over usage"),
        );
        assert_eq!(got, Ok(()));
    }

    #[test]
    fn admit_requires_a_complete_recent_sprites_window() {
        let err = admit_with(
            &sprites_budget_cfg(),
            "s",
            "new",
            |_| Ok(running_sprites(&["a"])),
            || {
                let partial = usage_from_readings(
                    &Default::default(),
                    &Default::default(),
                    &thegn_svc::sprites::usage::SpriteUsage {
                        cpu_seconds: 7_200.0,
                        partial: true,
                        ..Default::default()
                    },
                    2.0,
                );
                Ok(vec![partial])
            },
        )
        .unwrap_err();
        assert!(
            err.contains("recent Sprites usage window is incomplete"),
            "{err}"
        );
    }

    #[test]
    fn sprites_usage_aliases_with_the_same_token_and_authority_share_an_account_key() {
        let left = thegn_svc::provider::SpritesProvider::new(
            "https://api.sprites.dev/v1",
            "same-token",
            "",
        );
        let right = thegn_svc::provider::SpritesProvider::new(
            "https://api.sprites.dev/v1",
            "same-token",
            "",
        );
        let left_key = sprites_usage_account_key(&left, "SPRITES_REF_A", "same-token")
            .expect("valid Sprites authority");
        let right_key = sprites_usage_account_key(&right, "SPRITES_REF_B", "same-token")
            .expect("valid Sprites authority");
        let mut seen = BTreeSet::new();
        assert!(seen.insert(left_key));
        assert!(
            !seen.insert(right_key),
            "aliases to one token are one account"
        );
    }

    #[test]
    fn fleet_ai_spend_reads_beyond_two_hundred_thousand_rows() {
        let _state = crate::testenv::IsolatedState::new();
        let now_ms = fleet_cost::utc_month_start_ms(thegn_core::util::now_ms())
            + 15 * 86_400_000
            + 12 * 3_600_000;
        let path = thegn_core::db::state_db_path();
        let db = thegn_core::db::Db::open_at(&path).unwrap();
        db.conn_for_test()
            .execute(
                "WITH RECURSIVE seq(i) AS (
                     SELECT 0
                     UNION ALL
                     SELECT i + 1 FROM seq WHERE i < 200000
                 )
                 INSERT INTO model_proxy_requests
                   (ts_ms, route, backend, backend_model, outcome, output_tokens,
                    cost_usd, cost_source, duration_ms)
                 SELECT ?1 - 1000 - i, 'standard', 'openrouter', 'model', 'ok', 2,
                        0.5, 'header', 10
                 FROM seq",
                rusqlite::params![now_ms],
            )
            .unwrap();
        db.conn_for_test()
            .execute(
                "INSERT INTO model_proxy_requests
                   (ts_ms, route, backend, backend_model, outcome, cost_usd, cost_source)
                 VALUES (?1, 'standard', 'openrouter', 'model', 'ok', 999.0, 'subscription')",
                rusqlite::params![now_ms - 1],
            )
            .unwrap();
        drop(db);

        let spend = ai_spend_now(now_ms);

        assert_eq!(spend.by_model.len(), 1);
        assert_eq!(spend.by_model[0].name, "openrouter/model");
        assert!((spend.mtd - 100_000.5).abs() < 1e-6, "{}", spend.mtd);
        assert!((spend.today - 100_000.5).abs() < 1e-6, "{}", spend.today);
        assert!(
            (spend.burn_hourly - 100_000.5).abs() < 1e-6,
            "{}",
            spend.burn_hourly
        );
        assert!((spend.by_model[0].mtd - 100_000.5).abs() < 1e-6);
    }
}
