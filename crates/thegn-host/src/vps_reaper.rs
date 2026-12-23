//! Tag-scoped VPS orphan reaper — the flip side of `vps::registry`'s
//! intent-before-create ledger. A leaked VPS bills forever (no free suspended
//! state), so on a slow cadence we reconcile the provider's live, label-scoped
//! instance list against the ledger:
//!
//! - instances without a readable ledger record are quarantined, even when
//!   labeled with this controller id; labels locate candidates but do not
//!   authorize deletion;
//! - legacy `tg-host`-only orphans are quarantined because their owner is
//!   ambiguous;
//! - ledger record stuck `creating` past `[lifecycle] stale_create_secs` with no live
//!   instance ⇒ drop the record (the POST never landed);
//! - `ready` record whose instance is gone ⇒ drop the record (destroyed
//!   out-of-band — heals the attach bridge's IP cache);
//! - records stamped for another provider account are quarantined and retained;
//! - instance older than the env's `max_lifetime_secs` (when set) ⇒ destroy
//!   (the hard spend ceiling); bake sources also expire at
//!   `BAKE_MAX_AGE_SECS` even when that policy is disabled.
//!
//! Runs from the hydration thread (`tick` self-throttles to
//! `[lifecycle] reaper_interval_secs`) and does all network work on its own spawned thread. A
//! pass is single-flight across processes per provider kind.

use std::path::Path;
use std::time::{Duration, Instant};

use thegn_core::config::Config;
use thegn_core::store::PoolStore;
use thegn_svc::vps::{self, registry};

/// Two 1,800 s bake steps plus 180 s to wait for running, 120 s to power off,
/// and 600 s to snapshot take about 75 minutes. Three hours is more than twice
/// that worst case; a bake source past this age is a leak by construction.
// mechanism: a bake source past this age is a leak by construction, not a policy knob
const BAKE_MAX_AGE_SECS: u64 = 3 * 60 * 60;

/// Reaper tick interval from `[lifecycle] reaper_interval_secs` (floored).
pub(crate) fn tick_interval(cfg: &Config) -> Duration {
    cfg.lifecycle.reaper_interval()
}

/// Throttled entry: schedule one reconcile pass when due. Cheap when not due
/// or when no VPS env is configured; network work runs on its own thread.
pub fn tick(cfg: &Config) {
    // Collect the VPS-kind envs first — a host with none configured must pay
    // nothing here (not even the throttle bookkeeping).
    let envs: Vec<(String, thegn_core::config::EnvProviderConfig)> = cfg
        .env
        .iter()
        .filter(|(_, e)| thegn_core::config::vps_provider_kind(&e.provider.provider))
        .map(|(n, e)| (n.clone(), e.provider.clone()))
        .collect();
    if envs.is_empty() {
        return;
    }
    static GATE: crate::reaper_policy::ReaperGate =
        crate::reaper_policy::ReaperGate::new("vps_reaper");
    let Some(token) = GATE.try_begin(tick_interval(cfg)) else {
        if let Some(elapsed) =
            GATE.stalled_for(Instant::now(), crate::reaper_policy::STALL_WARN_AFTER)
        {
            let minutes = elapsed.as_secs() / 60;
            tracing::warn!(target: "thegn::lifecycle", "vps reaper pass has run for {minutes} min; a provider call may be hung; no new pass starts until it ends");
        }
        return;
    };
    let stale_create_secs = cfg.lifecycle.stale_create_secs();
    if !crate::reaper_policy::spawn_pass(token, "thegn-vps-reap", move || {
        reap(&envs, stale_create_secs);
    }) {
        tracing::warn!(target: "thegn::lifecycle", "vps reaper thread could not start");
    }
}

/// Reconcile each provider kind only when its environment account references
/// and lifetime policy agree. The ledger cannot resolve which env minted it.
fn reap(envs: &[(String, thegn_core::config::EnvProviderConfig)], stale_create_secs: u64) {
    let kinds: std::collections::BTreeSet<&str> =
        envs.iter().map(|(_, pc)| pc.provider.trim()).collect();
    for kind in kinds {
        let mut kept = crate::reaper_policy::KeptReport::default();
        let lease = match crate::reaper_policy::try_reaper_lease(kind) {
            Ok(Some(lease)) => lease,
            Ok(None) => {
                tracing::debug!(target: "thegn::lifecycle", "another thegn process is reconciling {kind}");
                continue;
            }
            Err(reason) => {
                kept.keep(kind, format!(
                    "vps reaper: skipped {kind}: {reason}; no provider or ledger actions attempted"
                ));
                kept.publish(kind);
                continue;
            }
        };
        let _lease = lease;
        if let Err(reason) = crate::reaper_policy::with_unambiguous(
            envs.iter()
                .filter(|(_, pc)| pc.provider.trim() == kind)
                .map(|(_, pc)| pc),
            |pc| reap_unambiguous(pc, &mut kept, stale_create_secs),
        ) {
            kept.keep(kind, format!(
                "vps reaper: quarantined {kind}: {reason}; no provider or ledger actions attempted"
            ));
        }
        kept.publish(kind);
    }
}

/// The reaper's inventory decision: only a `Complete` listing may be used for
/// reaping or absence inference; `Partial` rows are dropped and `Unknown`
/// carries no rows. The `Err` is the exact skip text to record.
fn inventory_gate<T>(kind: &str, inventory: vps::Inventory<T>) -> Result<Vec<T>, String> {
    match inventory {
        vps::Inventory::Complete(rows) => Ok(rows),
        vps::Inventory::Partial { reason, .. } => Err(format!(
            "vps reaper: skipped {kind}: provider inventory partial ({reason}); no provider or ledger actions attempted"
        )),
        vps::Inventory::Unknown(reason) => Err(format!(
            "vps reaper: skipped {kind}: provider inventory unknown ({reason}); no provider or ledger actions attempted"
        )),
        vps::Inventory::UnknownError(error) => Err(format!(
            "vps reaper: skipped {kind}: provider inventory unknown ({error:#}); no provider or ledger actions attempted"
        )),
    }
}

fn reap_unambiguous(
    pc: &thegn_core::config::EnvProviderConfig,
    kept: &mut crate::reaper_policy::KeptReport,
    stale_create_secs: u64,
) {
    let kind = pc.provider.trim();
    // The outer gate permits exactly one account/policy per provider kind.
    // Failed or unavailable inventory must preserve all ownership records.
    let Some(probe) = crate::provider_factory::vps_provider_for(pc, "reaper-probe") else {
        return;
    };
    let ours_account = match probe.account() {
        Ok(account) => account,
        Err(error) => {
            kept.keep(kind, format!(
                "vps reaper: skipped {kind}: provider account unavailable ({error:#}); no provider or ledger actions attempted"
            ));
            return;
        }
    };
    let view = match registry::list_checked() {
        Ok(view) => view,
        Err(error) => {
            kept.keep(kind, format!(
                "vps reaper: skipped {kind}: ledger unreadable ({error:#}); no provider or ledger actions attempted"
            ));
            return;
        }
    };
    let ours_ctl = match vps::controller::controller_id() {
        Ok(id) => id,
        Err(error) => {
            kept.keep(kind, format!(
                "vps reaper: skipped {kind}: controller id unavailable ({error:#}); no provider or ledger actions attempted"
            ));
            return;
        }
    };
    let ours = vps::host_label();
    let inventory = match crate::agent::block_on_provider(|| async {
        Ok(probe.list_detailed_inventory(true).await)
    }) {
        Ok(inventory) => inventory,
        Err(error) => vps::Inventory::Unknown(format!("{error:#}")),
    };
    let instances = match inventory_gate(kind, inventory) {
        Ok(list) => list,
        Err(skip) => {
            kept.keep(kind, skip);
            return;
        }
    };
    let now = thegn_core::util::now();
    let mut live_anywhere = std::collections::HashSet::new();
    for inst in &instances {
        let class = vps::controller::classify_ownership(&inst.labels, &ours_ctl, &ours);
        let state = ledger_state_for(&view, &inst.name);
        if counts_as_live(class, state) {
            live_anywhere.insert(inst.name.clone());
        }
        match owner_admission(class, state) {
            OwnerAdmission::Proceed => {}
            OwnerAdmission::Quarantine(reason) => {
                kept.keep(
                    &inst.name,
                    format!(
                        "vps reaper: quarantined {}: {reason}; no deletion attempted",
                        inst.name
                    ),
                );
                continue;
            }
            OwnerAdmission::Skip => {
                tracing::debug!(
                    target: "thegn::lifecycle",
                    name = %inst.name,
                    "vps reap: skipping resource not owned by this controller"
                );
                continue;
            }
        }
        let record = match state {
            LedgerState::Recorded(record) => Some(record),
            LedgerState::Unreadable => {
                kept.keep(&inst.name, format!(
                    "vps reaper: quarantined {}: ledger record unreadable; reconcile ownership; no deletion attempted",
                    inst.name
                ));
                continue;
            }
            LedgerState::Absent => None,
        };
        if record.is_some_and(|record| !record_account_matches(record, &ours_account)) {
            kept.keep(&inst.name, format!(
                "vps reaper: quarantined {}: the ledger record belongs to another provider account; reconcile ownership; no deletion attempted",
                inst.name
            ));
            continue;
        }
        if record.is_some_and(|record| !recorded_identity_matches(record, kind, &inst.id))
            && registry::is_bake_name(&inst.name)
            && record
                .is_some_and(|record| record.state == "creating" && record.instance_id.is_empty())
        {
            kept.keep(&inst.name, format!(
                "vps reaper: quarantined {}: bake source with an unfinalized ledger record; destroy it with the provider console or `thegn env image-bake` cleanup; no deletion attempted",
                inst.name
            ));
            continue;
        }
        if record.is_some_and(|record| !recorded_identity_matches(record, kind, &inst.id)) {
            kept.keep(&inst.name, format!(
                "vps reaper: quarantined {}: inventory identity differs from the ledger; reconcile ownership; no deletion attempted",
                inst.name
            ));
            continue;
        }
        let decision = thegn_core::time_policy::resource_expiry(
            now,
            inst.created,
            lifetime_for(&inst.name, pc.max_lifetime_secs),
            None,
        );
        if !admit_reap(decision, |reason| {
            kept.keep(&inst.name, format!(
                "vps reaper: quarantined {}: {reason}; no deletion attempted; next pass will retry",
                inst.name
            ));
        }) {
            continue;
        }
        thegn_core::msg::warn(&format!(
            "vps reaper: destroying {} (verified provider age exceeds lifetime/orphan policy)",
            inst.name
        ));
        if let Some(p) = crate::provider_factory::vps_provider_for(pc, &inst.name) {
            // Fence: a concurrent create (another process) may have rewritten
            // this record since the snapshot; never act on a stale view.
            let fresh_unchanged = registry::list_checked()
                .map(|fresh| ledger_unchanged(state, ledger_state_for(&fresh, &inst.name)))
                .unwrap_or(false);
            if !fresh_unchanged {
                kept.keep(&inst.name, format!(
                    "vps reaper: kept {}: the ledger record changed during this pass; next pass will retry; no deletion attempted",
                    inst.name
                ));
                continue;
            }
            if let Err(error) = crate::remote_enqueue_auth::revoke_for_sandbox(pc, &inst.name, None)
            {
                kept.keep(&inst.name, format!(
                    "vps reaper: refusing to destroy {} because route-to-host credential revocation failed: {error:#}",
                    inst.name
                ));
                continue;
            }
            use thegn_svc::provider::RemoteProvider;
            match crate::agent::block_on_provider(|| async { p.destroy(&inst.name).await }) {
                // destroy() clears the ledger + known_hosts; also drop any
                // pool row so the warm pool refills. best-effort: the DB is
                // a cache and the next reconcile re-observes.
                Ok(()) => {
                    live_anywhere.remove(&inst.name);
                    if let Ok(db) = thegn_core::db::Db::open() {
                        let _ = db.delete_pool_spare(&inst.name); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
                    }
                }
                Err(e) => kept.keep(
                    &inst.name,
                    format!(
                        "vps reaper: destroy {} failed: {e}; will retry next pass",
                        inst.name
                    ),
                ),
            }
        }
    }
    // Only this successfully reconciled kind can retire absent ledger rows.
    let records = cleanup_candidates(view.records, kind, &ours_account);
    let records = match registry::list_checked() {
        Ok(fresh) => fenced_cleanup(records, &fresh),
        Err(error) => {
            tracing::debug!(
                target: "thegn::lifecycle",
                error = %format!("{error:#}"),
                "vps reap: ledger unreadable before cleanup; retiring nothing this pass"
            );
            Vec::new()
        }
    };
    cleanup_ledger(&records, &live_anywhere, kept, stale_create_secs);
}

/// True only when the ledger entry is provably the same record (or still
/// absent) between two reads. `VpsRecord` equality covers every field a
/// create or finalize rewrites. An unreadable entry on either side is false.
fn ledger_unchanged(before: LedgerState<'_>, after: LedgerState<'_>) -> bool {
    match (before, after) {
        (LedgerState::Absent, LedgerState::Absent) => true,
        (LedgerState::Recorded(a), LedgerState::Recorded(b)) => a == b,
        _ => false,
    }
}

/// Keep only snapshot records whose fresh ledger state is unchanged; a changed
/// record is skipped this pass (neither retired nor reported).
fn fenced_cleanup(
    snapshot: Vec<registry::VpsRecord>,
    fresh: &registry::LedgerView,
) -> Vec<registry::VpsRecord> {
    snapshot
        .into_iter()
        .filter(|record| {
            let unchanged = ledger_unchanged(
                LedgerState::Recorded(record),
                ledger_state_for(fresh, &record.name),
            );
            if !unchanged {
                tracing::debug!(
                    target: "thegn::lifecycle",
                    name = %record.name,
                    "vps reap: ledger record changed during the pass; not retiring"
                );
            }
            unchanged
        })
        .collect()
}

pub(crate) fn record_account_matches(record: &registry::VpsRecord, ours: &str) -> bool {
    !record.account.is_empty() && !ours.is_empty() && record.account == ours
}

fn cleanup_candidates(
    records: Vec<registry::VpsRecord>,
    kind: &str,
    ours: &str,
) -> Vec<registry::VpsRecord> {
    records
        .into_iter()
        .filter(|record| record.provider == kind && record_account_matches(record, ours))
        .collect()
}

#[derive(Clone, Copy)]
enum LedgerState<'a> {
    Recorded(&'a registry::VpsRecord),
    Unreadable,
    Absent,
}

#[derive(Debug, PartialEq, Eq)]
enum OwnerAdmission {
    Proceed,
    Quarantine(&'static str),
    Skip,
}

fn owner_admission(class: vps::controller::Ownership, state: LedgerState<'_>) -> OwnerAdmission {
    use vps::controller::Ownership::{Foreign, LegacyHost, Ours, Unlabelled};
    match (class, state) {
        (Ours, LedgerState::Recorded(_)) => OwnerAdmission::Proceed,
        (Ours, LedgerState::Absent | LedgerState::Unreadable) => OwnerAdmission::Quarantine(
            "controller label has no readable ledger record; ownership is unproven",
        ),
        (LegacyHost, _) => OwnerAdmission::Quarantine(
            "legacy tg-host label has no controller generation; ownership is ambiguous",
        ),
        (Foreign | Unlabelled, LedgerState::Absent) => OwnerAdmission::Skip,
        (Foreign | Unlabelled, LedgerState::Recorded(_) | LedgerState::Unreadable) => {
            OwnerAdmission::Quarantine(
                "a ledger record names an instance another controller labels",
            )
        }
    }
}

fn counts_as_live(class: vps::controller::Ownership, state: LedgerState<'_>) -> bool {
    matches!(
        class,
        vps::controller::Ownership::Ours | vps::controller::Ownership::LegacyHost
    ) || !matches!(state, LedgerState::Absent)
}

fn lifetime_for(name: &str, configured: u64) -> u64 {
    if registry::is_bake_name(name) {
        match configured {
            0 => BAKE_MAX_AGE_SECS,
            _ => configured.min(BAKE_MAX_AGE_SECS),
        }
    } else {
        configured
    }
}

fn ledger_state_for<'a>(view: &'a registry::LedgerView, name: &str) -> LedgerState<'a> {
    if let Some(record) = view.records.iter().find(|record| record.name == name) {
        LedgerState::Recorded(record)
    } else if view.unreadable.iter().any(|unreadable| unreadable == name) {
        LedgerState::Unreadable
    } else {
        LedgerState::Absent
    }
}

/// A staged intent is not an observed provider identity. It may participate in
/// no-live-instance cleanup, but cannot authorize deletion of a named resource.
fn recorded_identity_matches(record: &registry::VpsRecord, kind: &str, id: &str) -> bool {
    record.provider == kind && !record.instance_id.is_empty() && record.instance_id == id
}

/// The sole time-policy admission gate before any VPS lifecycle action.
fn admit_reap(
    decision: thegn_core::time_policy::ResourceExpiry,
    report: impl FnOnce(&str),
) -> bool {
    match decision {
        thegn_core::time_policy::ResourceExpiry::Expired => true,
        thegn_core::time_policy::ResourceExpiry::Keep => false,
        thegn_core::time_policy::ResourceExpiry::Quarantine(reason) => {
            report(reason);
            false
        }
    }
}

/// Pure decision: should this ledger record be dropped, given the union of
/// names seen live across ALL accounts we reconciled this pass? A record with a
/// live instance anywhere is kept (its VPS may belong to a sibling account of
/// the same kind); otherwise stale `creating` or any `ready` record is dropped.
fn should_drop_record(
    rec: &registry::VpsRecord,
    live: &std::collections::HashSet<String>,
    now: i64,
    stale_create_secs: u64,
) -> bool {
    if live.contains(&rec.name) {
        return false;
    }
    let stale_creating = rec.state == "creating"
        && thegn_core::time_policy::age_seconds(now, rec.created_at)
            .is_some_and(|age| age >= stale_create_secs);
    let gone_ready = rec.state == "ready";
    stale_creating || gone_ready
}

/// Drop ledger records with no live instance ANYWHERE (across all accounts of
/// the same kind): stale `creating` (the POST never landed) or a `ready` record
/// whose instance is gone out-of-band.
fn cleanup_ledger(
    records: &[registry::VpsRecord],
    live: &std::collections::HashSet<String>,
    kept: &mut crate::reaper_policy::KeptReport,
    stale_create_secs: u64,
) {
    let now = thegn_core::util::now();
    for rec in records {
        if rec.state == "creating"
            && thegn_core::time_policy::age_seconds(now, rec.created_at).is_none()
        {
            kept.keep(&rec.name, format!(
                "vps reaper: quarantined ledger {}: invalid/future intent time; reconcile inventory; record retained",
                rec.name
            ));
        }
        if !should_drop_record(rec, live, now, stale_create_secs) {
            continue;
        }
        tracing::debug!(
            target: "thegn::lifecycle",
            name = %rec.name, state = %rec.state,
            "vps reap: dropping ledger record with no live instance"
        );
        match retire_record_at(&registry::dir(), rec) {
            Ok(true) => {
                if let Ok(db) = thegn_core::db::Db::open() {
                    // best-effort: phantom pool rows must not linger either.
                    let _ = db.delete_pool_spare(&rec.name);
                }
            }
            Ok(false) => tracing::debug!(
                target: "thegn::lifecycle",
                name = %rec.name,
                "vps reap: ledger record changed before locked retirement; retaining new record"
            ),
            Err(error) => kept.keep(
                &rec.name,
                format!(
                    "vps reaper: could not retire ledger {}: {error:#}",
                    rec.name
                ),
            ),
        }
    }
}

fn retire_record_at(directory: &Path, expected: &registry::VpsRecord) -> anyhow::Result<bool> {
    registry::remove_locked_at(directory, &expected.name, |current| Ok(current == expected))
}

#[cfg(test)]
mod tests {
    use super::*;

    const STALE: u64 = 600;

    #[test]
    fn inventory_gate_complete_returns_rows() {
        let rows = inventory_gate("hetzner", vps::Inventory::Complete(vec![1, 2])).unwrap();
        assert_eq!(rows, vec![1, 2]);
    }

    #[test]
    fn inventory_gate_partial_skips_and_drops_rows() {
        let err = inventory_gate(
            "hetzner",
            vps::Inventory::Partial {
                rows: vec![1, 2],
                reason: vps::PartialReason::PageCap,
            },
        )
        .unwrap_err();
        assert!(
            err.starts_with("vps reaper: skipped hetzner: provider inventory partial (page cap);")
        );
        assert!(err.ends_with("no provider or ledger actions attempted"));
    }

    #[test]
    fn inventory_gate_unknown_skips_with_reason() {
        let err = inventory_gate::<u8>(
            "digitalocean",
            vps::Inventory::Unknown("fetch failed".into()),
        )
        .unwrap_err();
        assert!(err.starts_with(
            "vps reaper: skipped digitalocean: provider inventory unknown (fetch failed);"
        ));
    }

    #[test]
    fn staged_or_mismatched_record_never_admits_resource_deletion() {
        let mut record = rec("sandbox", "creating", 1);
        for (provider, id) in [
            ("hetzner", ""),
            ("hetzner", "other"),
            ("digitalocean", "id"),
        ] {
            record.provider = provider.into();
            record.instance_id = id.into();
            let mut deletes = 0;
            if recorded_identity_matches(&record, "hetzner", "id") {
                deletes += 1;
            }
            assert_eq!(deletes, 0);
        }
        record.provider = "hetzner".into();
        record.instance_id = "id".into();
        assert!(recorded_identity_matches(&record, "hetzner", "id"));
    }

    #[test]
    fn ownership_admission_matrix() {
        use vps::controller::Ownership::{Foreign, LegacyHost, Ours, Unlabelled};

        let record = rec("resource", "ready", 1);
        let absent = LedgerState::Absent;
        let unreadable = LedgerState::Unreadable;
        let recorded = LedgerState::Recorded(&record);

        assert_eq!(owner_admission(Ours, recorded), OwnerAdmission::Proceed);
        assert_eq!(
            owner_admission(Ours, unreadable),
            OwnerAdmission::Quarantine(
                "controller label has no readable ledger record; ownership is unproven"
            )
        );
        assert_eq!(
            owner_admission(Ours, absent),
            OwnerAdmission::Quarantine(
                "controller label has no readable ledger record; ownership is unproven"
            )
        );
        assert!(counts_as_live(Ours, recorded));
        assert!(counts_as_live(Ours, unreadable));
        assert!(counts_as_live(Ours, absent));

        let legacy_quarantine = OwnerAdmission::Quarantine(
            "legacy tg-host label has no controller generation; ownership is ambiguous",
        );
        assert_eq!(owner_admission(LegacyHost, recorded), legacy_quarantine);
        assert_eq!(owner_admission(LegacyHost, unreadable), legacy_quarantine);
        assert_eq!(owner_admission(LegacyHost, absent), legacy_quarantine);
        assert!(counts_as_live(LegacyHost, recorded));
        assert!(counts_as_live(LegacyHost, unreadable));
        assert!(counts_as_live(LegacyHost, absent));

        assert_eq!(
            owner_admission(Foreign, recorded),
            OwnerAdmission::Quarantine(
                "a ledger record names an instance another controller labels"
            )
        );
        assert_eq!(
            owner_admission(Foreign, unreadable),
            OwnerAdmission::Quarantine(
                "a ledger record names an instance another controller labels"
            )
        );
        assert_eq!(owner_admission(Foreign, absent), OwnerAdmission::Skip);
        assert!(counts_as_live(Foreign, recorded));
        assert!(counts_as_live(Foreign, unreadable));
        assert!(!counts_as_live(Foreign, absent));

        assert_eq!(
            owner_admission(Unlabelled, recorded),
            OwnerAdmission::Quarantine(
                "a ledger record names an instance another controller labels"
            )
        );
        assert_eq!(
            owner_admission(Unlabelled, unreadable),
            OwnerAdmission::Quarantine(
                "a ledger record names an instance another controller labels"
            )
        );
        assert_eq!(owner_admission(Unlabelled, absent), OwnerAdmission::Skip);
        assert!(counts_as_live(Unlabelled, recorded));
        assert!(counts_as_live(Unlabelled, unreadable));
        assert!(!counts_as_live(Unlabelled, absent));
    }

    #[test]
    fn legacy_label_is_quarantined_even_with_a_ledger_record() {
        let record = rec("resource", "ready", 1);
        for state in [
            LedgerState::Absent,
            LedgerState::Unreadable,
            LedgerState::Recorded(&record),
        ] {
            match owner_admission(vps::controller::Ownership::LegacyHost, state) {
                OwnerAdmission::Quarantine(reason) => {
                    assert!(reason.contains("controller generation"))
                }
                other => panic!("expected legacy ownership quarantine, got {other:?}"),
            }
        }
    }

    #[test]
    fn current_controller_label_without_readable_ledger_is_quarantined() {
        let record = rec("resource", "ready", 1);
        for state in [LedgerState::Absent, LedgerState::Unreadable] {
            match owner_admission(vps::controller::Ownership::Ours, state) {
                OwnerAdmission::Quarantine(reason) => {
                    assert!(reason.contains("ledger record"))
                }
                other => panic!("expected missing-ledger quarantine, got {other:?}"),
            }
        }
        assert_eq!(
            owner_admission(
                vps::controller::Ownership::Ours,
                LedgerState::Recorded(&record)
            ),
            OwnerAdmission::Proceed
        );
    }

    #[test]
    fn bake_lifetime_is_capped_even_when_lifetime_policy_is_off() {
        let bake = "tg-bake-00010203fafbfeff";
        assert_eq!(lifetime_for(bake, 0), BAKE_MAX_AGE_SECS);
        assert_eq!(lifetime_for(bake, 600), 600);
        assert_eq!(lifetime_for(bake, 99_999_999), BAKE_MAX_AGE_SECS);
        assert_eq!(lifetime_for("tg-dev-1", 0), 0);

        let now = 2_000_000_000;
        assert_eq!(
            thegn_core::time_policy::resource_expiry(
                now,
                Some(now - BAKE_MAX_AGE_SECS as i64 - 1),
                lifetime_for(bake, 0),
                None,
            ),
            thegn_core::time_policy::ResourceExpiry::Expired
        );
        assert_eq!(
            thegn_core::time_policy::resource_expiry(
                now,
                Some(now - BAKE_MAX_AGE_SECS as i64 + 60),
                lifetime_for(bake, 0),
                None,
            ),
            thegn_core::time_policy::ResourceExpiry::Keep
        );
    }

    #[test]
    fn unknown_or_hostile_time_is_observable_and_never_admitted() {
        for (created, lifetime) in [
            (None, 60),
            (Some(0), 60),
            (Some(i64::MIN), 60),
            (Some(101), 1),
            (Some(1), u64::MAX),
        ] {
            let mut notices = 0;
            let mut destroys = 0;
            let decision =
                thegn_core::time_policy::resource_expiry(100, created, lifetime, Some(60));
            if admit_reap(decision, |_| notices += 1) {
                destroys += 1;
            }
            assert_eq!((notices, destroys), (1, 0));
        }
    }

    fn rec(name: &str, state: &str, created_at: i64) -> registry::VpsRecord {
        registry::VpsRecord {
            name: name.into(),
            provider: "hetzner".into(),
            state: state.into(),
            instance_id: String::new(),
            ip: String::new(),
            created_at,
            intent_id: None,
            owner: String::new(),
            account: String::new(),
            worktree: String::new(),
        }
    }

    #[test]
    fn ledger_unchanged_matrix() {
        let a = rec("n", "creating", 1);
        let mut ready = a.clone();
        ready.state = "ready".into();
        let mut id = a.clone();
        id.instance_id = "other".into();
        let mut created = a.clone();
        created.created_at = 2;
        let mut account = a.clone();
        account.account = "acct".into();
        use LedgerState::{Absent, Recorded, Unreadable};
        assert!(ledger_unchanged(Absent, Absent));
        assert!(!ledger_unchanged(Absent, Recorded(&a)));
        assert!(!ledger_unchanged(Recorded(&a), Absent));
        assert!(ledger_unchanged(Recorded(&a), Recorded(&a.clone())));
        for changed in [&ready, &id, &created, &account] {
            assert!(!ledger_unchanged(Recorded(&a), Recorded(changed)));
        }
        assert!(!ledger_unchanged(Unreadable, Unreadable));
        assert!(!ledger_unchanged(Unreadable, Absent));
        assert!(!ledger_unchanged(Recorded(&a), Unreadable));
    }

    #[test]
    fn fenced_cleanup_skips_changed_records_only() {
        let stale = rec("stale", "ready", 1);
        let swapped = rec("swapped", "ready", 1);
        let mut now_new = swapped.clone();
        now_new.instance_id = "new-id".into();
        let fresh = registry::LedgerView {
            records: vec![stale.clone(), now_new],
            unreadable: vec![],
        };
        let kept = fenced_cleanup(vec![stale.clone(), swapped], &fresh);
        assert_eq!(kept, vec![stale]);
        let gone = registry::LedgerView {
            records: vec![],
            unreadable: vec![],
        };
        assert!(fenced_cleanup(vec![rec("x", "ready", 1)], &gone).is_empty());
    }

    #[test]
    fn locked_retirement_keeps_a_replacement_record() {
        let dir = tempfile::tempdir().unwrap();
        let stale = rec("replace-during-cleanup", "ready", 1);
        let mut replacement = stale.clone();
        replacement.instance_id = "replacement-id".into();
        registry::write_at(dir.path(), &replacement).unwrap();

        assert!(!retire_record_at(dir.path(), &stale).unwrap());
        assert_eq!(
            registry::read_checked_at(dir.path(), &stale.name)
                .unwrap()
                .as_ref(),
            Some(&replacement)
        );
    }

    #[test]
    fn checked_ledger_unreadable_record_is_never_an_orphan() {
        let record = rec("recorded", "ready", 1);
        let view = registry::LedgerView {
            records: vec![record],
            unreadable: vec!["broken".into()],
        };
        assert!(matches!(
            ledger_state_for(&view, "broken"),
            LedgerState::Unreadable
        ));
        assert!(matches!(
            ledger_state_for(&view, "recorded"),
            LedgerState::Recorded(_)
        ));
        assert!(matches!(
            ledger_state_for(&view, "missing"),
            LedgerState::Absent
        ));
    }

    #[test]
    fn ready_record_of_a_sibling_account_is_kept() {
        // Two hetzner accounts (personal + work). Account 1's list has none of
        // account 2's instances, but `live` is the UNION across both accounts,
        // so account 2's still-live `ready` VPS is NOT dropped from the ledger.
        let now = 2_000_000_000;
        let mut live = std::collections::HashSet::new();
        live.insert("tg-work-live".to_string()); // seen live under account 2
        let r = rec("tg-work-live", "ready", now - 10_000);
        assert!(
            !should_drop_record(&r, &live, now, STALE),
            "a live sibling-account VPS must never be reaped from the ledger"
        );
    }

    #[test]
    fn account_mismatch_record_is_kept_and_never_matches() {
        let mut record = rec("resource", "ready", 1);
        record.account = "acct1-ours".into();
        assert!(record_account_matches(&record, "acct1-ours"));
        assert!(!record_account_matches(&record, "acct1-other"));
        record.account.clear();
        assert!(!record_account_matches(&record, "acct1-other"));
    }

    #[test]
    fn account_cleanup_keeps_other_account_records() {
        let mut other = rec("other", "ready", 1);
        other.account = "acct1-other".into();
        let mut same = rec("same", "ready", 1);
        same.account = "acct1-ours".into();
        let legacy = rec("legacy", "ready", 1);
        let selected = cleanup_candidates(vec![other, legacy, same], "hetzner", "acct1-ours");

        assert_eq!(
            selected
                .iter()
                .map(|record| record.name.as_str())
                .collect::<Vec<_>>(),
            // THE-524: legacy records without an account stay out of cleanup.
            vec!["same"]
        );
    }

    #[test]
    fn stale_creating_flips_at_the_configured_threshold() {
        let now = 2_000_000_000;
        let live = std::collections::HashSet::new();
        let stale = 900;
        assert!(!should_drop_record(
            &rec("a", "creating", now - 899),
            &live,
            now,
            stale
        ));
        assert!(should_drop_record(
            &rec("b", "creating", now - 901),
            &live,
            now,
            stale
        ));
    }

    #[test]
    fn gone_ready_and_stale_creating_are_dropped() {
        let now = 2_000_000_000;
        let live = std::collections::HashSet::new(); // nothing live anywhere
        // ready but gone out-of-band ⇒ drop.
        assert!(should_drop_record(
            &rec("gone", "ready", now - 10_000),
            &live,
            now,
            STALE
        ));
        // creating older than the stale threshold ⇒ drop.
        assert!(should_drop_record(
            &rec("stuck", "creating", now - STALE as i64 - 1),
            &live,
            now,
            STALE
        ));
        // creating but still fresh ⇒ keep (create may be in flight).
        assert!(!should_drop_record(
            &rec("fresh", "creating", now - 1),
            &live,
            now,
            STALE
        ));
    }
}
