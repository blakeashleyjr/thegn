//! Autoscale execution: create an engine-managed VPS host from an ordered
//! `[[placement.autoscale.managed]]` template lane, register it (host def +
//! authoritative capacity spec), and scale drained hosts back down. The
//! *decision* to provision/destroy is the pure broker's
//! ([`thegn_core::scheduler`]); this module only executes it. Blocking —
//! spawn_blocking / maintainer-tick threads only.
//!
//! Consent: `autoscale.enabled` IS the create-and-install consent for these
//! hosts — thegn created the box, so `install_runtime = "auto"` is
//! legitimate (the per-host consent ladder still governs every user-owned
//! machine). Engine hosts are named `tg-auto-<size>-<random>` and labelled
//! `tg-placement=managed` at the vendor, so the reaper can tell them from
//! user instances.

use anyhow::{Context, Result, anyhow};

use thegn_core::capacity::HostOwnership;
use thegn_core::config::{Config, EnvProviderConfig, EnvSshConfig};
use thegn_core::config_placement::ManagedTemplate;
use thegn_core::db::Db;
use thegn_core::host::HostId;
use thegn_core::host_config::{HostBinding, HostConfig, HostReach, InstallConsent};
use thegn_core::store::{
    ComputeLedgerStore, ComputeMeterRow, HealthMarker, HostCapacityRow, HostStore, PlacementStore,
    TenancyRow,
};

/// Engine-host name prefix (also the orphan-reap discriminator).
const AUTO_PREFIX: &str = "tg-auto-";
/// An engine-created instance with no capacity row older than this is a
/// crash orphan (create landed, registration didn't) — destroy it.
const ORPHAN_AGE_SECS: i64 = 20 * 60;
/// Cooldown escalation cap (base × 2^consecutive, at most base × this).
const COOLDOWN_CAP_MULT: u64 = 8;

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| thegn_core::time_policy::saturating_i64(u128::from(d.as_secs())))
        .unwrap_or(0)
}

/// Persist an engine host's registration: its host def, then its
/// authoritative capacity row. If the capacity write fails the host def is
/// removed again (best-effort): the VM has no capacity row, so the orphan
/// reaper will destroy it, and a def left behind would keep a `tg-auto-*`
/// host pointing at a dead address in the merged host catalog.
fn persist_engine_registration(
    db: &Db,
    name: &str,
    hc: &HostConfig,
    row: &HostCapacityRow,
    put_capacity: impl FnOnce(&Db, &HostCapacityRow) -> Result<()>,
) -> Result<()> {
    db.put_host_def(name, hc, unix_now())
        .context("persist engine host def")?;
    if let Err(error) = put_capacity(db, row) {
        forget_engine_host_def(db, name);
        return Err(error).context("persist engine host capacity");
    }
    Ok(())
}

/// Drop the persisted host row of an engine host that no longer exists (or
/// never finished registering). Best-effort: a leftover row only shows a dead
/// host in the catalog, so a failure is logged, not propagated.
fn forget_engine_host_def(db: &Db, name: &str) {
    if let Err(error) = db.host_delete(&HostId::named(name)) {
        tracing::warn!(
            target: "thegn::placement",
            host = name,
            %error,
            "could not remove the host definition of an unregistered engine host"
        );
    }
}

#[cfg(test)]
fn forget_engine_host_def_if_matches(db: &Db, name: &str, expected: &HostConfig) -> Result<bool> {
    use thegn_core::host_config::same_host_authority;
    let Some((_, actual)) = db
        .host_defs()?
        .into_iter()
        .find(|(stored, _)| stored == name)
    else {
        return Ok(false);
    };
    if !same_host_authority(&actual, expected) {
        tracing::warn!(
            target: "thegn::placement",
            host = name,
            "not removing persisted host definition because its authority changed"
        );
        return Ok(false);
    }
    db.host_delete(&HostId::named(name))?;
    Ok(true)
}

#[cfg(test)]
fn destroy_orphan_and_cleanup(
    name: &str,
    cleanup: impl FnOnce() -> Result<()>,
    destroy: impl FnOnce() -> Result<()>,
) -> Result<()> {
    cleanup().with_context(|| format!("clean up reaped engine host definition {name}"))?;
    destroy()?;
    Ok(())
}

fn clear_lane_marker(db: &Db, key: &str) -> Result<bool> {
    let cleared = db.health_clear(key)?;
    if cleared {
        note_capacity_freed();
    }
    Ok(cleared)
}

/// Recognize the provider registry's explicit pre-POST cap refusal. Other
/// create errors remain ambiguous because the vendor may have allocated a
/// resource before the response was lost.
fn is_definitive_provider_cap_refusal(error: &anyhow::Error) -> bool {
    format!("{error:#}").contains("managed instances already exist (max_instances =")
}

/// Synthetic provider config for a template lane (the engine has no env; the
/// lane carries everything the VPS driver needs).
fn lane_provider_config(t: &ManagedTemplate) -> EnvProviderConfig {
    EnvProviderConfig {
        api_version: None,
        provider: t.provider.clone(),
        region: t.region.clone(),
        size: t.size.clone(),
        // Keep the provider's independent per-account guard in force. The
        // controller-wide max_hosts admission is enforced in the compute
        // ledger below; passing it here would replace one ceiling with the
        // other instead of composing them.
        max_instances: 0,
        ..Default::default()
    }
}

/// Create + register one engine host from `template`. Returns the host NAME
/// (a `[host.<name>]`-shaped def persisted to the DB). On create or
/// post-create registration failure the lane is cooled down (escalating,
/// capped) and the error propagates.
pub(crate) fn provision_managed(
    cfg: &Config,
    db: &Db,
    template: &ManagedTemplate,
) -> Result<String> {
    if !thegn_core::config::vps_provider_kind(&template.provider) {
        return Err(anyhow!(
            "autoscale lane {}: provider is not a sizable VPS kind",
            template.lane_key()
        ));
    }
    let mut nonce = [0_u8; 8];
    getrandom::fill(&mut nonce).map_err(|error| {
        anyhow!(
            "autoscale lane {}: generate engine host name: {error}",
            template.lane_key()
        )
    })?;
    let name = auto_host_name(&template.size, nonce);
    // A long `size` makes the generated name an invalid provider name. Say so
    // here: later steps would misreport it as a missing token or managed key.
    thegn_svc::vps::registry::checked_name(&name).map_err(|error| {
        anyhow!(
            "autoscale lane {}: engine host name {name} is not a valid provider name ({error}); use a shorter size",
            template.lane_key()
        )
    })?;
    let pc = lane_provider_config(template);
    let provider = crate::provider_factory::vps_provider_for(&pc, &name)
        .ok_or_else(|| anyhow!("no API token / managed key for {}", template.provider))?;

    // Fixed-cost accounting is the durable controller-wide admission record.
    // It is written before the provider request so concurrent creates and
    // restarts continue to count an outcome that has not been reconciled.
    let rate = cfg
        .placement
        .price
        .get(&format!(
            "{}:{}",
            template.provider.trim(),
            template.size.trim()
        ))
        .or_else(|| cfg.placement.price.get(template.provider.trim()))
        .copied()
        .unwrap_or_else(|| {
            thegn_core::msg::warn(&format!(
                "placement: no [placement.price] for {} — metering at $0",
                template.lane_key()
            ));
            0.0
        });
    let admitted_at_ms = thegn_core::util::now_ms();
    let meter = ComputeMeterRow {
        resource: name.clone(),
        provider: template.provider.trim().to_string(),
        category: "fixed".into(),
        rate_hourly: rate,
        scope: format!("provider:{}", template.provider.trim()),
        zone: String::new(),
        started_at_ms: admitted_at_ms,
        last_accrued_ms: admitted_at_ms,
        stopped_at_ms: None,
    };
    if !db.admit_managed_host_meter(&meter, cfg.placement.autoscale.effective_max_hosts())? {
        return Err(anyhow!(
            "placement: managed host ceiling reached (max_hosts = {}); refusing autoscale create",
            cfg.placement.autoscale.effective_max_hosts()
        ));
    }

    let created = crate::agent::block_on_provider(|| async {
        use thegn_svc::provider::RemoteProvider;
        provider.create().await
    });
    if let Err(e) = created {
        // VpsProvider returns this cap refusal before issuing the server POST.
        // It is a definitive non-create, unlike transport/vendor failures
        // whose outcome can be ambiguous and must retain their meter.
        if is_definitive_provider_cap_refusal(&e)
            && let Err(stop_error) = db.stop_compute_meter(&name, thegn_core::util::now_ms())
        {
            thegn_core::msg::warn(&format!(
                "placement: could not retire refused admission for {name}: {stop_error:#}; it remains counted"
            ));
        }
        // A provider error can mean the response was lost after allocation.
        // Keep the durable admission unless the provider definitively refused
        // the request before submission.
        cool_lane(db, template, &format!("create failed: {e}"), cfg);
        return Err(e).context(format!("autoscale create ({})", template.lane_key()));
    }
    let registration = (|| -> Result<String> {
        let ip = crate::agent::block_on_provider(|| async { provider.resolve_ip(&name).await })
            .context("resolve fresh host ip")?;

        // Register the host def (merged into the config catalog on next load)
        // and the authoritative capacity spec from the template.
        let hc = engine_host_config(&name, &ip)?;
        let row = HostCapacityRow {
            host: HostId::named(&name),
            ownership: HostOwnership::Managed,
            spec: template.spec(),
            overcommit_cpu_pct: 0, // 0 ⇒ resolved config overcommit applies
            overcommit_mem_pct: 0,
            provider: template.provider.trim().to_string(),
            template: template.size.trim().to_string(),
            created_at: Some(unix_now()),
            measured: None,
            updated_at: unix_now(),
        };
        persist_engine_registration(db, &name, &hc, &row, |db, row| db.capacity_put(row))?;
        Ok(ip)
    })();
    let ip = match registration {
        Ok(ip) => ip,
        Err(error) => {
            cool_lane(
                db,
                template,
                &format!("post-create failure: {error:#}"),
                cfg,
            );
            return Err(error);
        }
    };
    // A successful create clears the lane's marker (explicit fail-back).
    if let Err(error) = clear_lane_marker(db, &template.lane_key()) {
        tracing::warn!(
            target: "thegn::placement",
            lane = %template.lane_key(),
            %error,
            "could not clear autoscale lane marker"
        );
    }
    thegn_core::msg::info(&format!(
        "placement: provisioned {name} ({}) at {ip}",
        template.lane_key()
    ));
    Ok(name)
}

/// The `[host.*]`-shaped def for an engine-created box: ssh as root with the
/// managed keypair, host key accepted on first connect (a fresh VM's key is
/// unknown by definition), runtime install pre-consented (thegn owns it).
fn engine_host_config(name: &str, ip: &str) -> Result<HostConfig> {
    let identity = thegn_core::managed_ssh::list()?
        .into_iter()
        .find(|record| record.instance == name)
        .map(|record| record.key_path)
        .or_else(|| {
            crate::agent::sprite_ssh_keypair()
                .ok()
                .map(|(path, _)| path)
        })
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(HostConfig {
        reach: HostReach::Ssh,
        install_runtime: InstallConsent::Auto,
        ssh: EnvSshConfig {
            host: format!("root@{ip}"),
            port: 22,
            identity,
            forward_agent: false,
            // Managed fresh VM (no per-instance known_hosts registry entry, so
            // accept-new against the global file) — via the one chokepoint.
            extra_args: thegn_core::hostkey::host_key_args(
                thegn_core::hostkey::HostKeyClass::ManagedFresh,
                &thegn_core::hostkey::HostKeyContext::default(),
            ),
            ..EnvSshConfig::default()
        },
        ..HostConfig::default()
    })
}

/// The def + binding for an engine host persisted this session (the loaded
/// Config predates `put_host_def`, so synthesize from the DB row). A failed
/// read is an error, never "no such host".
pub(crate) fn db_host_def(
    db: &Db,
    name: &str,
) -> anyhow::Result<Option<(HostConfig, HostBinding)>> {
    let defs = db
        .host_defs()
        .with_context(|| format!("read the engine host def for {name}"))?;
    let Some((_, hc)) = defs.into_iter().find(|(n, _)| n == name) else {
        return Ok(None);
    };
    let mut c = Config::default();
    c.host.insert(name.to_string(), hc.clone());
    Ok(c.host_binding(name).map(|binding| (hc, binding)))
}

/// Stamp a lane cooldown (escalating per consecutive failure, capped).
fn cool_lane(db: &Db, template: &ManagedTemplate, reason: &str, cfg: &Config) {
    let key = template.lane_key();
    let now_ms = unix_now() * 1000;
    let consecutive = db
        .health_get(&key)
        .ok()
        .flatten()
        .map(|m| m.consecutive.saturating_add(1))
        .unwrap_or(1);
    let base = cfg.placement.autoscale.cooldown_secs.max(1);
    let mult = 2u64
        .saturating_pow(consecutive.saturating_sub(1))
        .min(COOLDOWN_CAP_MULT);
    let _ = db.health_mark(&HealthMarker {
        // best-effort: cooldown marker: a lost marker only retries the create sooner
        key,
        kind: "create_failure".into(),
        reason: reason.chars().take(200).collect(),
        since_ms: now_ms,
        retry_at_ms: now_ms.saturating_add(thegn_core::time_policy::saturating_i64(
            u128::from(base) * u128::from(mult) * 1000,
        )),
        consecutive,
    });
}

/// One host as scale-down sees it, from its two state reads. A failed read or
/// unknown age keeps the host this tick: it still counts toward `min_hosts`
/// but is never idle past the threshold.
fn scale_down_input(
    row: &HostCapacityRow,
    tenants: anyhow::Result<u32>,
    last_used: anyhow::Result<Option<i64>>,
    now: i64,
) -> (thegn_core::scheduler::ScaleDownHost, Option<String>) {
    let (tenants, tenant_error) = match tenants {
        Ok(tenants) => (tenants, None),
        Err(error) => (
            0,
            Some(format!("its tenant count could not be read ({error:#})")),
        ),
    };
    let (last_used, last_use_error) = match last_used {
        Ok(last_used) => (last_used, None),
        Err(error) => (
            None,
            Some(format!("its last use could not be read ({error:#})")),
        ),
    };
    let mut reasons = Vec::with_capacity(3);
    if let Some(error) = tenant_error {
        reasons.push(error);
    }
    if let Some(error) = last_use_error {
        reasons.push(error);
    }
    if reasons.is_empty() && last_used.is_none() && row.created_at.is_none() {
        reasons.push(
            "it has no recorded creation time or last use, so its idle time is unknown".into(),
        );
    }
    let reason = (!reasons.is_empty()).then(|| reasons.join("; "));
    let idle_secs = if reason.is_some() {
        0
    } else {
        let anchor = last_used.unwrap_or(0).max(row.created_at.unwrap_or(0));
        now.saturating_sub(anchor).max(0) as u64
    };
    (
        thegn_core::scheduler::ScaleDownHost {
            host: row.host.clone(),
            ownership: row.ownership,
            tenants,
            engine_created: true,
            idle_secs,
        },
        reason,
    )
}

/// Maintainer-tick pass: scale down drained engine hosts (pure decision via
/// [`thegn_core::scheduler::decide_scaledown`]) and reap crash orphans
/// (created instances that never got registered). Blocking; call off-loop.
pub(crate) fn scaledown_tick(cfg: &Config) {
    let a = &cfg.placement.autoscale;
    if !cfg.placement.enabled || !a.enabled {
        return;
    }
    let Some((db, rows)) =
        scaledown_state(Db::open, |db| db.capacity_all(), warn_scaledown_unreadable)
    else {
        return;
    };
    let now = unix_now();
    let mut inputs = Vec::new();
    for row in &rows {
        if row.ownership != HostOwnership::Managed || row.template.is_empty() {
            continue;
        }
        let (input, read_failure) = scale_down_input(
            row,
            db.reserved_totals(&row.host).map(|totals| totals.tenants),
            db.host_get(&row.host)
                .map(|host| host.and_then(|host| host.last_used)),
            now,
        );
        if let Some(reason) = read_failure {
            let name = row.host.config_name().unwrap_or("?");
            thegn_core::msg::warn(&format!(
                "placement: engine host {name} ({}) kept this scale-down tick: {reason}; nothing destroyed",
                row.provider
            ));
        }
        inputs.push(input);
    }
    let victims =
        thegn_core::scheduler::decide_scaledown(&inputs, a.scale_down_idle_secs, a.min_hosts);
    for host in victims {
        destroy_engine_host(&db, &host, &rows);
    }
    reap_unregistered(cfg, &db, &rows);
}

fn scaledown_state(
    open: impl FnOnce() -> Result<Db>,
    read_capacity: impl FnOnce(&Db) -> Result<Vec<HostCapacityRow>>,
    mut warn: impl FnMut(&str, &anyhow::Error),
) -> Option<(Db, Vec<HostCapacityRow>)> {
    let db = match open() {
        Ok(db) => db,
        Err(error) => {
            warn("the database could not be opened", &error);
            return None;
        }
    };
    match read_capacity(&db) {
        Ok(rows) => Some((db, rows)),
        Err(error) => {
            warn("host capacity could not be read", &error);
            None
        }
    }
}

/// How often a scale-down tick that cannot read its state warns (the tick
/// itself runs every minute).
const SCALEDOWN_UNREADABLE_WARN_EVERY: std::time::Duration =
    std::time::Duration::from_secs(15 * 60);

static SCALEDOWN_UNREADABLE_WARNED: std::sync::Mutex<Option<std::time::Instant>> =
    std::sync::Mutex::new(None);

/// The rate-limited warning for a scale-down tick that skipped because its
/// state was unreadable: `Some(text)` when one is due at `now`, recording it
/// in `last`; `None` inside the quiet interval.
fn scaledown_unreadable_warning(
    last: &mut Option<std::time::Instant>,
    now: std::time::Instant,
    what: &str,
    error: &anyhow::Error,
) -> Option<String> {
    if last.is_some_and(|at| now.saturating_duration_since(at) < SCALEDOWN_UNREADABLE_WARN_EVERY) {
        return None;
    }
    *last = Some(now);
    Some(format!(
        "placement: autoscale scale-down skipped: {what} ({error:#}); idle engine hosts are not scaled down and keep running and billing until this is fixed"
    ))
}

fn warn_scaledown_unreadable(what: &str, error: &anyhow::Error) {
    let text = scaledown_unreadable_warning(
        &mut SCALEDOWN_UNREADABLE_WARNED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        std::time::Instant::now(),
        what,
        error,
    );
    if let Some(text) = text {
        thegn_core::msg::warn(&text);
    }
}

fn destroy_engine_host(db: &Db, host: &HostId, rows: &[HostCapacityRow]) {
    let Some(row) = rows.iter().find(|r| &r.host == host) else {
        return;
    };
    let Some(name) = host.config_name() else {
        return;
    };
    let template = ManagedTemplate {
        provider: row.provider.clone(),
        size: row.template.clone(),
        ..Default::default()
    };
    let pc = lane_provider_config(&template);
    let Some(provider) = crate::provider_factory::vps_provider_for(&pc, name) else {
        report_scale_down_blocked(
            name,
            &scale_down_blocked_message(
                name,
                &row.provider,
                "its provider could not be built: the API token is unresolved or the VPS ledger record is unreadable",
            ),
        );
        return;
    };
    // The victim list was planned from an earlier capacity snapshot. A host
    // that was replaced or reclassified since then must not inherit that plan.
    let current = db.capacity_get(host);
    if !capacity_plan_unchanged(row, current) {
        report_scale_down_blocked(
            name,
            &scale_down_blocked_message(
                name,
                &row.provider,
                "its capacity ownership record changed during this scale-down pass",
            ),
        );
        return;
    }
    match crate::agent::block_on_provider(|| async {
        use thegn_svc::provider::RemoteProvider;
        provider.destroy(name).await
    }) {
        Ok(()) => {
            match db.stop_compute_meter(name, thegn_core::util::now_ms()) {
                Ok(_) => {
                    // Do not remove the capacity row until final accrual and
                    // meter stop have committed. If the write fails, the next
                    // tick still has this row and can retry cleanup.
                    if let Err(error) = db.capacity_delete(host) {
                        thegn_core::msg::warn(&format!(
                            "placement: destroyed host {name}, but could not remove its capacity row: {error:#}"
                        ));
                        return;
                    }
                    if let Err(error) = db.host_delete(host) {
                        thegn_core::msg::warn(&format!(
                            "placement: destroyed host {name}, but could not remove its host definition: {error:#}"
                        ));
                    }
                    rearm_scale_down_report(name);
                    note_capacity_freed();
                    thegn_core::msg::info(&format!("placement: scaled down idle host {name}"));
                }
                Err(error) => {
                    report_scale_down_blocked(
                        name,
                        &scale_down_blocked_message(
                            name,
                            &row.provider,
                            &format!(
                                "deletion was confirmed but final cost accounting failed ({error:#})"
                            ),
                        ),
                    );
                }
            }
        }
        Err(e) => report_scale_down_blocked(
            name,
            &scale_down_blocked_message(name, &row.provider, &format!("the destroy failed ({e})")),
        ),
    }
}

fn capacity_plan_unchanged(
    planned: &HostCapacityRow,
    current: anyhow::Result<Option<HostCapacityRow>>,
) -> bool {
    matches!(current, Ok(Some(ref row)) if row == planned)
}

fn scale_down_blocked_message(name: &str, provider: &str, why: &str) -> String {
    format!(
        "placement: idle engine host {name} ({provider}) was not scaled down: {why}; it keeps running and billing until this is fixed"
    )
}

static SCALE_DOWN_REPORTED: std::sync::Mutex<std::collections::BTreeSet<String>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

fn report_scale_down_blocked_with(
    name: &str,
    text: &str,
    tui_active: bool,
    toast: impl FnOnce(&str),
) {
    thegn_core::msg::warn(text);
    let newly_reported = tui_active
        && SCALE_DOWN_REPORTED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(name.to_owned());
    if newly_reported {
        toast(text);
    }
}

fn report_scale_down_blocked(name: &str, text: &str) {
    report_scale_down_blocked_with(name, text, thegn_core::msg::tui_active(), |text| {
        if let Some(notify) = crate::notify::global() {
            notify.emit_status(text);
            notify.emit_toast(text, thegn_core::notification::Priority::Notice);
        }
    });
}

fn rearm_scale_down_report(name: &str) {
    SCALE_DOWN_REPORTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(name);
}

fn auto_host_name(size: &str, nonce: [u8; 8]) -> String {
    let random = nonce
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("{AUTO_PREFIX}{}-{random}", thegn_core::util::slugify(size))
}

#[derive(Debug, PartialEq, Eq)]
enum AutoOrphan {
    Quarantine(&'static str),
    Skip,
}

/// Pure ownership/orphan classification for an old, unregistered `tg-auto-*`
/// engine host. Labels locate candidates only. Without a readable capacity
/// ownership record and an exact-object mutation fence, candidates quarantine.
fn classify_auto_orphan(
    inst: &thegn_svc::vps::VpsInstance,
    ours_ctl: &str,
    ours_host: &str,
    rows: &[HostCapacityRow],
    now: i64,
) -> AutoOrphan {
    let known = rows
        .iter()
        .any(|r| r.host.config_name() == Some(inst.name.as_str()));
    let old = inst
        .created
        .is_some_and(|c| now.saturating_sub(c) > ORPHAN_AGE_SECS);
    if !inst.name.starts_with(AUTO_PREFIX) || known || !old {
        return AutoOrphan::Skip;
    }
    match thegn_svc::vps::controller::classify_ownership(&inst.labels, ours_ctl, ours_host) {
        thegn_svc::vps::controller::Ownership::Ours => AutoOrphan::Quarantine(
            "matching controller label has no capacity ownership record; reconcile the provider ledger before cleanup",
        ),
        thegn_svc::vps::controller::Ownership::LegacyHost => AutoOrphan::Quarantine(
            "legacy tg-host label without a controller id; ownership is ambiguous",
        ),
        thegn_svc::vps::controller::Ownership::Foreign
        | thegn_svc::vps::controller::Ownership::Unlabelled => AutoOrphan::Skip,
    }
}

/// One VPS lane per provider: listing a vendor account returns every instance
/// in it, whatever size the lane names, so two lanes on one provider (e.g.
/// `hetzner/cx22` and `hetzner/cx32`) would list and classify the same
/// orphans twice. Keeps the first lane for each trimmed provider name.
fn reaper_lanes(managed: &[ManagedTemplate]) -> Vec<&ManagedTemplate> {
    let mut seen = std::collections::BTreeSet::new();
    managed
        .iter()
        .filter(|t| {
            let Some(identity) = canonical_vps_provider(&t.provider) else {
                return false;
            };
            seen.insert(identity.to_string())
        })
        .collect()
}

fn canonical_vps_provider(provider: &str) -> Option<&'static str> {
    match thegn_svc::vps::VpsKind::parse(provider.trim())? {
        thegn_svc::vps::VpsKind::Hetzner => Some("hetzner"),
        thegn_svc::vps::VpsKind::DigitalOcean => Some("digitalocean"),
    }
}

/// Quarantine old `tg-auto-*` candidates without a capacity row. Labels
/// locate candidates only; they do not authorize a provider mutation.
fn reap_unregistered(cfg: &Config, _db: &Db, rows: &[HostCapacityRow]) {
    let ours_ctl = match thegn_svc::vps::controller::controller_id() {
        Ok(id) => id,
        Err(error) => {
            thegn_core::msg::warn(&format!(
                "placement: autoscale reaper skipped: controller id unavailable ({error:#}); nothing destroyed"
            ));
            return;
        }
    };
    let now = unix_now();
    let ours = thegn_svc::vps::host_label();
    for t in reaper_lanes(&cfg.placement.autoscale.managed) {
        let mut pc = lane_provider_config(t);
        if let Some(provider) = canonical_vps_provider(&t.provider) {
            pc.provider = provider.to_string();
        }
        let Some(provider) = crate::provider_factory::vps_provider_for(&pc, "reap-probe") else {
            thegn_core::msg::warn(&format!(
                "placement: autoscale orphan scan for {}/{} skipped: provider credentials or managed identity unavailable; no candidates changed",
                t.provider, t.size
            ));
            continue;
        };
        let instances = match crate::agent::block_on_provider(|| async {
            Ok(provider.list_detailed_inventory(true).await)
        }) {
            Ok(thegn_svc::vps::Inventory::Complete(instances)) => instances,
            Ok(thegn_svc::vps::Inventory::Partial { reason, .. }) => {
                thegn_core::msg::warn(&format!(
                    "placement: autoscale orphan scan for {}/{} incomplete ({reason}); no candidates changed",
                    t.provider, t.size
                ));
                continue;
            }
            Ok(thegn_svc::vps::Inventory::Unknown(reason)) => {
                thegn_core::msg::warn(&format!(
                    "placement: autoscale orphan scan for {}/{} unavailable ({reason}); no candidates changed",
                    t.provider, t.size
                ));
                continue;
            }
            Ok(thegn_svc::vps::Inventory::UnknownError(error)) | Err(error) => {
                thegn_core::msg::warn(&format!(
                    "placement: autoscale orphan scan for {}/{} failed ({error:#}); no candidates changed",
                    t.provider, t.size
                ));
                continue;
            }
        };
        for inst in instances {
            match classify_auto_orphan(&inst, &ours_ctl, &ours, rows, now) {
                AutoOrphan::Skip => {}
                AutoOrphan::Quarantine(reason) => thegn_core::msg::warn(&format!(
                    "placement: quarantined unregistered engine host {}: {reason}; not destroyed",
                    inst.name
                )),
            }
        }
    }
}

/// Queue registry: worktrees whose placement queued (no capacity), each with
/// the capacity epoch it queued at. The maintainer tick re-notifies once
/// capacity frees; the actual re-place runs on the worktree's next
/// materialize.
static QUEUED: std::sync::LazyLock<std::sync::Mutex<std::collections::BTreeMap<String, u64>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::BTreeMap::new()));

/// Bumped each time this process sees capacity free up (see
/// `note_capacity_freed`).
static CAPACITY_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Record that a queued placement could now succeed: a tenancy was released,
/// an engine host was scaled down (freeing an autoscale slot and its budget),
/// or a lane's failure marker cleared on a successful create. Only events seen
/// by this process count; a lane whose cooldown simply expires, or a release
/// made by another process, is picked up on the worktree's next re-open.
pub(crate) fn note_capacity_freed() {
    CAPACITY_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

/// Release a tenancy and notify queued worktrees only when a live row changed.
pub(crate) fn release_tenancy(db: &Db, sandbox: &str, now: i64) -> Result<bool> {
    let released = db.tenancy_release(sandbox, now)?;
    if released {
        note_capacity_freed();
    }
    Ok(released)
}

pub(crate) fn release_tenancy_if_matches(db: &Db, observed: &TenancyRow, now: i64) -> Result<bool> {
    let released = db.tenancy_release_if_matches(observed, now)?;
    if released {
        note_capacity_freed();
    }
    Ok(released)
}

pub(crate) fn queue_worktree(worktree: &str) {
    let epoch = CAPACITY_EPOCH.load(std::sync::atomic::Ordering::SeqCst);
    QUEUED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(worktree.to_string(), epoch);
}

/// Remove a queued placement after it succeeds or its worktree is deleted.
pub(crate) fn forget_queued_worktree(worktree: &str) {
    QUEUED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(worktree);
}

/// Drain the queued worktrees whose placement could now succeed: those queued
/// before the latest `note_capacity_freed`. Worktrees queued since stay
/// queued. Returns the notified set.
pub(crate) fn nudge_queued() -> Vec<String> {
    let epoch = CAPACITY_EPOCH.load(std::sync::atomic::Ordering::SeqCst);
    let mut q = QUEUED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let drained: Vec<String> = q
        .iter()
        .filter(|(_, queued_at)| **queued_at < epoch)
        .map(|(worktree, _)| worktree.clone())
        .collect();
    for worktree in &drained {
        q.remove(worktree);
    }
    drained
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lane_config_uses_provider_default_cap() {
        let t = ManagedTemplate {
            provider: "hetzner".into(),
            region: "fsn1".into(),
            size: "cx32".into(),
            ..Default::default()
        };
        let pc = lane_provider_config(&t);
        assert_eq!(pc.provider, "hetzner");
        assert_eq!(pc.region, "fsn1");
        assert_eq!(pc.size, "cx32");
        assert_eq!(pc.max_instances, 0, "zero selects the provider default cap");
    }

    #[test]
    fn only_explicit_provider_cap_refusal_is_definitive() {
        assert!(is_definitive_provider_cap_refusal(&anyhow::anyhow!(
            "vps: 1 managed instances already exist (max_instances = 1); destroy one"
        )));
        assert!(!is_definitive_provider_cap_refusal(&anyhow::anyhow!(
            "vps: request timed out after submission"
        )));
    }

    #[test]
    fn provision_refuses_non_vps_lanes() {
        let cfg = Config::default();
        let db = Db::open_memory().unwrap();
        let t = ManagedTemplate {
            provider: "sprites".into(),
            size: "big".into(),
            ..Default::default()
        };
        let err = provision_managed(&cfg, &db, &t).unwrap_err();
        assert!(err.to_string().contains("not a sizable VPS kind"), "{err}");
    }

    #[test]
    fn provision_reports_an_overlong_size_as_an_invalid_name() {
        let _state = crate::testenv::IsolatedState::new();
        let cfg = Config::default();
        let db = Db::open_memory().unwrap();
        // "tg-auto-" + 40 + "-" + 16 hex = 65 bytes, past the 63-byte limit.
        let t = ManagedTemplate {
            provider: "hetzner".into(),
            size: "x".repeat(40),
            ..Default::default()
        };
        let err = format!("{:#}", provision_managed(&cfg, &db, &t).unwrap_err());
        assert!(err.contains("not a valid provider name"), "{err}");
        assert!(!err.contains("API token"), "{err}");
        assert!(db.live_compute_meters().unwrap().is_empty());
    }

    #[test]
    fn cooldown_escalates_and_caps() {
        let cfg = Config::default(); // cooldown_secs = 60
        let db = Db::open_memory().unwrap();
        let t = ManagedTemplate {
            provider: "hetzner".into(),
            size: "cx32".into(),
            ..Default::default()
        };
        cool_lane(&db, &t, "boom", &cfg);
        let m1 = db.health_get("tpl:hetzner/cx32").unwrap().unwrap();
        assert_eq!(m1.consecutive, 1);
        assert_eq!(m1.retry_at_ms - m1.since_ms, 60_000);
        cool_lane(&db, &t, "boom again", &cfg);
        let m2 = db.health_get("tpl:hetzner/cx32").unwrap().unwrap();
        assert_eq!(m2.consecutive, 2);
        assert_eq!(m2.retry_at_ms - m2.since_ms, 120_000);
        for _ in 0..8 {
            cool_lane(&db, &t, "still down", &cfg);
        }
        let m = db.health_get("tpl:hetzner/cx32").unwrap().unwrap();
        assert_eq!(
            m.retry_at_ms - m.since_ms,
            (60 * COOLDOWN_CAP_MULT * 1000) as i64,
            "escalation capped"
        );
    }

    #[test]
    fn cooldown_escalation_saturates_a_corrupt_count() {
        let cfg = Config::default();
        let db = Db::open_memory().unwrap();
        let t = ManagedTemplate {
            provider: "hetzner".into(),
            size: "cx32".into(),
            ..Default::default()
        };
        db.health_mark(&HealthMarker {
            key: t.lane_key(),
            kind: "create_failure".into(),
            reason: "boom".into(),
            since_ms: 1000,
            retry_at_ms: 5000,
            consecutive: u32::MAX,
        })
        .unwrap();
        cool_lane(&db, &t, "boom again", &cfg);
        let m = db.health_get(&t.lane_key()).unwrap().unwrap();
        assert_eq!(m.consecutive, u32::MAX);
        assert_eq!(
            m.retry_at_ms - m.since_ms,
            (60 * COOLDOWN_CAP_MULT * 1000) as i64
        );
    }

    #[test]
    fn engine_host_config_shape() {
        let hc = engine_host_config("missing-test-instance", "203.0.113.7").unwrap();
        assert_eq!(hc.reach, HostReach::Ssh);
        assert_eq!(hc.install_runtime, InstallConsent::Auto);
        assert_eq!(hc.ssh.host, "root@203.0.113.7");
        // The host-key args are the ManagedFresh chokepoint's; assert against
        // its output (keeps host-key literals out of every file but hostkey.rs).
        let expected = thegn_core::hostkey::host_key_args(
            thegn_core::hostkey::HostKeyClass::ManagedFresh,
            &thegn_core::hostkey::HostKeyContext::default(),
        );
        assert_eq!(hc.ssh.extra_args, expected);
        assert!(
            !hc.ssh.forward_agent,
            "managed fresh VM forces no forwarding"
        );
    }

    fn auto_inst(
        name: &str,
        host_label: Option<&str>,
        ctl: Option<&str>,
        created: i64,
    ) -> thegn_svc::vps::VpsInstance {
        let mut labels = std::collections::BTreeMap::new();
        labels.insert("tg-managed".to_string(), "1".to_string());
        if let Some(h) = host_label {
            labels.insert("tg-host".to_string(), h.to_string());
        }
        if let Some(controller) = ctl {
            labels.insert("tg-ctl".to_string(), controller.to_string());
        }
        thegn_svc::vps::VpsInstance {
            id: "1".into(),
            name: name.into(),
            ip: None,
            running: true,
            created: Some(created),
            labels,
            size: None,
            region: None,
        }
    }

    #[test]
    fn reaper_skips_another_hosts_engine_vm() {
        let now = 1_000_000 + ORPHAN_AGE_SECS + 60; // old enough
        let rows: Vec<HostCapacityRow> = Vec::new(); // not known locally
        // A `tg-auto-*` engine host old + unknown, but labelled for ANOTHER host:
        // must NEVER be reaped (that's another controller's live compute).
        let theirs = auto_inst(
            "tg-auto-cx32-abc123",
            Some("other-host-xyz"),
            Some("b".repeat(32).as_str()),
            1_000_000,
        );
        assert_eq!(
            classify_auto_orphan(&theirs, &"a".repeat(32), "our-host-abc", &rows, now),
            AutoOrphan::Skip,
            "a different controller label decides ownership alone"
        );
        // A matching controller label locates it, but cannot authorize a
        // destroy without a readable fenced ownership record.
        let ours = auto_inst(
            "tg-auto-cx32-abc123",
            Some("other-host-xyz"),
            Some(&"a".repeat(32)),
            1_000_000,
        );
        assert!(matches!(
            classify_auto_orphan(&ours, &"a".repeat(32), "our-host-abc", &rows, now),
            AutoOrphan::Quarantine(_)
        ));
    }

    #[test]
    fn reaper_respects_prefix_age_and_registration() {
        let now = 1_000_000 + ORPHAN_AGE_SECS + 60;
        let rows: Vec<HostCapacityRow> = Vec::new();
        // Unlabelled instance (legacy / foreign) ⇒ not ours, skip.
        let unlabelled = auto_inst("tg-auto-cx32-abc123", None, None, 1_000_000);
        assert_eq!(
            classify_auto_orphan(&unlabelled, &"a".repeat(32), "our-host-abc", &rows, now),
            AutoOrphan::Skip
        );
        // Not a tg-auto-* name ⇒ skip even if labelled for us.
        let non_engine = auto_inst(
            "tg-dev-x1",
            Some("our-host-abc"),
            Some(&"a".repeat(32)),
            1_000_000,
        );
        assert_eq!(
            classify_auto_orphan(&non_engine, &"a".repeat(32), "our-host-abc", &rows, now),
            AutoOrphan::Skip
        );
        // Too young ⇒ skip (create/register may still be in flight).
        let young = auto_inst(
            "tg-auto-cx32-abc123",
            Some("our-host-abc"),
            Some(&"a".repeat(32)),
            now,
        );
        assert_eq!(
            classify_auto_orphan(&young, &"a".repeat(32), "our-host-abc", &rows, now),
            AutoOrphan::Skip
        );
        // Known locally (has a capacity row) ⇒ skip (it's registered).
        let known_rows = vec![HostCapacityRow {
            host: HostId::named("tg-auto-cx32-abc123"),
            ownership: HostOwnership::Managed,
            spec: None,
            overcommit_cpu_pct: 0,
            overcommit_mem_pct: 0,
            provider: "hetzner".into(),
            template: "cx32".into(),
            created_at: Some(1_000_000),
            measured: None,
            updated_at: 1_000_000,
        }];
        let ours = auto_inst(
            "tg-auto-cx32-abc123",
            Some("our-host-abc"),
            Some(&"a".repeat(32)),
            1_000_000,
        );
        assert_eq!(
            classify_auto_orphan(&ours, &"a".repeat(32), "our-host-abc", &known_rows, now),
            AutoOrphan::Skip
        );
    }

    #[test]
    fn auto_orphan_requires_exact_controller_id() {
        let now = 1_000_000 + ORPHAN_AGE_SECS + 60;
        let rows = Vec::new();
        let ours_ctl = "a".repeat(32);
        let ours = auto_inst(
            "tg-auto-cx32-0000000000000001",
            None,
            Some(&ours_ctl),
            1_000_000,
        );
        assert!(matches!(
            classify_auto_orphan(&ours, &ours_ctl, "our-host-abc", &rows, now),
            AutoOrphan::Quarantine(_)
        ));
        let foreign_ctl = "b".repeat(32);
        let foreign = auto_inst(
            "tg-auto-cx32-0000000000000002",
            Some("our-host-abc"),
            Some(&foreign_ctl),
            1_000_000,
        );
        assert_eq!(
            classify_auto_orphan(&foreign, &ours_ctl, "our-host-abc", &rows, now),
            AutoOrphan::Skip
        );
    }

    #[test]
    fn legacy_host_engine_vm_is_quarantined_not_reaped() {
        let now = 1_000_000 + ORPHAN_AGE_SECS + 60;
        let rows = Vec::new();
        let legacy = auto_inst(
            "tg-auto-cx32-0000000000000003",
            Some("our-host-abc"),
            None,
            1_000_000,
        );
        assert!(matches!(
            classify_auto_orphan(&legacy, &"a".repeat(32), "our-host-abc", &rows, now),
            AutoOrphan::Quarantine(_)
        ));
    }

    #[test]
    fn auto_host_names_are_random_per_create() {
        let zero = auto_host_name("cx32", [0; 8]);
        assert_eq!(zero, "tg-auto-cx32-0000000000000000");
        let first = auto_host_name("cx32", [1; 8]);
        let second = auto_host_name("cx32", [2; 8]);
        assert_ne!(first, second);
        assert!(first.len() <= 63);
        assert!(thegn_svc::vps::registry::checked_name(&first).is_ok());
    }

    #[test]
    fn db_host_def_finds_a_def_persisted_after_config_load() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        let name = "tg-auto-cx32-0000000000000001";
        let hc = HostConfig {
            reach: HostReach::Local,
            ..HostConfig::default()
        };
        db.put_host_def(name, &hc, 1).unwrap();

        let found = db_host_def(&db, name).unwrap();
        assert!(matches!(found, Some((_, binding)) if binding.id == HostId::named(name)));
    }

    #[test]
    fn db_host_def_is_none_for_an_unknown_name() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();

        assert!(
            db_host_def(&db, "tg-auto-cx32-0000000000000001")
                .unwrap()
                .is_none()
        );
    }

    fn managed_row(name: &str, created_at: i64) -> HostCapacityRow {
        HostCapacityRow {
            host: HostId::named(name),
            ownership: HostOwnership::Managed,
            spec: None,
            overcommit_cpu_pct: 0,
            overcommit_mem_pct: 0,
            provider: "hetzner".into(),
            template: "cx22".into(),
            created_at: Some(created_at),
            measured: None,
            updated_at: created_at,
        }
    }

    #[test]
    fn scale_down_input_keeps_a_host_whose_tenants_cannot_be_read() {
        let row = managed_row("tg-auto-unreadable-tenants", 1_000);
        let (input, reason) =
            scale_down_input(&row, Err(anyhow!("database is locked")), Ok(None), 9_000);

        assert_eq!(input.idle_secs, 0);
        let reason = reason.expect("tenant read failure should have a reason");
        assert!(
            reason.contains("tenant count") && reason.contains("database is locked"),
            "{reason}"
        );
        assert!(thegn_core::scheduler::decide_scaledown(&[input], 60, 0).is_empty());
    }

    #[test]
    fn scale_down_input_keeps_a_host_whose_last_use_cannot_be_read() {
        let row = managed_row("tg-auto-unreadable-last-use", 1_000);
        let (input, reason) =
            scale_down_input(&row, Ok(0), Err(anyhow!("host row is corrupt")), 9_000);

        assert_eq!(input.idle_secs, 0);
        let reason = reason.expect("last-use read failure should have a reason");
        assert!(
            reason.contains("last use") && reason.contains("host row is corrupt"),
            "{reason}"
        );
        assert!(thegn_core::scheduler::decide_scaledown(&[input], 60, 0).is_empty());
    }

    #[test]
    fn scale_down_input_keeps_a_host_with_no_creation_time_or_last_use() {
        let row = HostCapacityRow {
            created_at: None,
            ..managed_row("tg-auto-unknown-age", 0)
        };
        let (input, reason) = scale_down_input(&row, Ok(0), Ok(None), 9_000);

        assert_eq!(input.idle_secs, 0);
        let reason = reason.expect("unknown age should have a reason");
        assert!(
            reason.contains("no recorded creation time or last use"),
            "{reason}"
        );
        assert!(thegn_core::scheduler::decide_scaledown(&[input], 60, 0).is_empty());
    }

    #[test]
    fn scale_down_input_measures_a_host_without_a_creation_time_from_its_last_use() {
        let row = HostCapacityRow {
            created_at: None,
            ..managed_row("tg-auto-no-create-record", 0)
        };
        let (input, reason) = scale_down_input(&row, Ok(0), Ok(Some(5_000)), 9_000);

        assert_eq!(input.idle_secs, 4_000);
        assert!(reason.is_none());
    }

    #[test]
    fn scale_down_input_measures_idle_from_the_later_of_create_and_last_use() {
        let row = managed_row("tg-auto-readable", 1_000);
        let (input, reason) = scale_down_input(&row, Ok(2), Ok(Some(5_000)), 9_000);

        assert_eq!(input.idle_secs, 4_000);
        assert_eq!(input.tenants, 2);
        assert!(reason.is_none());
    }

    #[test]
    fn unreadable_host_still_counts_toward_min_hosts() {
        let unreadable_row = managed_row("tg-auto-unreadable", 0);
        let idle_row = managed_row("tg-auto-idle", 1_000);
        let (unreadable, reason) = scale_down_input(
            &unreadable_row,
            Err(anyhow!("database is locked")),
            Ok(None),
            11_000,
        );
        let (idle, idle_reason) = scale_down_input(&idle_row, Ok(0), Ok(None), 11_000);

        assert!(reason.is_some());
        assert!(idle_reason.is_none());
        assert_eq!(idle.idle_secs, 10_000);
        assert_eq!(
            thegn_core::scheduler::decide_scaledown(&[unreadable, idle], 60, 1),
            vec![HostId::named("tg-auto-idle")]
        );
    }

    #[test]
    fn scale_down_blocked_message_names_the_host_and_the_cost() {
        let cause = "its provider could not be built: the API token is unresolved or the VPS ledger record is unreadable";
        let text = scale_down_blocked_message("tg-auto-test-message", "hetzner", cause);
        assert!(text.contains("tg-auto-test-message"));
        assert!(text.contains("(hetzner)"));
        assert!(text.contains("was not scaled down"));
        assert!(text.contains(cause));
        assert!(!text.contains("see the warning above"));
        assert!(text.contains("keeps running and billing"));
    }

    #[test]
    fn scale_down_report_toasts_once_per_host_while_the_tui_runs() {
        let name = "tg-auto-test-once";
        let mut toasts: u32 = 0;
        report_scale_down_blocked_with(name, "t", true, |_| toasts += 1);
        report_scale_down_blocked_with(name, "t", true, |_| toasts += 1);
        assert_eq!(toasts, 1);
        rearm_scale_down_report(name);
    }

    #[test]
    fn scale_down_report_never_toasts_without_the_tui() {
        let mut toasts: u32 = 0;
        report_scale_down_blocked_with("tg-auto-test-no-tui", "t", false, |_| toasts += 1);
        assert_eq!(toasts, 0);
    }

    #[test]
    fn scale_down_success_rearms_the_report() {
        let name = "tg-auto-test-rearm";
        let mut toasts: u32 = 0;
        report_scale_down_blocked_with(name, "t", true, |_| toasts += 1);
        rearm_scale_down_report(name);
        report_scale_down_blocked_with(name, "t", true, |_| toasts += 1);
        assert_eq!(toasts, 2);
        rearm_scale_down_report(name);
    }

    #[test]
    fn scale_down_stale_capacity_plan_is_rejected() {
        let planned = managed_row("tg-auto-small-0000000000000000", 10);
        assert!(capacity_plan_unchanged(&planned, Ok(Some(planned.clone()))));

        let mut replaced = planned.clone();
        replaced.updated_at += 1;
        assert!(!capacity_plan_unchanged(&planned, Ok(Some(replaced))));
        assert!(!capacity_plan_unchanged(&planned, Ok(None)));
        assert!(!capacity_plan_unchanged(
            &planned,
            Err(anyhow::anyhow!("db unavailable"))
        ));
    }

    #[test]
    fn queue_nudges_only_worktrees_queued_before_capacity_freed() {
        use thegn_core::capacity::ResourceReq;
        use thegn_core::store::{PlacementStore, TenancyMode, TenancyRow, TenancyState};
        // One test owns the process-wide queue + epoch so parallel tests
        // cannot race each other's assertions.
        let _ = nudge_queued();
        let db = Db::open_memory().expect("in-memory database");
        queue_worktree("/wt/q1");
        queue_worktree("/wt/q2");
        queue_worktree("/wt/q1");
        assert!(
            nudge_queued().is_empty(),
            "nothing freed since queueing: no 'capacity may have freed' hint"
        );
        assert!(!release_tenancy(&db, "missing", 2).unwrap());
        assert!(!clear_lane_marker(&db, "tpl:hetzner/missing").unwrap());
        assert!(
            nudge_queued().is_empty(),
            "missing state does not advance capacity"
        );
        db.tenancy_force(
            &TenancyRow {
                sandbox: "live".into(),
                host: HostId::named("host-a"),
                worktree: "/wt/live".into(),
                zone: String::new(),
                mode: TenancyMode::Packed,
                req: ResourceReq::default(),
                state: TenancyState::Active,
                reserved_at: 1,
                activated_at: Some(1),
                released_at: None,
            },
            1,
        )
        .unwrap();
        assert!(release_tenancy(&db, "live", 2).unwrap());
        assert!(
            !release_tenancy(&db, "live", 3).unwrap(),
            "already released is a no-op"
        );
        queue_worktree("/wt/q3"); // queued after the release
        let drained = nudge_queued();
        assert_eq!(drained, vec!["/wt/q1".to_string(), "/wt/q2".to_string()]);
        assert!(nudge_queued().is_empty(), "q3 waits for the next release");
        db.health_mark(&HealthMarker {
            key: "tpl:hetzner/cx22".into(),
            kind: "create_failure".into(),
            reason: "test marker".into(),
            since_ms: 1,
            retry_at_ms: 10,
            consecutive: 1,
        })
        .unwrap();
        assert!(clear_lane_marker(&db, "tpl:hetzner/cx22").unwrap());
        assert_eq!(nudge_queued(), vec!["/wt/q3".to_string()]);
        // A worktree can succeed on a manual re-open while it is waiting in
        // the queue; a later unrelated capacity event must not hint it again.
        queue_worktree("/wt/manual-retry");
        forget_queued_worktree("/wt/manual-retry");
        queue_worktree("/wt/deleted");
        forget_queued_worktree("/wt/deleted");
        db.health_mark(&HealthMarker {
            key: "tpl:hetzner/cx23".into(),
            kind: "create_failure".into(),
            reason: "test marker".into(),
            since_ms: 1,
            retry_at_ms: 10,
            consecutive: 1,
        })
        .unwrap();
        assert!(clear_lane_marker(&db, "tpl:hetzner/cx23").unwrap());
        assert!(
            nudge_queued().is_empty(),
            "a successful manual retry is removed before the next capacity event"
        );
        assert!(nudge_queued().is_empty());
    }

    fn engine_def() -> HostConfig {
        engine_host_config("tg-auto-cx22-0000000000000009", "203.0.113.9").unwrap()
    }

    #[test]
    fn failed_capacity_write_removes_the_engine_host_def() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        let name = "tg-auto-cx22-0000000000000009";
        let row = managed_row(name, 1_000);

        let error = persist_engine_registration(&db, name, &engine_def(), &row, |_, _| {
            Err(anyhow!("disk full"))
        })
        .unwrap_err();

        assert!(format!("{error:#}").contains("disk full"), "{error:#}");
        assert!(
            db_host_def(&db, name).unwrap().is_none(),
            "a failed registration must not leave a host def behind"
        );
        assert!(db.capacity_get(&HostId::named(name)).unwrap().is_none());
    }

    #[test]
    fn successful_registration_keeps_def_and_capacity() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        let name = "tg-auto-cx22-0000000000000009";
        let row = managed_row(name, 1_000);

        persist_engine_registration(&db, name, &engine_def(), &row, |db, row| {
            db.capacity_put(row)
        })
        .unwrap();

        assert!(db_host_def(&db, name).unwrap().is_some());
        assert!(db.capacity_get(&HostId::named(name)).unwrap().is_some());
    }

    #[test]
    fn reaped_orphan_forgets_its_host_def() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        let name = "tg-auto-cx22-0000000000000009";
        db.put_host_def(name, &engine_def(), 1).unwrap();

        forget_engine_host_def(&db, name);

        assert!(db_host_def(&db, name).unwrap().is_none());
    }

    #[test]
    fn orphan_cleanup_only_removes_the_matching_engine_authority() {
        use thegn_core::config_env_tables::EnvSshConfig;
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().expect("in-memory database");
        let name = "tg-auto-cx22-0000000000000009";
        let expected = engine_host_config(name, "203.0.113.9").unwrap();
        db.put_host_def(name, &expected, 1).unwrap();
        assert!(forget_engine_host_def_if_matches(&db, name, &expected).unwrap());
        assert!(db_host_def(&db, name).unwrap().is_none());

        let independent = HostConfig {
            ssh: EnvSshConfig {
                host: "root@198.51.100.44".into(),
                ..Default::default()
            },
            ..HostConfig::default()
        };
        db.put_host_def(name, &independent, 2).unwrap();
        assert!(!forget_engine_host_def_if_matches(&db, name, &expected).unwrap());
        assert!(db_host_def(&db, name).unwrap().is_some());
    }

    #[test]
    fn reaper_cleanup_failure_keeps_vendor_instance_for_retry() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().expect("in-memory database");
        let name = "tg-auto-cx22-0000000000000010";
        let expected = engine_host_config(name, "203.0.113.10").unwrap();
        db.put_host_def(name, &expected, 1).unwrap();
        let mut destroyed = false;

        let result = destroy_orphan_and_cleanup(
            name,
            || Err(anyhow!("database is locked")),
            || {
                destroyed = true;
                Ok(())
            },
        );
        assert!(
            !destroyed,
            "the reaper preserves the vendor record when cleanup fails"
        );
        assert!(result.is_err());
        assert!(db_host_def(&db, name).unwrap().is_some());

        destroy_orphan_and_cleanup(
            name,
            || forget_engine_host_def_if_matches(&db, name, &expected).map(|_| ()),
            || {
                destroyed = true;
                Ok(())
            },
        )
        .unwrap();
        assert!(
            destroyed,
            "the reaper destroys only after local cleanup succeeds"
        );
        assert!(db_host_def(&db, name).unwrap().is_none());
    }

    #[test]
    fn reaper_lists_each_provider_account_once() {
        let lane = |provider: &str, size: &str| ManagedTemplate {
            provider: provider.into(),
            size: size.into(),
            ..Default::default()
        };
        let managed = vec![
            lane("hetzner", "cx22"),
            lane(" HETZNER ", "cx32"),
            lane("hetzner", "cx42"),
            lane("sprites", "big"),
            lane("digitalocean", "s-1vcpu-1gb"),
        ];

        let lanes: Vec<(String, String)> = reaper_lanes(&managed)
            .into_iter()
            .map(|t| (t.provider.clone(), t.size.clone()))
            .collect();

        assert_eq!(
            lanes,
            vec![
                ("hetzner".to_string(), "cx22".to_string()),
                ("digitalocean".to_string(), "s-1vcpu-1gb".to_string()),
            ]
        );
    }

    #[test]
    fn unreadable_scaledown_state_warns_with_the_error_then_rate_limits() {
        let mut last = None;
        let start = std::time::Instant::now();
        let error = anyhow!("database is locked");

        let first = scaledown_unreadable_warning(
            &mut last,
            start,
            "host capacity could not be read",
            &error,
        )
        .expect("first failure warns");
        assert!(first.contains("database is locked"), "{first}");
        assert!(first.contains("host capacity could not be read"), "{first}");
        assert!(first.contains("keep running and billing"), "{first}");

        let soon = start + std::time::Duration::from_secs(60);
        assert!(
            scaledown_unreadable_warning(&mut last, soon, "x", &error).is_none(),
            "the next minute's tick stays quiet"
        );
        let later = start + SCALEDOWN_UNREADABLE_WARN_EVERY;
        assert!(scaledown_unreadable_warning(&mut last, later, "x", &error).is_some());
    }

    #[test]
    fn scaledown_preflight_warns_on_open_and_capacity_read_errors() {
        let mut warnings = Vec::new();
        let opened = scaledown_state(
            || Err(anyhow!("database open denied")),
            |_| Ok(Vec::new()),
            |what, error| warnings.push(format!("{what}: {error:#}")),
        );
        assert!(opened.is_none());
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("database open denied"));

        let db = Db::open_memory().expect("in-memory database");
        let read = scaledown_state(
            || Ok(db),
            |_| Err(anyhow!("capacity read denied")),
            |what, error| warnings.push(format!("{what}: {error:#}")),
        );
        assert!(read.is_none());
        assert_eq!(warnings.len(), 2);
        assert!(warnings[1].contains("capacity read denied"));
    }
}
