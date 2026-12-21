//! Persisted compute-spend state (schema **v36**): `compute_budgets` (the
//! placement ledger's caps + monthly windows + kill-switch — the proxy
//! budget row minus tokens) and `compute_meters` (watermark accrual rows).
//! Sibling `impl Db` block; `db.rs` carries only the version bump + call.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

use crate::db::Db;
use crate::store::{ComputeBudgetRow, ComputeLedgerStore, ComputeMeterRow};

/// A monthly window (the proxy ledger's period semantics).
const MONTH_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// v36: the compute spend ledger. Purely additive.
pub(crate) fn migrate_v36(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        BEGIN;
        CREATE TABLE IF NOT EXISTS compute_budgets (
          scope      TEXT PRIMARY KEY,
          period     TEXT NOT NULL DEFAULT 'monthly',
          spent_cost REAL NOT NULL DEFAULT 0,
          limit_cost REAL,
          reset_ms   INTEGER NOT NULL DEFAULT 0,
          killed     INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS compute_meters (
          resource        TEXT PRIMARY KEY,
          provider        TEXT NOT NULL DEFAULT '',
          category        TEXT NOT NULL DEFAULT 'fixed',
          rate_hourly     REAL NOT NULL DEFAULT 0,
          scope           TEXT NOT NULL DEFAULT '',
          zone            TEXT NOT NULL DEFAULT '',
          started_at_ms   INTEGER NOT NULL,
          last_accrued_ms INTEGER NOT NULL,
          stopped_at_ms   INTEGER
        );
        COMMIT;
        "#,
    )?;
    Ok(())
}

fn budget_from(r: &rusqlite::Row<'_>) -> rusqlite::Result<ComputeBudgetRow> {
    Ok(ComputeBudgetRow {
        scope: r.get(0)?,
        period: r.get(1)?,
        spent_cost: r.get(2)?,
        limit_cost: r.get(3)?,
        reset_ms: r.get(4)?,
        killed: r.get::<_, i64>(5)? != 0,
    })
}

fn meter_from(r: &rusqlite::Row<'_>) -> rusqlite::Result<ComputeMeterRow> {
    Ok(ComputeMeterRow {
        resource: r.get(0)?,
        provider: r.get(1)?,
        category: r.get(2)?,
        rate_hourly: r.get(3)?,
        scope: r.get(4)?,
        zone: r.get(5)?,
        started_at_ms: r.get(6)?,
        last_accrued_ms: r.get(7)?,
        stopped_at_ms: r.get(8)?,
    })
}

const METER_COLS: &str = "resource, provider, category, rate_hourly, scope, zone, \
                          started_at_ms, last_accrued_ms, stopped_at_ms";

/// The compute budget verdict for a PAID lane (autoscale create, spillover).
/// Packing onto already-paid hosts is never gated — a cap breach stops new
/// spend, not service. The Downgrade analog is deferral: compute cannot swap
/// a cheaper machine mid-spawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComputeVerdict {
    Allow,
    /// Kill-switch or cap breach with `on_exhaustion` ∈ {reject, error}.
    Refuse(String),
    /// Cap breach or unreadable ledger with `on_exhaustion = queue`.
    Queue(String),
}

/// Walk `global` (+ the zone scope when any): kill-switch always refuses; a
/// spent ≥ limit breach defers or refuses per `queue_on_breach`. A ledger
/// read error is treated like a breach (fail closed).
pub fn check_compute_budget<S: ComputeLedgerStore>(
    db: &S,
    zone: Option<&str>,
    queue_on_breach: bool,
) -> ComputeVerdict {
    check_compute_budget_at(db, zone, queue_on_breach, crate::util::now_ms())
}

/// Spend recorded in a window
/// whose `reset_ms` has already elapsed belongs to the previous period and
/// does not count: the stored total rolls on the next charge, and a cap breach
/// stops the paid lanes that would make that charge.
fn check_compute_budget_at<S: ComputeLedgerStore>(
    db: &S,
    zone: Option<&str>,
    queue_on_breach: bool,
    now_ms: i64,
) -> ComputeVerdict {
    let mut scopes = vec!["global".to_string()];
    if let Some(z) = zone.filter(|z| !z.is_empty()) {
        scopes.push(format!("zone:{z}"));
    }
    for scope in scopes {
        // Fail closed: an unreadable ledger (SQLITE_BUSY past the timeout, a
        // missing/corrupt table) must stop new spend, never read as "no
        // budget row" and wave a killed or cap-breached scope through.
        let read = db
            .recover_compute_budget_window(&scope, now_ms)
            .and_then(|()| db.compute_budget(&scope));
        let b = match read {
            Ok(Some(b)) => b,
            Ok(None) => continue,
            Err(e) => {
                let why = format!("compute ledger unreadable ({scope}): {e:#}");
                return if queue_on_breach {
                    ComputeVerdict::Queue(why)
                } else {
                    ComputeVerdict::Refuse(why)
                };
            }
        };
        if b.killed {
            return ComputeVerdict::Refuse(format!("compute kill-switch on ({scope})"));
        }
        if let Some(limit) = b.limit_cost
            && limit > 0.0
            && current_compute_spend(&b, now_ms) >= limit
        {
            let why = format!(
                "compute cap reached ({scope}: {:.2}/{:.2} USD)",
                b.spent_cost, limit
            );
            return if queue_on_breach {
                ComputeVerdict::Queue(why)
            } else {
                ComputeVerdict::Refuse(why)
            };
        }
    }
    ComputeVerdict::Allow
}

/// Return spend in the current window, treating an elapsed reset as the start
/// of a fresh window before the next charge updates the stored row.
pub fn current_compute_spend(budget: &ComputeBudgetRow, now_ms: i64) -> f64 {
    if budget.reset_ms > 0 && now_ms >= budget.reset_ms {
        0.0
    } else {
        budget.spent_cost
    }
}

/// Pure watermark math (also the unit-test surface): cost of the slice from
/// `last_ms` to `now_ms` at `rate_hourly`, clamped ≥ 0 (clock skew reads 0).
pub fn accrue_cost(rate_hourly: f64, last_ms: i64, now_ms: i64) -> f64 {
    if now_ms <= last_ms || !rate_hourly.is_finite() || rate_hourly <= 0.0 {
        return 0.0;
    }
    // Widen before subtracting: a provider-reported creation time far in the
    // past would overflow `i64` (a debug panic, a negative cost in release).
    let elapsed_ms = (i128::from(now_ms) - i128::from(last_ms)) as f64;
    rate_hourly * (elapsed_ms / 3_600_000.0)
}

impl Db {
    /// Accrue-or-stop shared body; `stop` also stamps `stopped_at_ms`.
    ///
    /// The watermark advance and the (triple) spend attribution run in ONE
    /// transaction: this ledger is the primary spend-tracking path behind
    /// [`check_compute_budget`]'s cap enforcement — nothing re-derives it — so a
    /// failed attribution (SQLITE_BUSY past the 5s timeout under cross-process
    /// contention, disk full) must NOT leave the watermark advanced with the
    /// slice's cost silently dropped. On any error the whole transaction rolls
    /// back, so the next tick re-accrues the same slice instead of losing it.
    fn meter_advance(&self, resource: &str, now_ms: i64, stop: bool) -> Result<f64> {
        self.transaction(|db| {
            let m = db
                .conn()
                .query_row(
                    &format!("SELECT {METER_COLS} FROM compute_meters WHERE resource=?1"),
                    params![resource],
                    meter_from,
                )
                .optional()?;
            let Some(m) = m else { return Ok(0.0) };
            if m.stopped_at_ms.is_some() {
                return Ok(0.0); // already final — idempotent
            }
            let cost = accrue_cost(m.rate_hourly, m.last_accrued_ms, now_ms);
            let wm = now_ms.max(m.last_accrued_ms);
            if stop {
                db.conn().execute(
                    "UPDATE compute_meters SET last_accrued_ms=?2, stopped_at_ms=?2
                      WHERE resource=?1",
                    params![resource, wm],
                )?;
            } else {
                db.conn().execute(
                    "UPDATE compute_meters SET last_accrued_ms=?2 WHERE resource=?1",
                    params![resource, wm],
                )?;
            }
            if cost > 0.0 {
                // Triple attribution: scope, zone (when any), global. `?`, not
                // `let _ =` — a failed charge rolls the watermark back so the
                // slice is re-accrued next tick, never lost.
                db.add_compute_spend(&m.scope, cost, now_ms)?;
                if !m.zone.is_empty() {
                    db.add_compute_spend(&format!("zone:{}", m.zone), cost, now_ms)?;
                }
                if m.scope != "global" {
                    db.add_compute_spend("global", cost, now_ms)?;
                }
            }
            Ok(cost)
        })
    }
}

impl ComputeLedgerStore for Db {
    fn compute_budget(&self, scope: &str) -> Result<Option<ComputeBudgetRow>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT scope, period, spent_cost, limit_cost, reset_ms, killed
                   FROM compute_budgets WHERE scope=?1",
                params![scope],
                budget_from,
            )
            .optional()?)
    }

    fn capped_zone_compute_budget_scopes(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn().prepare(
            "SELECT scope FROM compute_budgets
             WHERE substr(scope, 1, 5) = 'zone:' AND limit_cost IS NOT NULL
             ORDER BY scope",
        )?;
        let scopes = stmt
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        Ok(scopes)
    }

    fn recover_compute_budget_window(&self, scope: &str, now_ms: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE compute_budgets SET reset_ms=?2
             WHERE scope=?1 AND reset_ms<=0 AND spent_cost>0",
            params![scope, now_ms.saturating_add(MONTH_MS)],
        )?;
        Ok(())
    }

    fn set_compute_budget_limits(
        &self,
        scope: &str,
        period: &str,
        limit_cost: Option<f64>,
        reset_ms: i64,
    ) -> Result<()> {
        self.conn().execute(
            "INSERT INTO compute_budgets (scope, period, limit_cost, reset_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(scope) DO UPDATE SET
               period = excluded.period,
               limit_cost = excluded.limit_cost",
            params![scope, period, limit_cost, reset_ms],
        )?;
        Ok(())
    }

    fn set_compute_kill_switch(&self, scope: &str, killed: bool) -> Result<()> {
        self.conn().execute(
            "INSERT INTO compute_budgets (scope, killed) VALUES (?1, ?2)
             ON CONFLICT(scope) DO UPDATE SET killed = excluded.killed",
            params![scope, killed as i64],
        )?;
        Ok(())
    }

    fn add_compute_spend(&self, scope: &str, cost: f64, now_ms: i64) -> Result<(f64, bool)> {
        // Window roll: elapsed reset ⇒ spend restarts at this charge. A row
        // with no window yet (`reset_ms <= 0`: created by a cap or kill-switch
        // write before any spend) anchors one at this charge, keeping its
        // spend — otherwise its "monthly" cap would never roll.
        self.conn().execute(
            "INSERT INTO compute_budgets (scope, spent_cost, reset_ms)
             VALUES (?1, ?2, ?3 + ?4)
             ON CONFLICT(scope) DO UPDATE SET
               spent_cost = CASE WHEN compute_budgets.reset_ms > 0
                                  AND ?3 >= compute_budgets.reset_ms
                             THEN excluded.spent_cost
                             ELSE compute_budgets.spent_cost + excluded.spent_cost END,
               reset_ms = CASE WHEN compute_budgets.reset_ms <= 0
                                 OR ?3 >= compute_budgets.reset_ms
                           THEN ?3 + ?4
                           ELSE compute_budgets.reset_ms END",
            params![scope, cost, now_ms, MONTH_MS],
        )?;
        let row = self.compute_budget(scope)?.unwrap_or(ComputeBudgetRow {
            scope: scope.into(),
            period: "monthly".into(),
            spent_cost: cost,
            limit_cost: None,
            reset_ms: 0,
            killed: false,
        });
        Ok((row.spent_cost, row.killed))
    }

    fn start_compute_meter(&self, m: &ComputeMeterRow) -> Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO compute_meters
               (resource, provider, category, rate_hourly, scope, zone,
                started_at_ms, last_accrued_ms, stopped_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL)",
            params![
                m.resource,
                m.provider,
                m.category,
                m.rate_hourly,
                m.scope,
                m.zone,
                m.started_at_ms,
                m.last_accrued_ms,
            ],
        )?;
        Ok(())
    }

    fn admit_managed_host_meter(&self, m: &ComputeMeterRow, max_hosts: u32) -> Result<bool> {
        self.transaction_immediate(|db| {
            let occupied: i64 = db.conn().query_row(
                "SELECT
                   (SELECT COUNT(*) FROM host_capacity WHERE ownership='managed') +
                   (SELECT COUNT(*) FROM compute_meters AS meter
                     WHERE meter.category='fixed' AND meter.stopped_at_ms IS NULL
                       AND NOT EXISTS (
                         SELECT 1 FROM host_capacity AS capacity
                          WHERE capacity.host_id=('host:' || meter.resource)
                            AND capacity.ownership='managed'
                       ))",
                [],
                |row| row.get(0),
            )?;
            if occupied >= i64::from(max_hosts) {
                return Ok(false);
            }
            let inserted = db.conn().execute(
                "INSERT OR IGNORE INTO compute_meters
                   (resource, provider, category, rate_hourly, scope, zone,
                    started_at_ms, last_accrued_ms, stopped_at_ms)
                 VALUES (?1, ?2, 'fixed', ?3, ?4, ?5, ?6, ?7, NULL)",
                params![
                    m.resource,
                    m.provider,
                    m.rate_hourly,
                    m.scope,
                    m.zone,
                    m.started_at_ms,
                    m.last_accrued_ms,
                ],
            )?;
            Ok(inserted == 1)
        })
    }

    fn live_compute_meters(&self) -> Result<Vec<ComputeMeterRow>> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {METER_COLS} FROM compute_meters WHERE stopped_at_ms IS NULL"
        ))?;
        let rows = stmt.query_map([], meter_from)?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    fn accrue_compute_meter(&self, resource: &str, now_ms: i64) -> Result<f64> {
        self.meter_advance(resource, now_ms, false)
    }

    fn stop_compute_meter(&self, resource: &str, now_ms: i64) -> Result<f64> {
        self.meter_advance(resource, now_ms, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Db {
        Db::open_memory().unwrap()
    }

    #[test]
    fn accrue_cost_math() {
        assert_eq!(accrue_cost(1.0, 0, 3_600_000), 1.0);
        assert_eq!(accrue_cost(2.0, 0, 1_800_000), 1.0);
        assert_eq!(accrue_cost(1.0, 5, 5), 0.0, "zero elapsed");
        assert_eq!(accrue_cost(1.0, 10, 5), 0.0, "clock skew reads 0");
        assert_eq!(accrue_cost(0.0, 0, 999), 0.0);
        assert_eq!(accrue_cost(f64::NAN, 0, 999), 0.0);
    }

    #[test]
    fn limits_never_clobber_spend_and_kill_switch_round_trips() {
        let db = db();
        db.add_compute_spend("global", 5.0, 1000).unwrap();
        db.set_compute_budget_limits("global", "monthly", Some(50.0), 0)
            .unwrap();
        let b = db.compute_budget("global").unwrap().unwrap();
        assert_eq!(b.spent_cost, 5.0, "spend preserved");
        assert_eq!(b.limit_cost, Some(50.0));
        db.set_compute_kill_switch("global", true).unwrap();
        assert!(db.compute_budget("global").unwrap().unwrap().killed);
        db.set_compute_kill_switch("global", false).unwrap();
        assert!(!db.compute_budget("global").unwrap().unwrap().killed);
    }

    #[test]
    fn window_rolls_after_reset() {
        let db = db();
        let (s, _) = db.add_compute_spend("global", 3.0, 1_000).unwrap();
        assert_eq!(s, 3.0);
        let (s, _) = db.add_compute_spend("global", 2.0, 2_000).unwrap();
        assert_eq!(s, 5.0);
        // Jump past the window: spend restarts at the new charge.
        let reset = db.compute_budget("global").unwrap().unwrap().reset_ms;
        let (s, _) = db.add_compute_spend("global", 1.5, reset + 5).unwrap();
        assert_eq!(s, 1.5, "window rolled");
    }

    /// A cap written before any spend (config sync at startup, `thegn
    /// placement budget --set`) stores `reset_ms = 0`; the first charge must
    /// anchor the monthly window so the cap rolls instead of becoming a
    /// lifetime cap.
    #[test]
    fn a_cap_set_before_any_spend_still_gets_a_monthly_window() {
        let db = db();
        db.set_compute_budget_limits("global", "monthly", Some(10.0), 0)
            .unwrap();
        db.add_compute_spend("global", 4.0, 1_000).unwrap();
        let b = db.compute_budget("global").unwrap().unwrap();
        assert_eq!(b.spent_cost, 4.0, "first charge keeps prior spend");
        assert_eq!(b.reset_ms, 1_000 + MONTH_MS, "window anchored");
        let (s, _) = db.add_compute_spend("global", 1.0, b.reset_ms + 1).unwrap();
        assert_eq!(s, 1.0, "window rolled a month later");

        // Same for a row first created by the kill-switch.
        db.set_compute_kill_switch("zone:z", true).unwrap();
        db.add_compute_spend("zone:z", 2.0, 5_000).unwrap();
        assert_eq!(
            db.compute_budget("zone:z").unwrap().unwrap().reset_ms,
            5_000 + MONTH_MS
        );
    }

    /// Last period's spend must not keep the cap breached: with no paid lane
    /// allowed, no charge arrives to roll the stored total.
    #[test]
    fn a_lapsed_window_no_longer_breaches_the_cap() {
        let db = db();
        db.set_compute_budget_limits("global", "monthly", Some(10.0), 0)
            .unwrap();
        db.add_compute_spend("global", 12.0, 1_000).unwrap();
        let reset = db.compute_budget("global").unwrap().unwrap().reset_ms;
        assert_eq!(
            check_compute_budget_at(&db, None, true, reset - 1),
            ComputeVerdict::Queue("compute cap reached (global: 12.00/10.00 USD)".to_string()),
            "still breached inside the window"
        );
        assert_eq!(
            check_compute_budget_at(&db, None, true, reset),
            ComputeVerdict::Allow,
            "a new period starts with no spend"
        );
        // The kill-switch is not windowed.
        db.set_compute_kill_switch("global", true).unwrap();
        assert!(matches!(
            check_compute_budget_at(&db, None, true, reset),
            ComputeVerdict::Refuse(_)
        ));
    }

    #[test]
    fn legacy_breached_budget_recovers_a_window_without_live_meters() {
        let db = db();
        db.set_compute_budget_limits("global", "monthly", Some(10.0), 0)
            .unwrap();
        db.conn()
            .execute(
                "UPDATE compute_budgets SET spent_cost=12.0, reset_ms=0 WHERE scope='global'",
                [],
            )
            .unwrap();
        assert!(db.live_compute_meters().unwrap().is_empty());

        assert_eq!(
            check_compute_budget_at(&db, None, true, 1_000),
            ComputeVerdict::Queue("compute cap reached (global: 12.00/10.00 USD)".to_string()),
            "legacy spend remains breached until the recovered reset"
        );
        let recovered = db.compute_budget("global").unwrap().unwrap();
        assert_eq!(recovered.spent_cost, 12.0, "recovery preserves spend");
        assert_eq!(recovered.reset_ms, 1_000 + MONTH_MS);
        assert_eq!(
            check_compute_budget_at(&db, None, true, recovered.reset_ms),
            ComputeVerdict::Allow,
            "the paid lane recovers at the reset without another charge"
        );
        assert_eq!(
            db.compute_budget("global").unwrap().unwrap().spent_cost,
            12.0,
            "starting a new window does not rewrite the stored ledger total"
        );

        db.set_compute_kill_switch("zone:legacy", true).unwrap();
        db.conn()
            .execute(
                "UPDATE compute_budgets SET spent_cost=12.0, reset_ms=0 \
                 WHERE scope='zone:legacy'",
                [],
            )
            .unwrap();
        db.recover_compute_budget_window("zone:legacy", 1_000)
            .unwrap();
        let recovered_killed = db.compute_budget("zone:legacy").unwrap().unwrap();
        assert!(
            recovered_killed.killed,
            "recovery preserves the kill-switch"
        );
        assert_eq!(recovered_killed.spent_cost, 12.0);
        assert_eq!(recovered_killed.reset_ms, 1_000 + MONTH_MS);
    }

    #[test]
    fn current_compute_spend_excludes_a_breached_expired_window() {
        let budget = ComputeBudgetRow {
            scope: "global".into(),
            period: "monthly".into(),
            spent_cost: 12.0,
            limit_cost: Some(10.0),
            reset_ms: 100,
            killed: false,
        };
        assert_eq!(current_compute_spend(&budget, 99), 12.0);
        assert_eq!(current_compute_spend(&budget, 100), 0.0);
    }

    fn meter(resource: &str, rate: f64, zone: &str) -> ComputeMeterRow {
        ComputeMeterRow {
            resource: resource.into(),
            provider: "hetzner".into(),
            category: "fixed".into(),
            rate_hourly: rate,
            scope: "worktree:/wt/x".into(),
            zone: zone.into(),
            started_at_ms: 0,
            last_accrued_ms: 0,
            stopped_at_ms: None,
        }
    }

    #[test]
    fn managed_host_admission_persists_until_confirmed_stop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("compute-admission.db");
        let db = Db::open_at(&path).unwrap();
        let first = meter("tg-auto-cx32-a", 1.0, "");
        let second = meter("tg-auto-cx32-b", 1.0, "");
        assert!(db.admit_managed_host_meter(&first, 1).unwrap());
        assert!(
            !db.admit_managed_host_meter(&second, 1).unwrap(),
            "a second distinct ID created in the same admission window must count"
        );
        assert!(
            db.admit_managed_host_meter(&second, 2).unwrap(),
            "raising the ceiling admits another host without losing the first reservation"
        );
        drop(db);
        let db = Db::open_at(&path).unwrap();
        assert!(
            !db.admit_managed_host_meter(&meter("tg-auto-cx32-c", 1.0, ""), 2)
                .unwrap(),
            "a process restart does not release outstanding admissions"
        );
        assert!(
            db.live_compute_meters()
                .unwrap()
                .iter()
                .any(|m| m.resource == first.resource)
        );
        assert_eq!(db.stop_compute_meter(&first.resource, 0).unwrap(), 0.0);
        assert!(
            db.admit_managed_host_meter(&meter("tg-auto-cx32-c", 1.0, ""), 2)
                .unwrap()
        );
        assert!(
            !db.admit_managed_host_meter(&meter("tg-auto-cx32-d", 1.0, ""), 1)
                .unwrap(),
            "lowering the ceiling below occupancy refuses additional create"
        );
    }

    #[test]
    fn managed_host_admission_counts_registered_capacity() {
        let db = db();
        db.conn()
            .execute(
                "INSERT INTO host_capacity (host_id, ownership) VALUES ('host:registered', 'managed')",
                [],
            )
            .unwrap();
        assert!(
            !db.admit_managed_host_meter(&meter("tg-auto-cx32-next", 1.0, ""), 1)
                .unwrap(),
            "registered managed hosts consume the same ceiling as pending admissions"
        );
    }

    #[test]
    fn live_compute_meters_keeps_healthy_meters_beside_an_undecodable_one() {
        let db = db();
        db.start_compute_meter(&meter("host-a", 1.0, "")).unwrap();
        db.start_compute_meter(&meter("host-b", 1.0, "")).unwrap();
        db.conn()
            .execute(
                "UPDATE compute_meters SET started_at_ms = 'not-a-timestamp' \
                 WHERE resource = 'host-b'",
                [],
            )
            .unwrap();
        let live = db.live_compute_meters().unwrap();
        assert_eq!(live.len(), 1, "one bad row must not hide healthy meters");
        assert_eq!(live[0].resource, "host-a");
        assert_eq!(db.accrue_compute_meter("host-a", 3_600_000).unwrap(), 1.0);
        let spent = db.compute_budget("global").unwrap().unwrap().spent_cost;
        assert!((spent - 1.0).abs() < 1e-9, "{spent}");
    }

    #[test]
    fn meter_watermark_is_idempotent_and_catches_up() {
        let db = db();
        db.start_compute_meter(&meter("host-a", 1.0, "")).unwrap();
        // One hour → $1; a second tick at the same clock adds nothing.
        assert_eq!(db.accrue_compute_meter("host-a", 3_600_000).unwrap(), 1.0);
        assert_eq!(db.accrue_compute_meter("host-a", 3_600_000).unwrap(), 0.0);
        // A week-long gap accrues exactly once.
        let week = 7 * 24 * 3_600_000i64;
        let c = db.accrue_compute_meter("host-a", 3_600_000 + week).unwrap();
        assert!((c - 168.0).abs() < 1e-9, "{c}");
        // Attributed to scope + global (no zone).
        let g = db.compute_budget("global").unwrap().unwrap().spent_cost;
        assert!((g - 169.0).abs() < 1e-9, "{g}");
        let w = db
            .compute_budget("worktree:/wt/x")
            .unwrap()
            .unwrap()
            .spent_cost;
        assert!((w - 169.0).abs() < 1e-9, "{w}");
    }

    #[test]
    fn zone_attribution_and_stop_finality() {
        let db = db();
        db.start_compute_meter(&meter("host-z", 2.0, "clientA"))
            .unwrap();
        assert_eq!(db.stop_compute_meter("host-z", 1_800_000).unwrap(), 1.0);
        let z = db
            .compute_budget("zone:clientA")
            .unwrap()
            .unwrap()
            .spent_cost;
        assert!((z - 1.0).abs() < 1e-9);
        // Stopped ⇒ further accruals are 0 and it leaves the live set.
        assert_eq!(db.accrue_compute_meter("host-z", 9_999_999).unwrap(), 0.0);
        assert_eq!(db.stop_compute_meter("host-z", 9_999_999).unwrap(), 0.0);
        assert!(db.live_compute_meters().unwrap().is_empty());
    }

    #[test]
    fn verdict_ladder_walks_global_then_zone() {
        let db = db();
        assert_eq!(
            check_compute_budget_at(&db, None, true, 2),
            ComputeVerdict::Allow
        );
        db.set_compute_budget_limits("zone:clientA", "monthly", Some(10.0), 0)
            .unwrap();
        db.add_compute_spend("zone:clientA", 10.0, 1).unwrap();
        // Zone cap hits members only.
        assert_eq!(
            check_compute_budget_at(&db, None, true, 2),
            ComputeVerdict::Allow
        );
        assert_eq!(
            check_compute_budget_at(&db, Some("clientA"), true, 2),
            ComputeVerdict::Queue(
                "compute cap reached (zone:clientA: 10.00/10.00 USD)".to_string()
            )
        );
        assert!(matches!(
            check_compute_budget_at(&db, Some("clientA"), false, 2),
            ComputeVerdict::Refuse(_)
        ));
        // Kill-switch always refuses, queue or not.
        db.set_compute_kill_switch("global", true).unwrap();
        assert!(matches!(
            check_compute_budget_at(&db, None, true, 2),
            ComputeVerdict::Refuse(_)
        ));
    }

    #[test]
    fn ledger_read_error_fails_closed_not_open() {
        // THE-3453: an unreadable compute_budgets ledger (SQLITE_BUSY past the
        // timeout, a missing/corrupt table) must stop new spend, not read as
        // "no budget row" and Allow past a kill-switch.
        let db = db();
        db.set_compute_kill_switch("global", true).unwrap();
        db.conn().execute("DROP TABLE compute_budgets", []).unwrap();
        assert!(db.compute_budget("global").is_err());
        match check_compute_budget(&db, None, false) {
            ComputeVerdict::Refuse(why) => {
                assert!(why.contains("global"), "{why}");
                assert!(why.contains("unreadable"), "{why}");
                assert!(why.contains("compute_budgets"), "{why}");
                assert!(why.contains("no such table"), "{why}");
            }
            other => panic!("ledger outage must refuse, got {other:?}"),
        }
        match check_compute_budget(&db, None, true) {
            ComputeVerdict::Queue(why) => {
                assert!(why.contains("global"), "{why}");
                assert!(why.contains("compute_budgets"), "{why}");
                assert!(why.contains("no such table"), "{why}");
            }
            other => panic!("ledger outage must queue with a diagnostic, got {other:?}"),
        }
    }

    #[test]
    fn failed_attribution_rolls_back_the_watermark() {
        let db = db();
        db.start_compute_meter(&meter("host-r", 1.0, "")).unwrap();
        // Force the spend attribution to fail *after* the watermark would move:
        // drop the budgets table so add_compute_spend's INSERT errors. The whole
        // meter_advance transaction must roll back — watermark unchanged — so the
        // accrued hour is re-accrued (not silently lost) on the next tick.
        db.conn().execute("DROP TABLE compute_budgets", []).unwrap();
        assert!(
            db.accrue_compute_meter("host-r", 3_600_000).is_err(),
            "attribution failure surfaces as an error, not a swallowed loss"
        );
        // Watermark did NOT advance (rolled back).
        let wm: i64 = db
            .conn()
            .query_row(
                "SELECT last_accrued_ms FROM compute_meters WHERE resource='host-r'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(wm, 0, "watermark rolled back to its pre-tick value");

        // Recreate the budgets table; the very next tick re-accrues the full hour
        // — the slice was never lost.
        migrate_v36(db.conn()).unwrap();
        assert_eq!(db.accrue_compute_meter("host-r", 3_600_000).unwrap(), 1.0);
        let g = db.compute_budget("global").unwrap().unwrap().spent_cost;
        assert!((g - 1.0).abs() < 1e-9, "{g}");
    }

    #[test]
    fn migration_is_idempotent() {
        let db = db();
        migrate_v36(db.conn()).unwrap();
        migrate_v36(db.conn()).unwrap();
        assert!(db.live_compute_meters().unwrap().is_empty());
    }
}
